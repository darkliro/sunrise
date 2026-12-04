use super::chat_common::OVERWORLD_CLOCK;
use sunrise_gameplay::world_clock::WorldClock;
use sunrise_gameplay_common::game::clocks::HubClockSnapshot;

impl crate::game::ServerGame<'_> {
    /// Advance every world clock (`ServerClockManager.tick`) when `advance_time` allows it.
    pub fn advance_clock(&mut self) {
        if !self
            .common
            .ui
            .rules
            .bool_at(sunrise_game_data::gamerules::vanilla::ADVANCE_TIME)
        {
            // The rule may have just been turned off: tell the guests the clock stopped.
            self.sync_hub_clocks();
            return;
        }
        let mut names: Vec<String> = self.common.ui.command_clocks.keys().cloned().collect();
        let active = self.common.active_clock().to_owned();
        // ServerClockManager.init holds every `minecraft:world_clock` entry, including mod clocks.
        for name in [
            OVERWORLD_CLOCK.to_owned(),
            "minecraft:the_end".to_owned(),
            active,
        ]
        .into_iter()
        .chain(self.common.ui.registries.clocks.iter().cloned())
        .chain(mod_api::__private::world_clock_declarations())
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        for name in names {
            let state = self.common.command_clock_state(&name);
            if state.paused {
                continue;
            }
            state.partial += state.rate;
            let whole = state.partial.floor();
            state.partial -= whole;
            let total = self.common.command_clock_time(&name) + whole as i64;
            self.common.set_command_clock_time(&name, total);
        }
        self.sync_hub_clocks();
    }
    /// The LAN hub's time packets, read from the clocks without touching the hub.
    pub(in crate::game::server_side) fn hub_clock_snapshot(&self) -> HubClockSnapshot {
        let active = self.common.active_clock().to_owned();
        let advancing = self
            .common
            .ui
            .rules
            .bool_at(sunrise_game_data::gamerules::vanilla::ADVANCE_TIME);
        let guest_rate = |state: &WorldClock| {
            if advancing && !state.paused {
                state.rate
            } else {
                0.0
            }
        };
        let mut names: Vec<String> = vec![
            OVERWORLD_CLOCK.to_owned(),
            "minecraft:the_end".to_owned(),
            active.clone(),
        ];
        names.extend(self.common.ui.registries.clocks.iter().cloned());
        names.extend(mod_api::__private::world_clock_declarations());
        names.extend(self.common.ui.command_clocks.keys().cloned());
        names.sort();
        names.dedup();
        let clocks = names
            .into_iter()
            .map(|name| {
                let state = self.common.command_clock_state_read(&name);
                (
                    name.clone(),
                    self.common.command_clock_time(&name),
                    state.partial,
                    guest_rate(&state),
                )
            })
            .collect();
        let active_state = self.common.command_clock_state_read(&active);
        let overworld = self.common.command_clock_time(OVERWORLD_CLOCK);
        let overworld_partial = self.common.ui.clock.partial;
        let (overworld_day, level_clock) = if active == OVERWORLD_CLOCK {
            (None, None)
        } else {
            (
                Some(overworld),
                Some((active, active_state.partial, guest_rate(&active_state))),
            )
        };
        HubClockSnapshot {
            clocks,
            overworld_day,
            overworld_partial,
            level_clock,
        }
    }
    /// One clock's authoritative wire state (`ServerClockInstance.packNetworkState`).
    fn clock_record(&self, clock: &str) -> (i64, f32, f32) {
        let advancing = self
            .common
            .ui
            .rules
            .bool_at(sunrise_game_data::gamerules::vanilla::ADVANCE_TIME);
        let state = self.common.command_clock_state_read(clock);
        let rate = if advancing && !state.paused {
            state.rate
        } else {
            0.0
        };
        (self.common.command_clock_time(clock), state.partial, rate)
    }
    /// `ServerClockManager.modifyClock`: the accepted mutation boundary, recorded and sent at once.
    pub(in crate::game) fn publish_clock(&mut self, clock: &str) {
        if self.server.lan.is_none() {
            return;
        }
        let (total, partial, rate) = self.clock_record(clock);
        let game_time = self.common.world.game_time;
        let Some(host) = self.server.lan.as_mut() else {
            return;
        };
        host.hub.set_clock_state(clock, total, partial, rate);
        host.hub.broadcast_clock(clock, game_time);
    }
    /// `ServerClockInstance.packNetworkState`: overworld clock rate sent to clients.
    pub(in crate::game) fn network_clock_rate(&self) -> f32 {
        if self
            .common
            .ui
            .rules
            .bool_at(sunrise_game_data::gamerules::vanilla::ADVANCE_TIME)
            && !self.common.ui.clock.paused
        {
            self.common.ui.clock.rate
        } else {
            0.0
        }
    }
}

use sunrise_gameplay_common::game::clocks::ClocksGameExt1 as _;
