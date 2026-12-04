//! `render-clocks`: the clocks a frozen scene's frame is drawn with, and the capture's still-frame pin, put back when the capture ends.
use serde_json::{Value, json};
use sunrise_client::fog::FogState;
use sunrise_game_data::Result;
use sunrise_gameplay_common::game::weather::WeatherGameExt as _;
use sunrise_sim::clock::AnimationState;

/// What a capture's still-frame pin replaced: put back by `restore_render_clock_snap`.
pub(in crate::game) struct RenderClockSnap {
    frame_clock_pin: Option<u64>,
    texture_ticks: u64,
    animation: AnimationState,
    fog: FogState,
}

impl crate::game::ClientGame<'_> {
    /// `render-clocks`: what the next frame's clocks read; `snap` belongs to a capture, not a bare command.
    pub(in crate::game) fn render_clocks_command(
        &mut self,
        words: &[&str],
    ) -> Result<Option<Value>> {
        match words.get(1).copied() {
            None => Ok(Some(self.render_clocks_report())),
            Some("snap") => Err(
                "render-clocks snap is part of a capture: use screenshot or screenshot-sequence"
                    .into(),
            ),
            Some(other) => Err(format!("render-clocks takes nothing, not {other}").into()),
        }
    }

    /// Why a still capture can't pin now: it is a fixture, not a release-client control.
    fn snap_refusal(&self) -> Option<&'static str> {
        if !self.common.clock.still() {
            Some("a still capture needs SUNRISE_STILL=1")
        } else if !self.common.clock.frozen()
            || self.common.clock.stepping()
            || self.common.clock.sprinting()
        {
            Some("a still capture needs the world frozen (/tick freeze), not stepping")
        } else if self.client.integrated.is_none() {
            Some("a still capture needs a local world, not a server's")
        } else if self.client.title.0.is_some()
            || self.common.player.is_none()
            || self.common.world.chunks.is_empty()
            || self
                .client
                .remote
                .as_ref()
                .is_some_and(|r| r.level_load.is_active())
        {
            Some("a still capture needs a loaded world in play")
        } else {
            None
        }
    }

    /// The frame clocks as they stand: the level's times, the frame's tick, the weather lerp, the flicker and the synchronized clocks.
    fn render_clocks_report(&self) -> Value {
        let world = &self.common.world;
        let (rain, thunder) = self.weather_levels(1.0);
        let remote_clocks: Vec<Value> =
            self.client.remote.as_ref().map_or_else(Vec::new, |remote| {
                remote
                    .registries
                    .registries
                    .get("minecraft:world_clock")
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .map(|(clock, _)| json!({ "clock": clock, "time": remote.named_clock_time(clock) }))
                    .collect()
            });
        json!({
            "ok": true,
            "day_time": world.day_time,
            "game_time": world.game_time,
            "end_clock": world.end_clock,
            "frame_ticks": self.visual_ticks(),
            "frame_ticks_pinned": self.client.frame_clock_pin,
            "texture_ticks": self.client.texture_ticks,
            "sky_darken": self.sky_darken(),
            "rain": rain,
            "thunder": thunder,
            "rain_level": [world.weather.rain_level.0, world.weather.rain_level.1],
            "thunder_level": [world.weather.thunder_level.0, world.weather.thunder_level.1],
            "particles": self.client.particles.0.len(),
            "toasts": self.client.toast_manager.queued.len() + self.client.toast_manager.visible.len(),
            "block_light_flicker": self.client.fog.block_light_flicker,
            "water_vision_time": self.client.fog.water_vision_time,
            "remote_clocks": remote_clocks,
        })
    }

    /// The frame's rain and thunder: a capture draws their current targets, not a fade's two halves.
    pub(in crate::game) fn frame_weather(&self, partial: f32) -> (f32, f32) {
        if self.client.render_clock_snap.is_some() {
            self.weather_levels(1.0)
        } else {
            self.weather_levels(partial)
        }
    }

    /// A capture starts: pin the frame's clocks only where the still fixture applies.
    pub(in crate::game) fn begin_still_capture(&mut self) -> bool {
        if self.snap_refusal().is_some() {
            return false;
        }
        self.snap_render_clocks();
        true
    }

    /// Snap every clock a frozen scene's frame reads to the level's own time (`/time set`).
    fn snap_render_clocks(&mut self) {
        // The frame's clock: textures, the HUD, the glint and the packs read `visual_ticks`.
        let day_time = self.common.world.day_time.max(0) as u64;
        // A later capture keeps the values the first one replaced.
        if self.client.render_clock_snap.is_none() {
            self.client.render_clock_snap = Some(RenderClockSnap {
                frame_clock_pin: self.client.frame_clock_pin,
                texture_ticks: self.client.texture_ticks,
                animation: self.common.clock.animation_state(),
                fog: self.client.fog.clone(),
            });
        }
        self.client.frame_clock_pin = Some(day_time);
        self.client.texture_ticks = 0;
        // The fraction between ticks starts at zero, without a prior phase.
        self.common.clock.update_animation_phase(0);
        self.common.clock.reset_animation_phase();
        // Torch flicker and water vision, then the rain fog at the snapped weather's level.
        self.client.fog.reset_flicker();
        let in_water = self
            .common
            .player
            .as_ref()
            .is_some_and(|player| player.is_eye_in_fluid(sunrise_sim::motion::WATER));
        self.client.fog.water_vision_time = if in_water { 600 } else { 0 };
        self.settle_rain_fog();
    }

    /// Put back what the capture's pin replaced, so no frame stays pinned outside the capture.
    pub(in crate::game) fn restore_render_clock_snap(&mut self) {
        let Some(snap) = self.client.render_clock_snap.take() else {
            return;
        };
        self.client.frame_clock_pin = snap.frame_clock_pin;
        self.client.texture_ticks = snap.texture_ticks;
        self.common.clock.restore_animation_state(snap.animation);
        self.client.fog = snap.fog;
    }
}

#[cfg(test)]
mod tests {
    use super::super::Screen;
    use crate::game::client_side::integrated_client::Integrated;
    use std::sync::Arc;
    use std::time::Duration;
    use sunrise_core::geometry::Vec3;
    use sunrise_level::chunk::Chunk;
    use sunrise_protocol::packets::play::Clientbound as C;
    use sunrise_protocol::packets::play::TickingState;
    use sunrise_sim::clock::FixedStep;
    use sunrise_sim::motion::PlayerMotion;

    /// A client game booted from the exact prepared inputs a still capture reads.
    fn with_snap_game(test: impl FnOnce(&mut crate::game::ClientGame<'_>)) {
        let root = crate::prepared_test_root::prepared_root(&[
            sunrise_core::prepared_test_support::STREAMING_INPUTS,
            sunrise_core::prepared_test_support::SERVER_INPUTS,
            &["entity-models.json", "gameplay-facts.json"],
        ]);
        crate::game::native_entity_refs::tests::with_game_role_client(
            root,
            sunrise_gameplay_common::game::execution_role::ExecutionRole::Client,
            test,
        );
    }

    /// A still capture over a loaded local world frozen in play, the only state a pin runs in.
    fn capture_ready(game: &mut crate::game::ClientGame<'_>) {
        let (client, _server) = sunrise_protocol::connection::Pipe::pair();
        game.connect_local(client, "RenderClockSnap").unwrap();
        game.common.clock = FixedStep::still_for_tests();
        game.client.integrated = Some(Integrated::stopped_for_test());
        game.client.screen = Screen::Playing;
        game.common.player = Some(PlayerMotion::new(game.motion, Vec3::ZERO));
        game.common
            .world
            .chunks
            .insert((0, 0), Arc::new(Chunk::empty(0, 0)));
        game.client.remote.as_mut().unwrap().logged_in = true;
    }

    /// A bare `render-clocks snap` never arms: the capture commands own the pin.
    #[test]
    #[ignore = "daily"]
    fn a_bare_snap_arms_nothing() {
        with_snap_game(|game| {
            capture_ready(game);
            let error = game
                .render_clocks_command(&["render-clocks", "snap"])
                .unwrap_err();
            assert!(error.to_string().contains("part of a capture"));
            assert_eq!(game.client.frame_clock_pin, None);
            assert!(game.client.render_clock_snap.is_none());
        });
    }

    /// A capture the fixture refuses, or one that fails to parse, never arms the pin.
    #[test]
    #[ignore = "daily"]
    fn a_refused_or_unparseable_capture_arms_nothing() {
        with_snap_game(|game| {
            capture_ready(game);
            let (reply, _result) = std::sync::mpsc::channel();
            assert!(
                game.screenshot_sequence_command("screenshot-sequence nope", &reply)
                    .is_err()
            );
            // Valid arguments, but no renderer here: still refused before any pin.
            assert!(
                game.screenshot_sequence_command("screenshot-sequence 1 16 /tmp/x", &reply)
                    .is_err()
            );
            assert_eq!(game.client.frame_clock_pin, None);
            assert!(game.client.render_clock_snap.is_none());
        });
    }

    /// A pin pins the frame's tick to the level's time, resets a prior phase, and reports what it cleared.
    #[test]
    #[ignore = "daily"]
    fn a_pin_sets_the_frame_clock_to_the_levels_day_time() {
        with_snap_game(|game| {
            capture_ready(game);
            // A phase the previous scene left, before the world froze.
            game.common.clock.set_frozen(false);
            game.common.clock.advance(Duration::from_millis(37), 50.0);
            game.common.clock.update_animation_phase(1_234);
            game.common.clock.set_frozen(true);
            assert!(game.common.clock.animation_phase() > 0.0);
            game.common.world.day_time = 18_000;
            game.common.world.game_time = 61_237;
            game.client.texture_ticks = 44;
            game.client.fog.block_light_flicker = 0.4;
            assert!(game.begin_still_capture());
            let reply = game
                .render_clocks_command(&["render-clocks"])
                .expect("render-clocks")
                .expect("a reply");
            assert_eq!(reply["day_time"], 18_000);
            assert_eq!(reply["frame_ticks"], 18_000);
            assert_eq!(reply["frame_ticks_pinned"], 18_000);
            assert_eq!(reply["texture_ticks"], 0);
            assert_eq!(reply["block_light_flicker"], 0.0);
            assert_eq!(game.visual_ticks(), 18_000);
            assert_eq!(game.common.clock.animation_phase(), 0.0);
        });
    }

    /// A second pin keeps the first snapshot and every field comes back when the capture ends.
    #[test]
    #[ignore = "daily"]
    fn a_second_pin_keeps_the_first_snapshot() {
        with_snap_game(|game| {
            capture_ready(game);
            game.common.clock.set_frozen(false);
            game.common.clock.advance(Duration::from_millis(37), 50.0);
            game.common.clock.update_animation_phase(1_234);
            game.common.clock.set_frozen(true);
            let phase = game.common.clock.animation_phase();
            game.common.world.day_time = 18_000;
            game.client.texture_ticks = 44;
            game.client.fog.block_light_flicker = 0.4;
            game.client.fog.water_vision_time = 120;
            assert!(game.begin_still_capture());
            assert_eq!(game.client.frame_clock_pin, Some(18_000));
            game.common.world.day_time = 18_000;
            game.client.texture_ticks = 0;
            assert!(game.begin_still_capture());
            assert_eq!(game.client.frame_clock_pin, Some(18_000));

            game.handle_packet(C::TickingState(TickingState {
                rate: 20.0,
                frozen: false,
            }))
            .unwrap();
            assert_eq!(game.client.frame_clock_pin, None);
            assert_eq!(game.client.texture_ticks, 44);
            assert_eq!(game.common.clock.animation_phase(), phase);
            assert_eq!(game.client.fog.block_light_flicker, 0.4);
            assert_eq!(game.client.fog.water_vision_time, 120);
        });
    }

    /// A disconnect ends a pin too: a release client never keeps a pinned frame.
    #[test]
    #[ignore = "daily"]
    fn a_disconnect_restores_the_pin() {
        with_snap_game(|game| {
            capture_ready(game);
            game.common.world.day_time = 18_000;
            assert!(game.begin_still_capture());
            assert_eq!(game.client.frame_clock_pin, Some(18_000));
            game.client_logging_out();
            assert_eq!(game.client.frame_clock_pin, None);
            assert!(game.client.render_clock_snap.is_none());
        });
    }

    /// The report alone changes nothing, and refuses nothing.
    #[test]
    #[ignore = "daily"]
    fn the_report_alone_leaves_the_clock_alone() {
        with_snap_game(|game| {
            game.common.world.day_time = 6_000;
            game.client.frame_clock_pin = None;
            let reply = game
                .render_clocks_command(&["render-clocks"])
                .expect("render-clocks")
                .expect("a reply");
            assert_eq!(reply["day_time"], 6_000);
            assert_eq!(reply["frame_ticks_pinned"], serde_json::Value::Null);
            assert!(
                game.render_clocks_command(&["render-clocks", "jump"])
                    .is_err()
            );
        });
    }

    /// The live scene's particles and music keep running during the capture: the frame just omits them.
    #[test]
    #[ignore = "daily"]
    fn a_capture_leaves_live_particles_and_music_alone() {
        with_snap_game(|game| {
            capture_ready(game);
            let mut before = sunrise_client::toasts::NowPlayingToast::default();
            before.title = sunrise_game_data::text::Text::literal("before");
            game.client.now_playing = Some(before);
            game.client.mod_clear_particles.set(true);
            assert!(game.begin_still_capture());
            assert!(game.client.now_playing.is_some());
            assert!(game.client.mod_clear_particles.get());

            let mut during = sunrise_client::toasts::NowPlayingToast::default();
            during.title = sunrise_game_data::text::Text::literal("during");
            game.client.now_playing = Some(during);
            game.restore_render_clock_snap();
            assert_eq!(
                game.client
                    .now_playing
                    .as_ref()
                    .map(|toast| toast.title.clone()),
                Some(sunrise_game_data::text::Text::literal("during"))
            );
            assert!(game.client.mod_clear_particles.get());
        });
    }
}
