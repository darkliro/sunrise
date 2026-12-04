//! Headless command runner for `tools/test_command_exec_parity.py`: with
//! `SUNRISE_COMMAND_SCRIPT` and `SUNRISE_COMMAND_OUTPUT` set, the opened world
//! runs on its server thread with a connected, headless client. Each script
//! line is a JSON operation: `cmd` runs a
//! command as the player (Commands.performPrefixedCommand) and records every
//! system message it produced, as styled spans, with the results reported to
//! the player's `CommandResultCallback`; `tick` advances the game; `settle`
//! waits until the terrain and entities around the player are loaded;
//! `use_item` dispatches the main-hand server packet; `map_state` reads saved map metadata;
//! `use_block` uses the main hand at a block top;
//! `break` destroys a block as the server player; `portal` sends the player
//! through the nether portal it stands in; `falling` counts physical falling
//! blocks by dimension, block and gravity.
use crate::game::ServerGame;
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use sunrise_game_data::{Result, text::Text};

/// A message's structured component as `ComponentSerialization.CODEC` writes it.
pub fn canonical_component(text: &Text) -> Value {
    sunrise_game_data::scoreboard::canonical_component(&text.component())
}

/// A message as `[text, style]` runs with adjacent equal styles merged; the
/// style lists colour, bold, italic, underlined, strikethrough, obfuscated
/// and the suggested command.
pub fn spans(text: &Text) -> Value {
    let mut out: Vec<(String, Value)> = Vec::new();
    for span in &text.spans {
        if span.text.is_empty() {
            continue;
        }
        let s = &span.style;
        let style = json!([
            s.color,
            s.bold == Some(true),
            s.italic == Some(true),
            s.underlined == Some(true),
            s.strikethrough == Some(true),
            s.obfuscated == Some(true),
        ]);
        match out.last_mut() {
            Some((t, last)) if *last == style => t.push_str(&span.text),
            _ => out.push((span.text.clone(), style)),
        }
    }
    Value::Array(out.into_iter().map(|(t, s)| json!([t, s])).collect())
}

impl ServerGame<'_> {
    /// The owner's authoritative body and level, using the same swaps as a
    /// server command. Always put them back, also when a script operation fails.
    fn harness_owner<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let owner = self
            .server
            .serving
            .as_ref()
            .ok_or("command harness: not a server")?
            .owner;
        let host = self.server.lan.as_ref().ok_or("command harness: no hub")?;
        let guest = host.hub.guests.iter().find(|g| g.uuid == owner && g.placed);
        let Some(guest) = guest else {
            return Err("command harness: owner is not connected".into());
        };
        let (conn, dim, back) = (
            guest.conn,
            super::Dim::from_id(&guest.dimension),
            self.common.dim,
        );
        self.enter_level(dim)?;
        let result = self
            .with_guest_swap(conn, back, f)
            .ok_or("command harness: owner is already acting")?;
        if let Some(host) = self.server.lan.as_mut() {
            host.hub.sync_all_effects();
        }
        self.run_level_teleports();
        let restored = self.enter_level(back);
        restored?;
        result
    }

    /// The connected owner's authoritative block/crafting menu (conn, own slots, window, state id), without client prediction.
    fn harness_owner_menu(&mut self) -> Result<(u32, usize, i32, i32)> {
        let owner = self
            .server
            .serving
            .as_ref()
            .ok_or("menu state: no server")?
            .owner;
        self.in_owner_level(|g| {
            let host = g.server.lan.as_ref().ok_or("menu state: no hub")?;
            let guest = host
                .hub
                .guests
                .iter()
                .find(|p| p.uuid == owner && p.placed)
                .ok_or("menu state: owner is not connected")?;
            if let Some(menu) = &guest.menu {
                return Ok((guest.conn, menu.size, menu.window, guest.menu_state));
            }
            if let Some((window, state, menu, _)) = host
                .menus
                .get(&guest.conn)
                .and_then(|p| p.crafting.table.as_ref())
            {
                return Ok((guest.conn, menu.slot_count() - 36, *window, *state));
            }
            if let Some(station) = host.menus.get(&guest.conn).and_then(|p| p.station.as_ref()) {
                return Ok((
                    guest.conn,
                    station.menu.slot_count() - 36,
                    station.window,
                    station.state,
                ));
            }
            Ok((guest.conn, 0, 0, guest.menu_state))
        })
    }

    /// The player's portal process finished in the nether portal it stands
    /// in (the oracle's player is not ticked, so neither is the wait).
    fn harness_portal(&mut self) -> Result<()> {
        let (conn, plan) = self.harness_owner(|g| {
            let p = g
                .player
                .as_ref()
                .ok_or("command harness: portal without a player")?;
            let entry = sunrise_core::position::BlockPos::containing(p.position);
            let block = g.world.block(entry.x, entry.y, entry.z);
            if &*g.res.facts().get(block).name != "minecraft:nether_portal" {
                return Err("command harness: the player is not in a nether portal".into());
            }
            let plan = g.portal_plan(
                entry,
                p.position,
                p.dimensions.width,
                p.dimensions.height,
                true,
            );
            Ok((
                g.server
                    .lan_acting
                    .ok_or("command harness: no acting owner")?,
                plan,
            ))
        })?;
        // Start travel after the turn restores the owner's body to the hub.
        // Otherwise the turn would overwrite the hub record updated by change_level.
        self.in_owner_level(|g| {
            if g.server.lan.is_none() {
                return Err("command harness: no hub".into());
            }
            g.start_server_trip(conn, plan.dim, Some(plan));
            Ok(())
        })
    }
    /// Load terrain until the player stands in lit chunks.
    fn harness_settle(&mut self, deadline: Instant, required: Option<&Value>) -> Result<()> {
        let required_chunks = match required.and_then(Value::as_array) {
            Some(chunks) => {
                let mut parsed = Vec::with_capacity(chunks.len());
                for chunk in chunks {
                    let (x, z) = chunk[0]
                        .as_i64()
                        .zip(chunk[1].as_i64())
                        .ok_or("command harness: malformed chunk coordinate in required_chunks")?;
                    parsed.push((x as i32, z as i32));
                }
                Some(parsed)
            }
            None => None,
        };
        loop {
            self.server_update_world();
            // The oracle's settle takes its tickets at once (getChunk runs the
            // DistanceManager updates); a tick would refresh these too, but a
            // settle runs none, and `/execute if loaded` reads them.
            self.update_chunk_tickets();
            if let Some(p) = &self.common.player {
                let (cx, cz) = (
                    (p.position.x.floor() as i32) >> 4,
                    (p.position.z.floor() as i32) >> 4,
                );
                // Finish requested terrain before inspecting it, so worker
                // timing cannot change which command positions are loaded.
                if (std::env::var_os("SUNRISE_HARNESS_TERRAIN_ONLY").is_some()
                    || !self.server.streaming.busy())
                    && match required_chunks.as_deref() {
                        None => (-1..=1).all(|dz| {
                            (-1..=1).all(|dx| self.server.streaming.is_lit(cx + dx, cz + dz))
                        }),
                        Some(chunks) => chunks.iter().all(|&(x, z)| {
                            self.server.streaming.is_lit(x, z)
                                && self.common.world.chunks.contains_key(&(x, z))
                        }),
                    }
                {
                    if let Some(chunks) = required_chunks.as_deref() {
                        let levels = self.server.chunk_ticking.tickets.levels();
                        let not_ticking: Vec<(i32, i32)> = chunks
                            .iter()
                            .copied()
                            .filter(|&(x, z)| !levels.entity_ticking(x, z))
                            .collect();
                        if !not_ticking.is_empty() {
                            return Err(format!(
                                "command harness: required chunks are not entity-ticking: {not_ticking:?}"
                            )
                            .into());
                        }
                    }
                    // The oracle's settle also waits for the entities saved
                    // in those chunks (areEntitiesActuallyLoadedAndTicking):
                    // after a dimension change they come back from the save.
                    self.spawn_loaded_entities();
                    self.common.world.entities_pending.clear();
                    return Ok(());
                }
            }
            if std::env::var_os("SUNRISE_HARNESS_DEBUG").is_some() {
                eprintln!(
                    "settle: player {:?} center {:?} chunks {} pending {}",
                    self.player.as_ref().map(|p| p.position),
                    self.server.streaming.center,
                    self.world.chunks.len(),
                    self.server.streaming.pending()
                );
            }
            if Instant::now() > deadline {
                return Err("command harness: terrain did not load".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    pub(in crate::game::server_side) fn run_command_harness(
        &mut self,
        script: &Path,
        output: &Path,
    ) -> Result<()> {
        let deadline = Instant::now()
            + Duration::from_secs(
                std::env::var("SUNRISE_HARNESS_TIMEOUT")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(600),
            );
        // Join/configuration uses the normal hub, but never advances the world.
        while !self
            .server
            .lan
            .as_ref()
            .is_some_and(|h| h.hub.guests.iter().any(|g| g.placed && g.loaded))
        {
            self.tick_server(true)?;
            if Instant::now() > deadline {
                return Err("command harness: owner did not connect".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.harness_owner(|g| g.harness_settle(deadline, None))?;
        if let Some(path) = std::env::var_os("SUNRISE_FISHING_TICK_REFERENCE") {
            let rows = self.harness_owner(|g| Ok(g.fishing_tick_reference()))?;
            std::fs::write(path, serde_json::to_vec(&rows)?)?;
        }
        if let Some(path) = std::env::var_os("SUNRISE_FISHING_BOBBING_REFERENCE") {
            let rows = self.harness_owner(|g| Ok(g.fishing_bobbing_reference()))?;
            std::fs::write(path, serde_json::to_vec(&rows)?)?;
        }
        if let Some(path) = std::env::var_os("SUNRISE_FISHING_FALLBACK_REFERENCE") {
            let rows = self.harness_owner(|g| Ok(g.fishing_fallback_reference()))?;
            std::fs::write(path, serde_json::to_vec(&rows)?)?;
        }
        let mut out = String::new();
        #[cfg(feature = "state-digest")]
        let mut transcript: Option<super::state_transcript::TranscriptWriter> = None;
        #[cfg(feature = "state-digest")]
        let mut script_line = 0usize;
        let script_text = std::fs::read_to_string(script)?;
        for line in script_text.lines() {
            #[cfg(feature = "state-digest")]
            {
                script_line += 1;
            }
            if line.trim().is_empty() {
                continue;
            }
            let op: Value = serde_json::from_str(line)?;
            match op["op"].as_str().unwrap_or("") {
                #[cfg(feature = "state-digest")]
                "state_transcript" => {
                    let enabled = op["on"]
                        .as_bool()
                        .ok_or("state_transcript: missing boolean `on`")?;
                    if enabled && transcript.is_none() {
                        transcript = Some(super::state_transcript::TranscriptWriter::open(
                            self,
                            script_text.as_bytes(),
                        )?);
                    }
                    if let Some(writer) = transcript.as_mut() {
                        writer.set_enabled(enabled)?;
                    }
                }
                "cmd" => {
                    let command = op["cmd"].as_str().unwrap_or("");
                    self.server.chat_capture = Some(Vec::new());
                    self.server.cmds.0.results = Some(Vec::new());
                    let earlier = self.common.adv.announced.len();
                    self.server.cmds.0.broadcast_announced = earlier;
                    self.harness_owner(|g| {
                        let previous = g.server.command_source.clone();
                        if op["source"].as_str() == Some("console") {
                            // Actual server source; permission-only `as_console`
                            // otherwise keeps the connected owner's entity.
                            g.server.command_source = Some(super::commands::execute::Source {
                                silent: false,
                                ..g.server_source()
                            });
                        }
                        g.as_console(|g| {
                            g.run_command(command.strip_prefix('/').unwrap_or(command))
                        });
                        g.server.command_source = previous;
                        Ok(())
                    })?;
                    // What the command's own `broadcastChanges` earned is announced
                    // before its feedback, as a guest's command sends it
                    // (`announce_guest_advancements`); the rest is left for the tick.
                    let earned: Vec<_> = {
                        let len = self.common.adv.announced.len();
                        let end = self
                            .server
                            .cmds
                            .0
                            .broadcast_announced
                            .clamp(earlier.min(len), len);
                        self.common
                            .adv
                            .announced
                            .drain(earlier.min(len)..end)
                            .collect()
                    };
                    if let Some(host) = self.server.lan.as_mut() {
                        for text in &earned {
                            host.hub
                                .system_message(sunrise_sim::lan::data::component_nbt(
                                    &text.component(),
                                ));
                        }
                    }
                    let mut messages = earned;
                    messages.extend(self.server.chat_capture.take().unwrap_or_default());
                    let results = self.server.cmds.0.results.take().unwrap_or_default();
                    if op["record"].as_bool() != Some(false) || op["trace"].as_bool() == Some(true)
                    {
                        let mut record = json!({
                            "cmd": command,
                            "messages": messages.iter().map(spans).collect::<Vec<_>>(),
                            "results": results.iter().map(|(s, v)| json!([s, v])).collect::<Vec<_>>(),
                        });
                        if op["components"].as_bool() == Some(true) {
                            record["components"] =
                                Value::Array(messages.iter().map(canonical_component).collect());
                        }
                        if op["trace"].as_bool() == Some(true) {
                            eprintln!("command trace: {record}");
                        }
                        if op["record"].as_bool() != Some(false) {
                            out.push_str(&record.to_string());
                            out.push('\n');
                        }
                    }
                    #[cfg(feature = "state-digest")]
                    if let Some(writer) = transcript.as_mut() {
                        writer.record_point(self, script_line, false)?;
                    }
                }
                "mob_damage_state" => {
                    if let Some(seed) = op["level_seed"].as_i64() {
                        *self.common.world.random = sunrise_core::random::LegacyRandom::new(seed);
                    }
                    let uuid = u128::from_str_radix(
                        &op["uuid"]
                            .as_str()
                            .ok_or("mob damage state: missing UUID")?
                            .replace('-', ""),
                        16,
                    )?;
                    let Some(super::commands::Target::Mob(id)) = self.target_by_uuid(uuid) else {
                        return Err("mob damage state: missing loaded mob".into());
                    };
                    if !op["start_sleeping"].is_null() {
                        let bed: [i32; 3] = serde_json::from_value(op["start_sleeping"].clone())?;
                        let epoch = self
                            .common
                            .native_lifecycle
                            .epoch()
                            .ok_or("sleep fixture: no level")?;
                        let mob = mod_api::LivingRef::new(mod_api::EntityRef::new(epoch, id));
                        if !self.living_start_sleeping(mob, bed) {
                            return Err("sleep fixture: villager did not start sleeping".into());
                        }
                    }
                    let index = self
                        .common
                        .mob_index
                        .find(&self.common.entities.mobs, id)
                        .ok_or("mob damage state: missing row")?;
                    let mob = &mut self.common.entities.mobs[index];
                    if let Some(seed) = op["no_action_time"].as_i64() {
                        mob.ai.no_action_time = i32::try_from(seed)?;
                    }
                    let state = json!({
                        "no_action_time": mob.ai.no_action_time,
                        "cooldown": mob.invulnerable,
                        "hurt_time": mob.hurt_time,
                        "health": format!("{:08x}", mob.health.to_bits()),
                        "sleeping": mob.pose() == mod_api::Pose::Sleeping,
                        "position": mob.core.position.components().map(|v| format!("{:016x}", v.to_bits())),
                        "rotation": ([mob.yaw, mob.head_pitch].map(|v| format!("{:08x}", v.to_bits()))),
                    });
                    out.push_str(&json!({"cmd": op["label"], "state": state}).to_string());
                    out.push('\n');
                }
                "projectile_saved_type" => {
                    let uuid = u128::from_str_radix(
                        &op["uuid"]
                            .as_str()
                            .ok_or("projectile type: missing UUID")?
                            .replace('-', ""),
                        16,
                    )?;
                    let state = self.harness_owner(|g| {
                        let Some(super::commands::Target::Projectile(id)) = g.target_by_uuid(uuid) else {
                            return Err("projectile type: missing loaded projectile".into());
                        };
                        let actual = *g.persist.uuids.get(&id).ok_or("projectile type: missing actual UUID")?;
                        if sunrise_sim::lan::playerdata::ints_uuid(actual) != uuid {
                            return Err("projectile type: UUID mismatch".into());
                        }
                        let p = g.entities.projectiles.iter().find(|p| p.core.id == id)
                            .ok_or("projectile type: missing model")?;
                        // Read the live save adapter's type, not the generic selector alias.
                        // No Duration value is supplied by this admission observation.
                        let saved = sunrise_sim::entity_nbt::arrow_to_nbt(p, actual, None, None, None, g.res.items())
                            .ok_or("projectile type: not an actual arrow")?;
                        Ok(json!({"uuid":actual,"kind":sunrise_sim::entity_nbt::kind(&saved)
                            .ok_or("projectile type: missing saved type")?,
                            "pos":[p.core.position.x,p.core.position.y,p.core.position.z],"no_gravity":p.no_gravity}))
                    })?;
                    out.push_str(&json!({"cmd":format!("#projectile_saved_type {}",op["label"].as_str().unwrap_or("")),
                        "messages":[],"results":[],"state":state}).to_string());
                    out.push('\n');
                }
                "raid_state" => {
                    let state = self.harness_owner(|g| g.raid_fixture_state(&op))?;
                    let row = json!({"cmd":format!("#raid_state {} {}",op["label"].as_str().unwrap_or(""),op["id"]),
                        "messages":[],"results":[],"state":state});
                    out.push_str(&row.to_string());
                    out.push('\n');
                }
                "mob_anger" => {
                    // Metadata-state equality through the production writer, not packet delivery.
                    let uuid = u128::from_str_radix(
                        &op["uuid"]
                            .as_str()
                            .ok_or("anger state: missing UUID")?
                            .replace('-', ""),
                        16,
                    )?;
                    let index = op["index"].as_u64().ok_or("anger state: missing index")? as u8;
                    let state = self.harness_owner(|g| {
                        let Some(super::commands::Target::Mob(id)) = g.target_by_uuid(uuid) else {
                            return Err("anger state: UUID is not a loaded mob".into());
                        };
                        let actual = g
                            .persist
                            .uuids
                            .get(&id)
                            .copied()
                            .ok_or("anger state: no saved UUID")?;
                        if sunrise_sim::lan::playerdata::ints_uuid(actual) != uuid {
                            return Err("anger state: UUID mismatch".into());
                        }
                        let m = g
                            .entities
                            .mobs
                            .iter()
                            .find(|m| m.core.id == id && m.alive() && !m.removed)
                            .ok_or("anger state: missing live actor")?;
                        if Some(m.kind.id.as_str()) != op["kind"].as_str() {
                            return Err("anger state: wrong actor type".into());
                        }
                        let hub = &g
                            .server
                            .lan
                            .as_ref()
                            .ok_or("anger state: no connected hub")?
                            .hub;
                        let (mut meta, mut defaults) = (Vec::new(), Vec::new());
                        sunrise_gameplay_common::game::lan_mob_metadata::mob_meta(
                            m,
                            hub,
                            None,
                            g.world.game_time,
                            &mut meta,
                            &mut defaults,
                        );
                        let entry = meta
                            .iter()
                            .find(|e| e.0 == index)
                            .or_else(|| defaults.iter().find(|e| e.0 == index))
                            .ok_or("anger state: metadata entry/default absent")?;
                        if entry.1 != sunrise_protocol::entity_data::serializer::LONG {
                            return Err("anger state: metadata serializer is not LONG".into());
                        }
                        let sunrise_protocol::entity_data::Value::Long(value) = &entry.2 else {
                            return Err("anger state: metadata value is not long".into());
                        };
                        Ok(json!({"uuid":actual,"kind":m.kind.id,"index":index,
                            "serializer":entry.1,"value":value,"game_time":g.world.game_time}))
                    })?;
                    out.push_str(
                        &json!({"cmd":format!("#mob_anger {}",op["label"].as_str().unwrap_or("")),
                        "messages":[],"results":[],"state":state})
                        .to_string(),
                    );
                    out.push('\n');
                }
                "server_distances" => {
                    let state = self.harness_owner(|g| {
                        let hub = &g.server.lan.as_ref().ok_or("no connected hub")?.hub;
                        Ok([hub.config.view_distance, hub.config.simulation_distance])
                    })?;
                    out.push_str(
                        &json!({"cmd": "#server_distances", "messages": [],
                        "results": state.map(|n| json!([true, n]))})
                        .to_string(),
                    );
                    out.push('\n');
                }
                "chunk_ready" => {
                    let [x, z] =
                        std::array::from_fn(|i| op["chunk"][i].as_i64().unwrap_or(0) as i32);
                    #[cfg(feature = "state-digest")]
                    let check_entity_ticking = op["entity_ticking"].as_bool() == Some(true);
                    #[cfg(feature = "state-digest")]
                    let mut entity_ticking = false;
                    let state = self.harness_owner(|g| {
                        let resident = g.world.chunks.contains_key(&(x, z));
                        #[cfg(feature = "state-digest")]
                        if check_entity_ticking {
                            entity_ticking = resident
                                && g.server.chunk_ticking.tickets.levels().entity_ticking(x, z);
                        }
                        Ok([
                            resident,
                            g.server.streaming.is_lit(x, z),
                            resident
                                && !g
                                    .world
                                    .loaded_entities
                                    .iter()
                                    .any(|(key, _)| *key == (x, z)),
                        ])
                    })?;
                    #[cfg(feature = "state-digest")]
                    let results: Vec<Value> = if check_entity_ticking {
                        state
                            .into_iter()
                            .chain(std::iter::once(entity_ticking))
                            .map(|ready| json!([true, i32::from(ready)]))
                            .collect()
                    } else {
                        state
                            .map(|ready| json!([true, i32::from(ready)]))
                            .into_iter()
                            .collect()
                    };
                    #[cfg(not(feature = "state-digest"))]
                    let results = state.map(|ready| json!([true, i32::from(ready)]));
                    out.push_str(
                        &json!({"cmd": format!("#chunk_ready {x} {z}"), "messages": [],
                        "results": results})
                        .to_string(),
                    );
                    out.push('\n');
                }
                "wait_chunks" => {
                    let targets: Vec<(i32, i32)> = op["chunks"]
                        .as_array()
                        .ok_or("missing chunks")?
                        .iter()
                        .map(|p| {
                            (
                                p[0].as_i64().unwrap_or(0) as i32,
                                p[1].as_i64().unwrap_or(0) as i32,
                            )
                        })
                        .collect();
                    self.harness_owner(|g| {
                        loop {
                            g.server_update_world();
                            // The oracle's `wait_chunks` ticks the chunk source (even while
                            // frozen, running `DistanceManager.runAllUpdates`); this poll runs
                            // no level tick, and `/execute if loaded` reads the refreshed levels.
                            g.update_chunk_tickets();
                            g.spawn_loaded_entities();
                            if targets.iter().all(|&(x, z)| {
                                g.world.chunks.contains_key(&(x, z))
                                    && g.server.streaming.is_lit(x, z)
                                    && !g
                                        .world
                                        .loaded_entities
                                        .iter()
                                        .any(|(key, _)| *key == (x, z))
                            }) {
                                // The oracle waits for `areEntitiesLoaded` too.
                                g.world.entities_pending.clear();
                                break;
                            }
                            if Instant::now() > deadline {
                                return Err("initial target readiness timed out".into());
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Ok(())
                    })?;
                }
                "weather_state" => {
                    // Saved state guards, separate from effective-weather predicates.
                    let state = self.harness_owner(|g| {
                        let w = g.world.weather;
                        Ok([
                            i32::from(w.raining),
                            i32::from(w.thundering),
                            w.clear_time,
                            w.rain_time,
                            w.thunder_time,
                        ])
                    })?;
                    let record = json!({
                        "cmd": format!("#weather_state {}", op["label"].as_str().unwrap_or("")),
                        "messages": [],
                        "results": state.iter().map(|value| json!([true, value])).collect::<Vec<_>>(),
                    });
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "mobs" => {
                    // Observe authoritative AI state without a control-socket race.
                    let record = self.harness_owner(|g| Ok(g.control_mobs(128.0)))?;
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "player_loop" => {
                    #[cfg(feature = "state-digest")]
                    if transcript
                        .as_ref()
                        .is_some_and(super::state_transcript::TranscriptWriter::is_enabled)
                    {
                        return Err(
                            "player_loop is not permitted while state_transcript is enabled".into(),
                        );
                    }
                    let ticks = op["n"].as_u64().unwrap_or(1);
                    let count = |g: &mut Self| {
                        Ok(g.stats
                            .values
                            .get("minecraft:custom")
                            .and_then(|m| m.get("minecraft:play_time"))
                            .copied()
                            .unwrap_or(0))
                    };
                    let before = self.harness_owner(count)?;
                    self.server.chat_capture = Some(Vec::new());
                    for _ in 0..ticks {
                        self.tick_server(false)?;
                    }
                    let messages = self.server.chat_capture.take().unwrap_or_default();
                    let delta = self.harness_owner(count)? - before;
                    if delta != ticks as i32 {
                        return Err(format!(
                            "player loop did not advance play_time: {delta}/{ticks}"
                        )
                        .into());
                    }
                    let record = json!({"cmd": format!("#player_loop {}",op["label"].as_str().unwrap_or("")), "messages": messages.iter().map(spans).collect::<Vec<_>>(), "results": [[true,delta]]});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "player_reset" => {
                    // A case-neutral start: no movement keys, no sprint, no flight and the first hotbar slot.
                    // Outside a guest turn, whose exit would put its own selected slot back.
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .map(|serving| serving.owner)
                        .ok_or("player reset: no server")?;
                    let index = self
                        .server
                        .lan
                        .as_ref()
                        .and_then(|host| {
                            host.hub
                                .guests
                                .iter()
                                .position(|guest| guest.uuid == owner && guest.placed)
                        })
                        .ok_or("player reset: owner is not connected")?;
                    if let Some(host) = self.server.lan.as_mut() {
                        host.hub.guests.update(index, |guest| {
                            guest.input = 0;
                            guest.selected = 0;
                            guest.sneaking = false;
                            guest.sprinting = false;
                            guest.abilities.flying = false;
                        });
                    }
                    self.common.selected = 0;
                    self.common.level.selected_slot = 0;
                }
                "player_flags" => {
                    // The owner's mode, abilities and movement keys: what a gamemode or privilege change moves.
                    let state = self.harness_owner(|g| -> Result<Value> {
                        let owner = g
                            .server
                            .serving
                            .as_ref()
                            .map(|serving| serving.owner)
                            .ok_or("player flags: no server")?;
                        let guest = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|host| {
                                host.hub
                                    .guests
                                    .iter()
                                    .find(|guest| guest.uuid == owner && guest.placed)
                            })
                            .ok_or("player flags: owner is not connected")?;
                        Ok(json!({
                            "game_mode": guest.game_mode,
                            "instabuild": guest.abilities.instabuild,
                            "may_fly": guest.abilities.may_fly,
                            "flying": guest.abilities.flying,
                            "sneaking": guest.sneaking,
                            "sprinting": guest.sprinting,
                        }))
                    })?;
                    let record = json!({"cmd":format!("#player_flags {}",op["label"].as_str().unwrap_or("")),"messages":[],"results":[],"state":state});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "teleport_state" => {
                    // The pending ClientboundPlayerPositionPacket the client has yet to accept.
                    let state = self.harness_owner(|g| -> Result<Value> {
                        let owner = g
                            .server
                            .serving
                            .as_ref()
                            .map(|serving| serving.owner)
                            .ok_or("teleport state: no server")?;
                        let guest = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|host| {
                                host.hub
                                    .guests
                                    .iter()
                                    .find(|guest| guest.uuid == owner && guest.placed)
                            })
                            .ok_or("teleport state: owner is not connected")?;
                        let at = guest.awaiting_teleport.map_or(guest.position, |(_, at)| at);
                        Ok(json!({"awaiting": guest.awaiting_teleport.is_some(), "position": at}))
                    })?;
                    let record = json!({"cmd":format!("#teleport_state {}",op["label"].as_str().unwrap_or("")),"messages":[],"results":[],"state":state});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "movement_state" => {
                    // handleClientTickEnd's bookkeeping: known movement, the tick's move and the ground flag.
                    let state = self.harness_owner(|g| -> Result<Value> {
                        let owner = g
                            .server
                            .serving
                            .as_ref()
                            .map(|serving| serving.owner)
                            .ok_or("movement state: no server")?;
                        let guest = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|host| {
                                host.hub
                                    .guests
                                    .iter()
                                    .find(|guest| guest.uuid == owner && guest.placed)
                            })
                            .ok_or("movement state: owner is not connected")?;
                        Ok(json!({
                            "known_movement": guest.known_movement,
                            "received_position": guest.position_this_tick,
                            "on_ground": guest.on_ground,
                        }))
                    })?;
                    let record = json!({"cmd":format!("#movement_state {}",op["label"].as_str().unwrap_or("")),"messages":[],"results":[],"state":state});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "player_state" => {
                    let state = self.harness_owner(|g| {
                        let p = g.player.as_ref().ok_or("player state: no actor")?;
                        let mut loaded = Vec::new();
                        let mut done = std::collections::BTreeMap::new();
                        for a in g.adv.tree.list.iter().filter(|a| a.id.starts_with("h311:")) {
                            loaded.push(a.id.clone()); done.insert(a.id.clone(),g.adv.progress.done(a));
                        }
                        loaded.sort();
                        Ok(json!({"health":p.health.health(),"poison_ticks":g.potions.effects.list.iter().find(|e|e.id=="poison").map_or(0,|e|e.duration),"loaded":loaded,"done":done}))
                    })?;
                    let record = json!({"cmd":format!("#player_state {}",op["label"].as_str().unwrap_or("")),"messages":[],"results":[],"state":state});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "align_game_time" => {
                    #[cfg(feature = "state-digest")]
                    if transcript
                        .as_ref()
                        .is_some_and(super::state_transcript::TranscriptWriter::is_enabled)
                    {
                        return Err(
                            "align_game_time is not permitted while state_transcript is enabled"
                                .into(),
                        );
                    }
                    let target = op["target"]
                        .as_i64()
                        .ok_or("align_game_time: missing target")?;
                    let current = self.harness_owner(|g| Ok(g.world.game_time))?;
                    if current > target {
                        return Err("align_game_time: target is in the past".into());
                    }
                    for _ in current..target {
                        if Instant::now() > deadline {
                            return Err("align_game_time: deadline exceeded".into());
                        }
                        self.tick_server(false)?;
                    }
                    if self.harness_owner(|g| Ok(g.world.game_time))? != target {
                        return Err("align_game_time: ticks did not reach the target".into());
                    }
                }
                "tick" => {
                    self.server.chat_capture = Some(Vec::new());
                    let paced_start = Instant::now();
                    for i in 0..op["n"].as_u64().unwrap_or(1) {
                        // The oracle's profile resolver answers at once; the
                        // game's asks the services (none here: they refuse at
                        // once) on a thread, which a tick can outrun.
                        let asked = Instant::now();
                        while self.profile_fetches_pending()
                            && asked.elapsed() < Duration::from_secs(10)
                        {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        #[cfg(feature = "state-digest")]
                        let tick_guard = transcript
                            .as_mut()
                            .and_then(|writer| writer.begin_tick(self));
                        self.tick_server(false)?;
                        #[cfg(feature = "state-digest")]
                        {
                            drop(tick_guard);
                            if let Some(writer) = transcript.as_mut() {
                                writer.record_point(self, script_line, true)?;
                            }
                        }
                        if let Some(ms) = op["pace_ms"].as_u64() {
                            std::thread::sleep(
                                Duration::from_millis(ms * (i + 1))
                                    .saturating_sub(paced_start.elapsed()),
                            );
                        }
                    }
                    if op["pace_ms"].is_number() {
                        eprintln!(
                            "harness paced wait: {} ticks, {} ms",
                            op["n"],
                            paced_start.elapsed().as_millis()
                        );
                    }
                    let messages = self.server.chat_capture.take().unwrap_or_default();
                    if op["record"].as_bool() == Some(true) {
                        let record = json!({
                            "cmd": "#tick",
                            "messages": messages.iter().map(spans).collect::<Vec<_>>(),
                            "results": [],
                        });
                        out.push_str(&record.to_string());
                        out.push('\n');
                    }
                }
                "settle" => {
                    // Finish portal arrivals using connection-only passes too.
                    while !self.server.server_trips.is_empty() {
                        self.tick_server(true)?;
                        if Instant::now() > deadline {
                            return Err("command harness: portal did not arrive".into());
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    self.harness_owner(|g| g.harness_settle(deadline, op.get("required_chunks")))?;
                }
                "use_item" if op.get("sequence").is_some() => {
                    // Exercise the connected owner's normal server packet route.
                    let sequence = op["sequence"].as_i64().unwrap_or(0) as i32;
                    let yaw = op["yaw"].as_f64().unwrap_or(0.0) as f32;
                    let pitch = op["pitch"].as_f64().unwrap_or(0.0) as f32;
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    self.in_owner_level(|g| -> Result<()> {
                        let conn = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .find(|guest| guest.uuid == owner && guest.placed)
                                    .map(|guest| guest.conn)
                            })
                            .ok_or("command harness: owner is not connected")?;
                        g.lan_guest_packet(
                            conn,
                            sunrise_protocol::packets::play::Serverbound::UseItem(
                                sunrise_protocol::packets::play::UseItem {
                                    hand: 0,
                                    yaw,
                                    pitch,
                                    sequence,
                                },
                            ),
                        );
                        let ack = g.server.lan.as_ref().is_some_and(|host| {
                            host.hub
                                .guest(conn)
                                .is_some_and(|guest| guest.ack_up_to.get() >= sequence)
                        });
                        if !ack {
                            return Err("command harness: UseItem was not acknowledged".into());
                        }
                        Ok(())
                    })?;
                }
                // Java produced the fixture file before this world was opened; map_state loads it.
                "crafter_max_map_fixture" => {}
                "boat_interact" => {
                    let uuid = u128::from_str_radix(
                        &op["uuid"]
                            .as_str()
                            .ok_or("boat click: missing UUID")?
                            .replace('-', ""),
                        16,
                    )?;
                    self.in_owner_level(|g| -> Result<()> {
                        let id = g
                            .boat_by_uuid(sunrise_sim::lan::playerdata::uuid_ints(uuid))
                            .ok_or("boat click: missing live boat")?;
                        let owner = g
                            .server
                            .serving
                            .as_ref()
                            .ok_or("boat click: no server")?
                            .owner;
                        let conn = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .find(|p| p.uuid == owner && p.placed)
                                    .map(|p| p.conn)
                            })
                            .ok_or("boat click: owner not connected")?;
                        g.lan_guest_packet(
                            conn,
                            sunrise_protocol::packets::play::Serverbound::Interact(
                                sunrise_protocol::packets::play::Interact {
                                    id: id as i32,
                                    hand: 0,
                                    location: [0.0; 3],
                                    secondary: false,
                                },
                            ),
                        );
                        Ok(())
                    })?;
                }
                "mob_interact" => {
                    // The owner's real Interact packet on a live mob, by UUID.
                    let uuid = u128::from_str_radix(
                        &op["uuid"]
                            .as_str()
                            .ok_or("mob click: missing UUID")?
                            .replace('-', ""),
                        16,
                    )?;
                    self.in_owner_level(|g| -> Result<()> {
                        let id = g
                            .mob_by_uuid(sunrise_sim::lan::playerdata::uuid_ints(uuid))
                            .filter(|id| {
                                g.entities
                                    .mobs
                                    .iter()
                                    .any(|m| m.core.id == *id && !m.removed)
                            })
                            .ok_or("mob click: missing live mob")?;
                        let owner = g
                            .server
                            .serving
                            .as_ref()
                            .ok_or("mob click: no server")?
                            .owner;
                        let conn = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .find(|p| p.uuid == owner && p.placed)
                                    .map(|p| p.conn)
                            })
                            .ok_or("mob click: owner not connected")?;
                        g.lan_guest_packet(
                            conn,
                            sunrise_protocol::packets::play::Serverbound::Interact(
                                sunrise_protocol::packets::play::Interact {
                                    id: id as i32,
                                    hand: 0,
                                    location: [0.0; 3],
                                    secondary: false,
                                },
                            ),
                        );
                        Ok(())
                    })?;
                }
                "player_command" => {
                    // The owner's real ServerboundPlayerCommandPacket, through the
                    // server's own handler (START_RIDING_JUMP is action 3).
                    let action = match op["action"].as_str() {
                        Some("start_riding_jump") => 3,
                        Some("stop_riding_jump") => 4,
                        _ => return Err("player command: unknown action".into()),
                    };
                    let data = op["data"].as_i64().ok_or("player command: missing data")? as i32;
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    self.in_owner_level(|g| -> Result<()> {
                        let (conn, id) = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .find(|p| p.uuid == owner && p.placed)
                                    .map(|p| (p.conn, p.entity_id))
                            })
                            .ok_or("player command: owner not connected")?;
                        g.server.lan.as_ref().ok_or("player command: no hub")?;
                        g.lan_guest_packet(
                            conn,
                            sunrise_protocol::packets::play::Serverbound::PlayerCommand(
                                sunrise_protocol::packets::play::PlayerCommand { id, action, data },
                            ),
                        );
                        Ok(())
                    })?;
                }
                "use_item" => {
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    self.in_owner_level(|g| -> Result<()> {
                        let conn = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .find(|guest| guest.uuid == owner && guest.placed)
                                    .map(|guest| guest.conn)
                            })
                            .ok_or("command harness: owner is not connected")?;
                        g.lan_guest_packet(
                            conn,
                            sunrise_protocol::packets::play::Serverbound::UseItem(
                                sunrise_protocol::packets::play::UseItem {
                                    hand: 0,
                                    sequence: 0,
                                    yaw: 0.0,
                                    pitch: 0.0,
                                },
                            ),
                        );
                        Ok(())
                    })?;
                }
                "frame_map_state" => {
                    // Read saved-map association and live decorations, not network delivery.
                    let uuid = u128::from_str_radix(
                        &op["uuid"]
                            .as_str()
                            .ok_or("frame map: missing UUID")?
                            .replace('-', ""),
                        16,
                    )?;
                    let map_id = op["id"].as_i64().ok_or("frame map: missing map id")? as i32;
                    let state = self.harness_owner(|g| {
                        let Some(super::commands::Target::Frame(id)) = g.target_by_uuid(uuid) else {
                            return Err("frame map: UUID is not a live frame".into());
                        };
                        let actual = *g.persist.uuids.get(&id).ok_or("frame map: no UUID")?;
                        let frame = g.entities.item_frames.iter().find(|f| f.id == id)
                            .ok_or("frame map: missing frame")?.clone();
                        if sunrise_sim::lan::playerdata::ints_uuid(actual) != uuid {
                            return Err("frame map: UUID mismatch".into());
                        }
                        let map = g.map(map_id).ok_or("frame map: no backed map")?;
                        let saved = map.to_nbt();
                        let data = saved.get("data").ok_or("frame map: no saved data compound")?;
                        let records = match data.get("frames") {
                            None => &[][..], // the CODEC omits an empty list
                            Some(sunrise_core::nbt::Tag::List(list)) => list.as_slice(),
                            _ => return Err("frame map: frames is not a list".into()),
                        };
                        let record = records.iter().find(|r|
                            sunrise_sim::save::number(r.get("entity_id")) == Some(i64::from(id)));
                        let pos = record.map(|r| match r.get("pos") {
                            Some(sunrise_core::nbt::Tag::IntArray(pos)) => Ok(pos.clone()),
                            _ => Err("frame map: invalid saved position"),
                        }).transpose()?;
                        let rotation = record.map(|r|
                            sunrise_sim::save::number(r.get("rotation"))
                                .ok_or("frame map: missing rotation")).transpose()?;
                        Ok(json!({"id":map_id,"uuid":actual,"kind":frame.kind(),"pos":frame.pos,
                            "center":map.center,"scale":map.scale,"dimension":map.dimension,
                            "saved":record.is_some(),"saved_pos":pos,"saved_rotation":rotation,
                            "decoration":map.decorations.iter().any(|d|d.key==super::maps::Key::Frame(id as i32)),
                            "frame_records":records.len(),
                            "frame_decorations":map.decorations.iter().filter(|d|d.sprite=="map/decorations/frame").count()}))
                    })?;
                    out.push_str(
                        &json!({"cmd":format!("#frame_map {}",op["label"].as_str().unwrap_or("")),
                        "messages":[],"results":[],"state":state})
                        .to_string(),
                    );
                    out.push('\n');
                }
                "map_carried" => {
                    self.harness_owner(|g| {
                        g.tick_maps();
                        Ok(())
                    })?;
                }
                "craft_menu_click" | "craft_menu_state" | "craft_menu_close" => {
                    let owner = self.server.serving.as_ref().ok_or("no server")?.owner;
                    let state = self.in_owner_level(|g| -> Result<Value> {
                        let conn = g.server.lan.as_ref().and_then(|h| h.hub.guests.iter()
                            .find(|p| p.uuid == owner && p.placed).map(|p| p.conn))
                            .ok_or("craft fixture: no connected owner")?;
                        (|| -> Result<Value> {
                            let host = g.server.lan.as_ref().ok_or("no hub")?;
                            let (window, revision, _, _) = host.menus.get(&conn)
                                .and_then(|p| p.crafting.table.as_ref())
                                .ok_or("craft fixture: crafting menu not open")?;
                            let (window, revision) = (*window, *revision);
                            if op["op"] == "craft_menu_click" {
                                // Revision last sent by the real table-content sync, never a fixed 0.
                                eprintln!("craft fixture click: window={window}, revision={revision}");
                                g.lan_guest_packet(conn,
                                    sunrise_protocol::packets::play::Serverbound::ContainerClick(
                                        sunrise_protocol::packets::play::ContainerClick {
                                            container: window, state: revision,
                                            slot: op["slot"].as_i64().ok_or("click slot")? as i16,
                                            button: op["button"].as_i64().unwrap_or(0) as i8,
                                            input: op["input"].as_i64().unwrap_or(0) as i32,
                                            changed: Vec::new(), carried: None,
                                        }));
                                return Ok(Value::Null);
                            }
                            if op["op"] == "craft_menu_close" {
                                g.lan_guest_packet(conn,
                                    sunrise_protocol::packets::play::Serverbound::ContainerClose(
                                        sunrise_protocol::packets::play::ContainerClose { container: window }));
                                return Ok(Value::Null);
                            }
                            let (_, _, menu, _) = host.menus.get(&conn)
                                .and_then(|p| p.crafting.table.as_ref()).unwrap();
                            if menu.kind() != sunrise_sim::menu::Kind::Crafting {
                                return Err("craft fixture: wrong menu kind".into());
                            }
                            let guest = host.hub.guest(conn).ok_or("no guest")?;
                            let stack = |s: Option<&sunrise_items::items::ItemStack>| {
                                s.map(|s| json!([&*s.item, s.count,
                                    s.data().and_then(|d| d.map_id),
                                    s.data().and_then(|d| d.map_post_processing)]))
                            };
                            // Table's ten slots plus the owner's live inventory in menu order.
                            let slots: Vec<_> = (0..10).map(|i| stack(menu.slot(i)))
                                .chain((9..36).chain(0..9).map(|i| stack(guest.inventory[i].as_ref())))
                                .collect();
                            Ok(json!({"window": window, "kind": "minecraft:crafting",
                                "slots": slots, "carried": stack(guest.carried.as_ref()).unwrap_or_else(|| json!([]))}))
                        })()
                    })?;
                    if op["op"] == "craft_menu_state" {
                        let record = json!({"cmd": format!("#craft_menu {}", op["label"].as_str().unwrap_or("")),
                            "state": state, "messages": [], "results": []});
                        out.push_str(&record.to_string());
                        out.push('\n');
                    }
                }
                "map_files" => {
                    let state = self.harness_owner(|g| {
                        use sunrise_core::nbt::Tag;
                        g.save_maps();
                        let directory = g.server.world_root.join("data/minecraft/maps");
                        let maps: Vec<_> = op["ids"].as_array().ok_or("map IDs")?.iter().map(|id| {
                            let path = directory.join(format!("{}.dat", id.as_i64().unwrap()));
                            sunrise_sim::save::read_dat(&path).map(|root| {
                                let data = root.get("data").unwrap_or(&root);
                                let number = |key| match data.get(key) {
                                    Some(Tag::Int(v)) => *v, Some(Tag::Byte(v)) => i32::from(*v), _ => 0,
                                };
                                let colors = match data.get("colors") {
                                    Some(Tag::ByteArray(bytes)) => Some(bytes.len()), _ => None,
                                };
                                json!({"scale": number("scale"), "locked": number("locked") != 0,
                                    "center": [number("xCenter"), number("zCenter")],
                                    "dimension": sunrise_sim::save::text(data.get("dimension")),
                                    "byte_array_length": colors})
                            })
                        }).collect();
                        let last = sunrise_sim::save::read_dat(&directory.join("last_id.dat"))
                            .and_then(|tag| match tag.get("data").and_then(|d| d.get("map")) {
                                Some(Tag::Int(v)) => Some(*v), _ => None,
                            });
                        Ok(json!({"maps": maps, "last_id": last}))
                    })?;
                    out.push_str(
                        &json!({"cmd": "#map_files", "state": state,
                        "messages": [], "results": []})
                        .to_string(),
                    );
                    out.push('\n');
                }
                "map_state" => {
                    let id = op["id"].as_i64().ok_or("command harness: map id")? as i32;
                    let value = self.harness_owner(|g| {
                        Ok(match g.map(id) {
                            Some(m) => {
                                let mut value = format!(
                                    "scale={},locked={},center={},{}",
                                    m.scale, m.locked, m.center[0], m.center[1]
                                );
                                if op["red_x"].as_bool().unwrap_or(false) {
                                    let count = m
                                        .decorations
                                        .iter()
                                        .filter(|d| d.sprite == "map/decorations/red_x")
                                        .count();
                                    value.push_str(&format!(",red_x={count}"));
                                }
                                value
                            }
                            None => "missing".to_owned(),
                        })
                    })?;
                    let record = json!({"cmd": format!("#map_state {id}"),
                        "messages": [spans(&Text::literal(value))], "results": []});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "light" => {
                    let pos = std::array::from_fn::<_, 3, _>(|i| {
                        op["pos"][i].as_i64().unwrap_or(0) as i32
                    });
                    let levels = self.harness_owner(|g| {
                        use sunrise_sim::mobs::spawn_rules::SpawnLevel;
                        let level = g.natural_level();
                        Ok([
                            level.block_light(pos[0], pos[1], pos[2]),
                            level.sky_light(pos[0], pos[1], pos[2]),
                        ])
                    })?;
                    let record = json!({"cmd": format!("#light {}", op["pos"]),
                        "messages": [], "results": levels.map(|v| (true, v))});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "merchant_saved_stats" => {
                    let (state, raw) = self.harness_owner(|g| {
                        g.load_stats();
                        if !g.stats.loaded { return Err("merchant stats not loaded".into()); }
                        g.save_stats();
                        let uuid = g.level.player_uuid.ok_or("merchant stats UUID")?;
                        let path = super::stats::player_json(&g.server.world_root, "stats", uuid);
                        let raw = std::fs::read_to_string(path)?;
                        let saved: Value = serde_json::from_str(&raw)?;
                        let value = |ty: &str, key: &str| saved["stats"][ty][key].as_i64().unwrap_or(0);
                        Ok((json!({"uuid":uuid,"books":value("minecraft:crafted","minecraft:bookshelf"),
                            "glass":value("minecraft:crafted","minecraft:glass"),
                            "trades":value("minecraft:custom","minecraft:traded_with_villager")}), raw))
                    })?;
                    let label = op["label"].as_str().unwrap_or("");
                    std::fs::write(
                        output.with_file_name(format!("native-merchant-stats-{label}.json")),
                        raw,
                    )?;
                    out.push_str(
                        &json!({"cmd":format!("#merchant_saved_stats {label}"),
                        "messages":[],"results":[],"state":state})
                        .to_string(),
                    );
                    out.push('\n');
                }
                "merchant_action" | "merchant_state" => {
                    let observe = op["op"] == "merchant_state";
                    let state = self.in_owner_level(|g| -> Result<Value> {
                        let host = g.server.lan.as_ref().ok_or("merchant oracle: no hub")?;
                        let owner = g
                            .server.serving
                            .as_ref()
                            .ok_or("merchant oracle: no server")?
                            .owner;
                        let conn = host
                            .hub
                            .guests
                            .iter()
                            .find(|p| p.uuid == owner && p.placed)
                            .ok_or("merchant oracle: owner not connected")?
                            .conn;
                        if observe {
                            return Ok(g
                                .harness_merchant(host, conn)
                                .ok_or("merchant oracle: no live menu")?
                                .2);
                        }
                        use sunrise_protocol::packets::play::{self, Serverbound as S};
                        let packet = match op["action"].as_str().unwrap_or("") {
                            "open" => {
                                let uuid = u128::from_str_radix(
                                    op["uuid"]
                                        .as_str()
                                        .ok_or("merchant oracle: UUID")?
                                        .replace('-', "")
                                        .as_str(),
                                    16,
                                )?;
                                let Some(super::commands::Target::Mob(id)) =
                                    g.target_by_uuid(uuid)
                                else {
                                    return Err("merchant oracle: missing live mob".into());
                                };
                                S::Interact(play::Interact {
                                    id: id as i32,
                                    hand: 0,
                                    location: [0.0; 3],
                                    secondary: false,
                                })
                            }
                            "select" => S::SelectTrade(play::SelectTrade {
                                item: op["index"].as_i64().unwrap_or(0) as i32,
                            }),
                            "click" => {
                                let (container, state, _) = g
                                    .harness_merchant(host, conn)
                                    .ok_or("merchant oracle: no menu")?;
                                S::ContainerClick(play::ContainerClick {
                                    container,
                                    state,
                                    slot: op["slot"].as_i64().ok_or("merchant oracle: slot")?
                                        as i16,
                                    button: op["button"].as_i64().unwrap_or(0) as i8,
                                    input: op["input"].as_i64().unwrap_or(0) as i32,
                                    changed: Vec::new(),
                                    carried: None,
                                })
                            }
                            "close" => S::ContainerClose(play::ContainerClose {
                                container: g
                                    .harness_merchant(host, conn)
                                    .ok_or("merchant oracle: no menu")?
                                    .0,
                            }),
                            _ => return Err("merchant oracle: unknown action".into()),
                        };
                        eprintln!("merchant action receipt: action={} owner={owner:032x} conn={conn} menu={:?} clock={}",
                            op["action"], g.harness_merchant(host, conn).map(|(w, r, _)| (w, r)), g.world.game_time);
                        g.lan_guest_packet(conn, packet);
                        Ok(Value::Null)
                    })?;
                    if observe {
                        let mut state = state;
                        if !op["offer_packets"].as_bool().unwrap_or(false) {
                            state.as_object_mut().unwrap().remove("sent_offers");
                            for offer in state["offers"].as_array_mut().unwrap() {
                                offer.as_object_mut().unwrap().remove("demand");
                            }
                        }
                        out.push_str(&json!({"cmd":format!("#merchant_state {}",op["label"].as_str().unwrap_or("")),
                            "messages":[],"results":[],"state":state}).to_string());
                        out.push('\n');
                    }
                }
                "menu_state" => {
                    let (_, own_slots, window, state) = self.harness_owner_menu()?;
                    let mut menu = json!({"own_slots": own_slots});
                    if op["extended"].as_bool() == Some(true) {
                        menu["window"] = json!(window);
                        menu["state_id"] = json!(state);
                    }
                    let record = json!({"cmd": format!("#menu_state {}", op["label"].as_str().unwrap_or("")),
                        "messages": [], "results": [], "state": menu});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "place_player" => {
                    // A real server teleport; the bumped counter and cleared challenge make a late client ack stale.
                    let pos = std::array::from_fn(|i| op["pos"][i].as_f64().unwrap_or(0.0));
                    let yaw = op["yaw"].as_f64().unwrap_or(0.0) as f32;
                    let pitch = op["pitch"].as_f64().unwrap_or(0.0) as f32;
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    let (conn, challenge) = self.in_owner_level(|g| -> Result<(u32, i32)> {
                        let index = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .position(|guest| guest.uuid == owner && guest.placed)
                            })
                            .ok_or("place player: owner is not connected")?;
                        let host = g.server.lan.as_mut().ok_or("place player: no hub")?;
                        host.hub.teleport(index, Some(pos));
                        let guest = &host.hub.guests[index];
                        Ok((guest.conn, guest.teleport_counter))
                    })?;
                    self.in_owner_level(|g| -> Result<()> {
                        if let Some(host) = g.server.lan.as_mut()
                            && let Some(index) =
                                host.hub.guests.iter().position(|guest| guest.conn == conn)
                        {
                            host.hub.guests.update(index, |guest| {
                                guest.teleport_counter = (challenge + 1) & 0x7FFF_FFFF;
                                guest.position_this_tick = false;
                                guest.awaiting_teleport = None;
                                guest.moves.clear();
                            });
                        }
                        if let Some(player) = g.player.as_mut() {
                            player.position =
                                sunrise_core::geometry::Vec3::new(pos[0], pos[1], pos[2]);
                            player.yaw = yaw;
                            player.pitch = pitch;
                        }
                        Ok(())
                    })?;
                }
                "clear_teleport" => {
                    // Drop a setup teleport the live client may not have acked yet, without touching the counter.
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    self.in_owner_level(|g| -> Result<()> {
                        let index = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .position(|guest| guest.uuid == owner && guest.placed)
                            })
                            .ok_or("clear teleport: owner is not connected")?;
                        g.server
                            .lan
                            .as_mut()
                            .ok_or("clear teleport: no hub")?
                            .hub
                            .guests
                            .update(index, |guest| {
                                if let Some((_, at)) = guest.awaiting_teleport {
                                    guest.position = at;
                                    guest.previous_position = at;
                                }
                                guest.awaiting_teleport = None;
                                guest.teleport_counter = (guest.teleport_counter + 1) & 0x7FFF_FFFF;
                                guest.position_this_tick = false;
                            });
                        Ok(())
                    })?;
                }
                "teleport_challenge" => {
                    // A real server teleport left pending, so the injected ack matches a challenge the server made.
                    let pos = std::array::from_fn(|i| op["pos"][i].as_f64().unwrap_or(0.0));
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    self.in_owner_level(|g| -> Result<()> {
                        let index = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .position(|guest| guest.uuid == owner && guest.placed)
                            })
                            .ok_or("teleport challenge: owner is not connected")?;
                        let host = g.server.lan.as_mut().ok_or("teleport challenge: no hub")?;
                        // The same counter and awaiting state `Hub::teleport` makes, without a live client to race the ack.
                        host.hub.guests.update(index, |guest| {
                            guest.teleport_counter = (guest.teleport_counter + 1) & 0x7FFF_FFFF;
                            let id = guest.teleport_counter;
                            guest.position = pos;
                            guest.previous_position = pos;
                            guest.awaiting_teleport = Some((id, pos));
                            guest.last_reported = (pos, [guest.yaw, guest.pitch]);
                            guest.position_this_tick = false;
                            guest.moves.clear();
                        });
                        Ok(())
                    })?;
                }
                "use_entity" => {
                    // Exercise the connected owner's normal entity-interaction route.
                    let words = op["entity_uuid"]
                        .as_array()
                        .filter(|words| words.len() == 4)
                        .ok_or("use_entity: entity_uuid needs 4 words")?;
                    let uuid = words.iter().try_fold(0u128, |uuid, word| {
                        Some((uuid << 32) | u128::from(u32::try_from(word.as_i64()?).ok()?))
                    });
                    let uuid = uuid.ok_or("use_entity: entity_uuid words are out of range")?;
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    self.in_owner_level(|g| -> Result<()> {
                        let conn = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .find(|guest| guest.uuid == owner && guest.placed)
                                    .map(|guest| guest.conn)
                            })
                            .ok_or("use_entity: owner is not connected")?;
                        let id = g
                            .target_by_uuid(uuid)
                            .and_then(super::commands::target_id)
                            .ok_or("use_entity: target entity is not loaded")?;
                        g.lan_guest_packet(
                            conn,
                            sunrise_protocol::packets::play::Serverbound::Interact(
                                sunrise_protocol::packets::play::Interact {
                                    id: i32::try_from(id)
                                        .map_err(|_| "use_entity: target id out of range")?,
                                    hand: 0,
                                    location: [0.5, 0.5, 0.5],
                                    secondary: false,
                                },
                            ),
                        );
                        Ok(())
                    })?;
                }
                "boat_state" => {
                    let state = self.in_owner_level(|g| -> Result<Value> {
                        let owner = g
                            .server
                            .serving
                            .as_ref()
                            .map(|serving| serving.owner)
                            .ok_or("boat_state: no server")?;
                        let vehicle = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .find(|guest| guest.uuid == owner && guest.placed)
                            })
                            .and_then(|guest| guest.vehicle);
                        let boat = vehicle.and_then(|id| {
                            g.common
                                .entities
                                .boats
                                .iter()
                                .find(|boat| boat.core.id == id)
                        });
                        Ok(json!({
                            "riding": vehicle.is_some(),
                            "boat": boat.is_some(),
                            "paddling": boat.map_or(json!([false, false]),
                                |boat| json!([boat.paddling[0], boat.paddling[1]])),
                        }))
                    })?;
                    let record = json!({"cmd": format!("#boat_state {}", op["label"].as_str().unwrap_or("")),
                        "messages": [], "results": [], "state": state});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "lock_state" => {
                    let record = json!({"cmd": "#lock_state", "messages": [], "results": [],
                        "state": {"locked": self.common.level.difficulty_locked}});
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "lock" => {
                    self.common.level.difficulty_locked = op["locked"].as_bool().unwrap_or(false);
                }
                "close_menu" => {
                    let (conn, _, window, _) = self.harness_owner_menu()?;
                    self.in_owner_level(|g| -> Result<()> {
                        g.lan_guest_packet(
                            conn,
                            sunrise_protocol::packets::play::Serverbound::ContainerClose(
                                sunrise_protocol::packets::play::ContainerClose {
                                    container: window,
                                },
                            ),
                        );
                        Ok(())
                    })?;
                }
                "use_block" => {
                    // Exercise the connected owner's normal server packet route.
                    let pos = std::array::from_fn(|i| op["pos"][i].as_i64().unwrap_or(0) as i32);
                    let sequence = op["sequence"].as_i64().unwrap_or(0) as i32;
                    let face = op["face"].as_i64().unwrap_or(1) as i32;
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    self.in_owner_level(|g| -> Result<()> {
                        let conn = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| {
                                h.hub
                                    .guests
                                    .iter()
                                    .find(|guest| guest.uuid == owner && guest.placed)
                                    .map(|guest| guest.conn)
                            })
                            .ok_or("command harness: owner is not connected")?;
                        g.lan_guest_packet(
                            conn,
                            sunrise_protocol::packets::play::Serverbound::UseItemOn(
                                sunrise_protocol::packets::play::UseItemOn {
                                    hand: 0,
                                    pos,
                                    face,
                                    cursor: [0.5, 1.0, 0.5],
                                    inside: false,
                                    world_border: false,
                                    sequence,
                                },
                            ),
                        );
                        if !g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|h| h.hub.guest(conn))
                            .is_some_and(|p| p.ack_up_to.get() >= sequence)
                        {
                            return Err("use block: owner packet was not acknowledged".into());
                        }
                        Ok(())
                    })?;
                }
                "packet_inject" => {
                    // A fixed payload decoded with the connection's contextual reader and delivered through the LAN hub's real ingress.
                    let name = op["name"].as_str().ok_or("packet_inject: no name")?;
                    let mut payload = packet_payload(op["payload_hex"].as_str().unwrap_or(""))?;
                    use sunrise_protocol::ids::play::serverbound as ids;
                    // The full inbound matrix passes the protocol id directly; the eight named Wave-2 cases keep their names.
                    let id = if let Some(id) = op["id"].as_i64() {
                        i32::try_from(id).map_err(|_| "packet_inject: id out of range")?
                    } else {
                        match name {
                            "punch" => ids::PUNCH,
                            "set_carried_item" => ids::SET_CARRIED_ITEM,
                            "player_command" => ids::PLAYER_COMMAND,
                            "player_input" => ids::PLAYER_INPUT,
                            "move_player_pos" => ids::MOVE_PLAYER_POS,
                            "pick_item_from_block" => ids::PICK_ITEM_FROM_BLOCK,
                            "change_difficulty" => ids::CHANGE_DIFFICULTY,
                            "use_item_on" => ids::USE_ITEM_ON,
                            other => {
                                return Err(format!("packet_inject: unknown name {other}").into());
                            }
                        }
                    };
                    let owner_id_prefix = op["owner_id_prefix"].as_bool().unwrap_or(false);
                    let target_uuid = match op["entity_uuid"].as_array() {
                        Some(words) if words.len() == 4 => {
                            let mut out = [0i32; 4];
                            for (slot, word) in out.iter_mut().zip(words) {
                                *slot = word
                                    .as_i64()
                                    .and_then(|word| i32::try_from(word).ok())
                                    .ok_or("packet_inject: entity_uuid words are out of range")?;
                            }
                            Some(out)
                        }
                        Some(_) => return Err("packet_inject: entity_uuid needs 4 words".into()),
                        None => None,
                    };
                    let target_id_varint = op["target_id_varint"]
                        .as_u64()
                        .map(usize::try_from)
                        .transpose()
                        .map_err(|_| "packet_inject: target_id_varint out of range")?;
                    let menu = op["window"].as_str() == Some("open");
                    let state = op["state_id"].as_str() == Some("current");
                    let teleport =
                        matches!(op["teleport_id"].as_str(), Some("current" | "pending"));
                    // The Java oracle is an op (permission 4, creative). `perm_level` demotes the owner for this one injection.
                    let perm_level = op["perm_level"]
                        .as_u64()
                        .map(|level| u8::try_from(level.min(4)).unwrap_or(4));
                    let owner = self
                        .server
                        .serving
                        .as_ref()
                        .ok_or("command harness: no server")?
                        .owner;
                    let record = op["record"].as_bool() != Some(false);
                    let outcome = self.in_owner_level(|g| -> Result<Value> {
                        let (conn, owner_id, prior) = g
                            .server
                            .lan
                            .as_mut()
                            .and_then(|h| {
                                let index = h
                                    .hub
                                    .guests
                                    .iter()
                                    .position(|guest| guest.uuid == owner && guest.placed)?;
                                let before = h.hub.guests.get(index)?;
                                Some((before.conn, before.entity_id, before.permission))
                            })
                            .ok_or("command harness: owner is not connected")?;
                        let restore = |g: &mut Self| {
                            if let Some(host) = g.server.lan.as_mut() {
                                host.hub.guests.update_connection(conn, |guest| {
                                    guest.permission = prior;
                                });
                            }
                        };
                        let (window, state_id) = g.harness_owner_menu().map_or((0, 0), |m| (m.2, m.3));
                        let target_id: u32 = match target_uuid {
                            Some(words) => {
                                let uuid = (u128::from(words[0] as u32) << 96)
                                    | (u128::from(words[1] as u32) << 64)
                                    | (u128::from(words[2] as u32) << 32)
                                    | u128::from(words[3] as u32);
                                match g.target_by_uuid(uuid).and_then(super::commands::target_id) {
                                    Some(id) => id,
                                    None => {
                                        restore(g);
                                        return Ok(json!({"decode": "error", "error": "packet_inject: target entity is not loaded"}));
                                    }
                                }
                            }
                            None => u32::try_from(owner_id)
                                .map_err(|_| "packet_inject: owner id out of range")?,
                        };
                        if menu {
                            let nth = op["window_index"].as_u64().unwrap_or(0) as usize;
                            packet_replace_varint(&mut payload, nth, window)?;
                        }
                        if state {
                            packet_replace_varint(&mut payload, 1, state_id)?;
                        }
                        if teleport {
                            let pending = op["teleport_id"].as_str() == Some("pending");
                            let id = if pending {
                                g.server
                                    .lan
                                    .as_ref()
                                    .and_then(|host| host.hub.guest(conn))
                                    .and_then(|guest| guest.awaiting_teleport.map(|(id, _)| id))
                                    .ok_or("packet_inject: no teleport challenge")?
                            } else {
                                g.server
                                    .lan
                                    .as_ref()
                                    .and_then(|host| host.hub.guest(conn))
                                    .map_or(0, |guest| guest.teleport_counter)
                            };
                            packet_replace_varint(&mut payload, 0, id)?;
                        }
                        if let Some(nth) = target_id_varint {
                            packet_replace_varint(&mut payload, nth, target_id as i32)?;
                        }
                        let prefix = target_id_varint.is_none()
                            && (owner_id_prefix || target_uuid.is_some());
                        let body = if prefix {
                            let mut w = sunrise_core::vanilla_bytes::Writer::new();
                            w.varint(target_id as i32);
                            w.bytes(&payload);
                            w.data
                        } else {
                            payload.clone()
                        };
                        let decoded = {
                            let host = g.server.lan.as_ref().ok_or("command harness: no hub")?;
                            let guest = host.hub.guest(conn).ok_or("command harness: owner is not connected")?;
                            sunrise_protocol::packets::play::Serverbound::decode_reader(
                                id,
                                sunrise_protocol::buf::Reader::with_payload_codecs(
                                    &body,
                                    &guest.sender.payload_transport().local.codecs,
                                )
                                .with_names(&host.hub.sync.dynamic),
                            )
                            .and_then(sunrise_sim::lan::conn::checked_play)
                        };
                        let packet = match decoded {
                            Ok(packet) => packet,
                            Err(error) => {
                                restore(g);
                                return Ok(json!({"decode": "error", "error": error.to_string()}));
                            }
                        };
                        if op["decode_only"].as_bool() == Some(true) {
                            restore(g);
                            return Ok(json!({"decode": "ok", "delivered": "decoder-only"}));
                        }
                        // The connection thread drops a negative block-change sequence before any handler runs.
                        if let sunrise_protocol::packets::play::Serverbound::UseItem(p) = &packet
                            && p.sequence < 0
                        {
                            restore(g);
                            return Ok(json!({"decode": "ok", "skipped": "negative sequence"}));
                        }
                        if let sunrise_protocol::packets::play::Serverbound::UseItemOn(p) = &packet
                            && p.sequence < 0
                        {
                            restore(g);
                            return Ok(json!({"decode": "ok", "skipped": "negative sequence"}));
                        }
                        // The full matrix passes a protocol id; only its privileged cases demote the owner.
                        let full_matrix = op["id"].is_i64();
                        let index = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|host| host.hub.guests.iter().position(|g| g.conn == conn))
                            .ok_or("command harness: owner is not connected")?;
                        // Input queued before the injection waits, so the override covers only this packet's pass.
                        let held_back = full_matrix.then(|| {
                            g.server
                                .lan
                                .as_mut()
                                .map(|host| host.hub.guests.update(index, |guest| std::mem::take(&mut guest.inbox)))
                                .unwrap_or_default()
                        });
                        // A tee sender records the replies this packet's handlers send and still delivers them.
                        let (capture, captured) = std::sync::mpsc::channel();
                        let probe = sunrise_sim::lan::PlayerSender::new(
                            capture,
                            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        );
                        let probe_handle = probe.clone();
                        let original = full_matrix.then(|| {
                            g.server.lan.as_mut().map(|host| {
                                host.hub.guests.update(index, |guest| {
                                    std::mem::replace(&mut guest.sender, probe)
                                })
                            })
                        }).flatten();
                        if let Some(level) = perm_level
                            && let Some(host) = g.server.lan.as_mut()
                        {
                            // The fixture's game mode owns the abilities; only the permission level is forced.
                            host.hub.guests.update(index, |guest| guest.permission = level);
                        }
                        if let Some(host) = g.server.lan.as_mut() {
                            host.hub.guests.update(index, |guest| {
                                guest
                                    .inbox
                                    .push_back(sunrise_sim::lan::guest::InboxItem::Packet(packet, None));
                            });
                        }
                        // One real LAN pass: poll, the hub's move/input/flight/settings/chunk-ack/ping handling, then the game handlers.
                        g.server.level_pass.packets_drained = false;
                        g.tick_lan_packets();
                        probe_handle.flush();
                        let captured: Vec<sunrise_sim::lan::Out> = captured.try_iter().collect();
                        let (kicked, left) = g
                            .server
                            .lan
                            .as_ref()
                            .and_then(|host| host.hub.guest(conn))
                            .map_or((true, "left".to_owned()), |guest| {
                                (!guest.play_connection_open(), guest.left_reason.clone())
                            });
                        restore(g);
                        let mut replies = Vec::new();
                        if let Some(original) = original {
                            if let Some(host) = g.server.lan.as_mut() {
                                host.hub.guests.update(index, |guest| guest.sender = original.clone());
                            }
                            original.flush();
                            for sent in captured {
                                match sent {
                                    sunrise_sim::lan::Out::Packet(body) => {
                                        replies.push(packet_name(&body));
                                        original.send(body);
                                    }
                                    sunrise_sim::lan::Out::Packets(bodies) => {
                                        for body in bodies {
                                            replies.push(packet_name(&body));
                                            original.send(body);
                                        }
                                    }
                                    sunrise_sim::lan::Out::Disconnect(reason) => {
                                        original.disconnect(reason);
                                    }
                                }
                            }
                        }
                        if let Some(held_back) = held_back
                            && let Some(host) = g.server.lan.as_mut()
                        {
                            host.hub.guests.update(index, |guest| {
                                for item in held_back.into_iter().rev() {
                                    guest.inbox.push_front(item);
                                }
                            });
                        }
                        Ok(json!({"decode": "ok", "delivered": "hub", "kicked": kicked,
                                  "left": left, "replies": replies}))
                    })?;
                    if record {
                        let ok = outcome["decode"] == "ok";
                        out.push_str(
                            &json!({"cmd":format!("#packet_inject {name}"),"messages":[],"results":[[ok,0]],"packet":outcome})
                                .to_string(),
                        );
                        out.push('\n');
                    }
                }
                "crafter_tick" => {
                    let [x, y, z] =
                        std::array::from_fn(|i| op["pos"][i].as_i64().unwrap_or(0) as i32);
                    self.harness_owner(|g| {
                        let state = g.world.block(x, y, z);
                        let name = &*g.res.facts().get(state).name;
                        if name != "minecraft:crafter" && name != "minecraft:dispenser" {
                            return Err(
                                "command harness: crafter tick without a crafter or dispenser"
                                    .into(),
                            );
                        }
                        g.dispense_from(sunrise_core::position::BlockPos::new(x, y, z), state)
                    })?;
                }
                "sync_randoms" => {
                    // docs/parity-workflow.md "Randoms that repeat". The script
                    // runs on the server thread, whose uniquifier this sets.
                    let field = |key: &str| {
                        op[key]
                            .as_i64()
                            .ok_or_else(|| format!("sync_randoms: no {key}"))
                    };
                    let (uniquifier, entity_id, level_seed) = (
                        field("uniquifier")?,
                        field("entity_id")?,
                        field("level_seed")?,
                    );
                    #[cfg(feature = "state-digest")]
                    let rand_value = match op.get("rand_value") {
                        None => None,
                        Some(v) => {
                            let n = v
                                .as_i64()
                                .ok_or("sync_randoms: `rand_value` must be an integer")?;
                            Some(
                                i32::try_from(n)
                                    .map_err(|_| "sync_randoms: `rand_value` out of i32 range")?,
                            )
                        }
                    };
                    #[cfg(feature = "state-digest")]
                    let player_seed = match op.get("player_seed") {
                        None => None,
                        Some(v) => Some(
                            v.as_i64()
                                .ok_or("sync_randoms: `player_seed` must be an integer")?,
                        ),
                    };
                    sunrise_level::random_source::set_thread_uniquifier(uniquifier)?;
                    self.harness_owner(|g| {
                        #[cfg(feature = "state-digest")]
                        if player_seed.is_some() && g.common.player.is_none() {
                            return Err("sync_randoms: player_seed requested with no player".into());
                        }
                        g.server.next_entity = u32::try_from(entity_id)?;
                        sunrise_core::random::RandomSource::set_seed(
                            &mut g.world.random,
                            level_seed,
                        );
                        #[cfg(feature = "state-digest")]
                        if let Some(rv) = rand_value {
                            g.common.block_ticks.random_tick_value = rv;
                        }
                        #[cfg(feature = "state-digest")]
                        if let Some(ps) = player_seed
                            && let Some(player) = g.common.player.as_mut()
                        {
                            sunrise_core::random::RandomSource::set_seed(&mut player.random, ps);
                        }
                        Ok(())
                    })?;
                    #[cfg(feature = "state-digest")]
                    if let Some(writer) = transcript.as_mut() {
                        writer.record_point(self, script_line, false)?;
                    }
                }
                "break" => {
                    let pos = std::array::from_fn(|i| op["pos"][i].as_i64().unwrap_or(0) as i32);
                    self.harness_owner(|g| g.break_block(pos))?;
                }
                "portal" => self.harness_portal()?,
                "destroy_progress" => {
                    let pos = std::array::from_fn(|i| op["pos"][i].as_i64().unwrap_or(0) as i32);
                    let bits = self.harness_owner(|g| {
                        if let Some(player) = g.player.as_mut() {
                            player.ground.on_ground = true;
                        }
                        Ok(g.destroy_progress(pos).to_bits())
                    })?;
                    let record = json!({
                        "cmd": "#destroy_progress",
                        "messages": [],
                        "results": [[true, bits]],
                    });
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                "falling" => {
                    // Physical falling blocks are not command-selector targets
                    // yet. Inspect the actual level rather than that unrelated gap.
                    let dimension = op["dimension"].as_str().unwrap_or("minecraft:overworld");
                    let block = op["block"].as_str().unwrap_or("minecraft:sand");
                    let no_gravity = op["no_gravity"].as_bool().unwrap_or(false);
                    let back = self.common.dim;
                    self.enter_level(super::Dim::from_id(dimension))?;
                    let facts = self.common.res.facts();
                    let matches = |f: &super::FallingBlock| {
                        &*facts.get(f.state).name == block && f.no_gravity == no_gravity
                    };
                    let count = self
                        .common
                        .entities
                        .falling
                        .iter()
                        .filter(|f| matches(f))
                        .count();
                    if op["discard"].as_bool() == Some(true) {
                        self.common.entities.falling.retain(|f| !matches(f));
                    }
                    self.enter_level(back)?;
                    let record = json!({
                        "cmd": format!("#falling {dimension} {block} {no_gravity}"),
                        "messages": [],
                        "results": [[true, count]],
                    });
                    out.push_str(&record.to_string());
                    out.push('\n');
                }
                other => return Err(format!("command harness: unknown op {other}").into()),
            }
        }
        #[cfg(feature = "state-digest")]
        if let Some(mut writer) = transcript {
            writer.complete()?;
        }
        std::fs::write(output, out)?;
        Ok(())
    }
}

use sunrise_gameplay_common::game::GameGameExt1 as _;

use sunrise_gameplay_common::game::commands_common::CommandsCommonGameExt2 as _;

use sunrise_gameplay_common::game::held_items::HeldItemsGameExt1 as _;

/// ASCII byte pairs; odd length, non-ASCII or a non-hex pair is an error, never a panic.
fn packet_payload(hex: &str) -> Result<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return Err("packet_inject: odd payload_hex".into());
    }
    let mut payload = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        if !pair.iter().all(u8::is_ascii_hexdigit) {
            return Err("packet_inject: bad payload_hex".into());
        }
        let pair = std::str::from_utf8(pair).map_err(|_| "packet_inject: bad payload_hex")?;
        payload.push(u8::from_str_radix(pair, 16).map_err(|_| "packet_inject: bad payload_hex")?);
    }
    Ok(payload)
}

/// The play clientbound name a sent body starts with (`VarInt` id, then the payload).
fn packet_name(body: &[u8]) -> String {
    let mut reader = sunrise_protocol::buf::Reader::new(body);
    match reader.varint() {
        Ok(id) => sunrise_protocol::ids::play::clientbound::NAMES
            .get(usize::try_from(id).unwrap_or(usize::MAX))
            .map_or_else(|| format!("unknown {id}"), |name| (*name).to_owned()),
        Err(error) => format!("malformed: {error}"),
    }
}

/// Replace the nth VarInt in a payload, keeping the bytes around it.
fn packet_replace_varint(payload: &mut Vec<u8>, nth: usize, value: i32) -> Result<()> {
    let mut offset = 0;
    for index in 0..=nth {
        let start = offset;
        let mut shift = 0;
        loop {
            let byte = *payload
                .get(offset)
                .ok_or("packet_inject: payload has no varint to replace")?;
            offset += 1;
            shift += 7;
            if byte & 0x80 == 0 {
                break;
            }
            if shift > 28 {
                return Err("packet_inject: malformed varint".into());
            }
        }
        if index == nth {
            let mut w = sunrise_core::vanilla_bytes::Writer::new();
            w.varint(value);
            payload.splice(start..offset, w.data);
            return Ok(());
        }
    }
    Err("packet_inject: payload has no varint to replace".into())
}
