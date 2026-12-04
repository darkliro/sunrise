//! `render-clocks`: the clocks a frozen scene's frame is drawn with, reported and snapped to the level's own time.
//!
//! A snap is a capture fixture, refused outside `SUNRISE_STILL`'s loaded local world frozen in play, and it puts back what it replaced when the capture ends (screenshot, sequence, unfreeze, step, disconnect, level change).
//!
//! It pins the frame clock (`visual_ticks`, textures, HUD, glint, pack clocks, `visual_millis`), the animation phase, the weather lerp and the fog; it does not rewind `world.game_time`, so a vanilla shader's `GameTime` and cloud drift keep following game time. A snap is a frame fixture, not a whole-scene time stop.
use serde_json::{Value, json};
use sunrise_client::fog::FogState;
use sunrise_client::particles::LiveParticles;
use sunrise_client::toasts::NowPlayingToast;
use sunrise_game_data::Result;
use sunrise_gameplay_common::game::weather::WeatherGameExt as _;
use sunrise_sim::clock::AnimationState;

use super::toast_manager::ToastSnapshot;
use crate::game::client_side::pickups::PickupSnapshot;

/// What `render-clocks snap` replaced: put back by `restore_render_clock_snap`.
pub(in crate::game) struct RenderClockSnap {
    frame_clock_pin: Option<u64>,
    texture_ticks: u64,
    animation: AnimationState,
    rain_level: (f32, f32),
    thunder_level: (f32, f32),
    fog: FogState,
    now_playing: Option<NowPlayingToast>,
    /// A music toast posted during the capture, newer than `now_playing`.
    late_now_playing: Option<NowPlayingToast>,
    toasts: ToastSnapshot,
    particles: LiveParticles,
    pickups: PickupSnapshot,
    mod_clear_particles: bool,
}

impl crate::game::ClientGame<'_> {
    /// `render-clocks [snap]`: what the next frame's clocks read, and with `snap` the same values pinned to the level's time.
    pub(in crate::game) fn render_clocks_command(
        &mut self,
        words: &[&str],
    ) -> Result<Option<Value>> {
        match words.get(1).copied() {
            None => Ok(Some(self.render_clocks_report())),
            Some("snap") => {
                if let Some(why) = self.snap_refusal() {
                    return Err(why.into());
                }
                self.snap_render_clocks();
                Ok(Some(self.render_clocks_report()))
            }
            Some(other) => Err(format!("render-clocks takes snap or nothing, not {other}").into()),
        }
    }

    /// Why a snap can't run now: a still-capture fixture, not a release-client control.
    fn snap_refusal(&self) -> Option<&'static str> {
        if !self.common.clock.still() {
            Some("render-clocks snap needs SUNRISE_STILL=1")
        } else if !self.common.clock.frozen()
            || self.common.clock.stepping()
            || self.common.clock.sprinting()
        {
            Some("render-clocks snap needs the world frozen (/tick freeze), not stepping")
        } else if self.client.integrated.is_none() {
            Some("render-clocks snap needs a local world, not a server's")
        } else if self.client.title.0.is_some()
            || self.common.player.is_none()
            || self.common.world.chunks.is_empty()
            || self
                .client
                .remote
                .as_ref()
                .is_none_or(|r| r.level_load.is_active())
        {
            Some("render-clocks snap needs a loaded world in play")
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

    /// Snap every clock a frozen scene's frame reads to the level's own time (`/time set`).
    fn snap_render_clocks(&mut self) {
        // The frame's clock: textures, the HUD, the glint and the packs read `visual_ticks`.
        let day_time = self.common.world.day_time.max(0) as u64;
        let (rain_level, thunder_level) = (
            self.common.world.weather.rain_level,
            self.common.world.weather.thunder_level,
        );
        // The transient state the frame must not draw is kept, not dropped, for the restore.
        let particles = self.client.particles.0.take_live();
        let pickups = self.client.pickups.0.take_live();
        let mod_clear_particles = self.client.mod_clear_particles.replace(false);
        let toasts = self.client.toast_manager.take();
        let now_playing = self.client.now_playing.take();
        // The first snap saves what to restore; a later one keeps that save and absorbs what appeared since.
        if let Some(snap) = &mut self.client.render_clock_snap {
            snap.particles.absorb(particles);
            snap.pickups.absorb(pickups);
            snap.mod_clear_particles |= mod_clear_particles;
            snap.toasts.absorb(toasts);
            if now_playing.is_some() {
                snap.late_now_playing = now_playing;
            }
        } else {
            self.client.render_clock_snap = Some(RenderClockSnap {
                frame_clock_pin: self.client.frame_clock_pin,
                texture_ticks: self.client.texture_ticks,
                animation: self.common.clock.animation_state(),
                rain_level,
                thunder_level,
                fog: self.client.fog.clone(),
                now_playing,
                late_now_playing: None,
                toasts,
                particles,
                pickups,
                mod_clear_particles,
            });
        }
        self.client.frame_clock_pin = Some(day_time);
        self.client.texture_ticks = 0;
        // The fraction between ticks starts at zero, without a prior phase.
        self.common.clock.update_animation_phase(0);
        self.common.clock.reset_animation_phase();
        // The weather lerp: the last scene's level is not a target.
        let weather = &mut self.common.world.weather;
        weather.rain_level = (weather.rain_level.1, weather.rain_level.1);
        weather.thunder_level = (weather.thunder_level.1, weather.thunder_level.1);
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

    /// Put back what the last snap replaced, so no frame stays pinned outside the capture.
    pub(in crate::game) fn restore_render_clock_snap(&mut self) {
        let Some(snap) = self.client.render_clock_snap.take() else {
            return;
        };
        self.client.frame_clock_pin = snap.frame_clock_pin;
        self.client.texture_ticks = snap.texture_ticks;
        self.common.clock.restore_animation_state(snap.animation);
        let weather = &mut self.common.world.weather;
        weather.rain_level = snap.rain_level;
        weather.thunder_level = snap.thunder_level;
        self.client.fog = snap.fog;
        self.client.now_playing = snap.late_now_playing.or(snap.now_playing);
        self.client.toast_manager.restore(snap.toasts);
        self.client.particles.0.restore_live(snap.particles);
        self.client.pickups.0.restore_live(snap.pickups);
        let clear = self.client.mod_clear_particles.get() | snap.mod_clear_particles;
        self.client.mod_clear_particles.set(clear);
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

    /// A still capture over a loaded local world frozen in play, the only state a snap runs in.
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

    /// A release client (and a multiplayer one) is refused, and nothing is pinned.
    #[test]
    #[ignore = "daily"]
    fn a_snap_is_refused_outside_a_still_capture() {
        with_snap_game(|game| {
            let refusal = game
                .render_clocks_command(&["render-clocks", "snap"])
                .unwrap_err();
            assert_eq!(
                refusal.to_string(),
                "render-clocks snap needs SUNRISE_STILL=1"
            );
            assert_eq!(game.client.frame_clock_pin, None);
            assert!(game.client.render_clock_snap.is_none());
        });
        with_snap_game(|game| {
            // A server's client under `SUNRISE_STILL` and frozen: still no local world to pin.
            game.common.clock = FixedStep::still_for_tests();
            game.client.screen = Screen::Playing;
            game.common.player = Some(PlayerMotion::new(game.motion, Vec3::ZERO));
            game.common
                .world
                .chunks
                .insert((0, 0), Arc::new(Chunk::empty(0, 0)));
            let refusal = game
                .render_clocks_command(&["render-clocks", "snap"])
                .unwrap_err();
            assert_eq!(
                refusal.to_string(),
                "render-clocks snap needs a local world, not a server's"
            );
            assert_eq!(game.client.frame_clock_pin, None);
        });
    }

    /// A snap pins the frame's tick to the level's time, resets a prior phase, and reports what it cleared.
    #[test]
    #[ignore = "daily"]
    fn a_snap_pins_the_frame_clock_to_the_levels_day_time() {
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
            game.client.toast_manager.drawn.push([1.0; 4]);
            let reply = game
                .render_clocks_command(&["render-clocks", "snap"])
                .expect("render-clocks snap")
                .expect("a reply");
            assert_eq!(reply["day_time"], 18_000);
            assert_eq!(reply["frame_ticks"], 18_000);
            assert_eq!(reply["frame_ticks_pinned"], 18_000);
            assert_eq!(reply["texture_ticks"], 0);
            assert_eq!(reply["block_light_flicker"], 0.0);
            assert_eq!(game.visual_ticks(), 18_000);
            assert_eq!(game.common.clock.animation_phase(), 0.0);
            assert!(game.client.toast_manager.drawn.is_empty());
        });
    }

    /// A HUD screen over the world is still a loaded world, as the still harness snaps under it.
    #[test]
    #[ignore = "daily"]
    fn a_snap_runs_with_a_hud_screen_open() {
        with_snap_game(|game| {
            capture_ready(game);
            game.client.screen = Screen::Inventory;
            game.common.world.day_time = 6_000;
            game.render_clocks_command(&["render-clocks", "snap"])
                .expect("render-clocks snap under a screen");
            assert_eq!(game.client.frame_clock_pin, Some(6_000));
        });
    }

    /// A second snap (under a screen) keeps the first snapshot and keeps what appeared since for the restore.
    #[test]
    #[ignore = "daily"]
    fn a_second_snap_keeps_the_first_snapshot() {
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
            game.client.toast_manager.drawn.push([1.0; 4]);
            game.render_clocks_command(&["render-clocks", "snap"])
                .expect("first snap");
            // The screen opened since the first snap posts its own toast.
            game.client.toast_manager.drawn.push([2.0; 4]);
            game.common.world.day_time = 18_000;
            game.client.texture_ticks = 0;
            game.render_clocks_command(&["render-clocks", "snap"])
                .expect("second snap");
            assert_eq!(game.client.frame_clock_pin, Some(18_000));
            assert!(game.client.toast_manager.drawn.is_empty());

            game.handle_packet(C::TickingState(TickingState {
                rate: 20.0,
                frozen: false,
            }))
            .unwrap();
            assert_eq!(game.client.frame_clock_pin, None);
            assert_eq!(game.client.texture_ticks, 44);
            assert_eq!(game.common.clock.animation_phase(), phase);
            assert_eq!(game.client.fog.block_light_flicker, 0.4);
            assert_eq!(game.client.toast_manager.drawn, [[1.0; 4], [2.0; 4]]);
        });
    }

    /// The pin and every replaced field come back when the still capture ends, here by unfreezing.
    #[test]
    #[ignore = "daily"]
    fn leaving_the_capture_restores_what_the_snap_changed() {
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
            game.common.world.weather.rain_level = (0.2, 1.0);
            game.common.world.weather.thunder_level = (0.1, 0.5);
            game.client.toast_manager.drawn.push([1.0; 4]);
            game.render_clocks_command(&["render-clocks", "snap"])
                .expect("render-clocks snap");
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
            assert_eq!(game.common.world.weather.rain_level, (0.2, 1.0));
            assert_eq!(game.common.world.weather.thunder_level, (0.1, 0.5));
            assert_eq!(game.client.toast_manager.drawn, [[1.0; 4]]);
        });
    }

    /// A disconnect ends a snap too: a release client never keeps a pinned frame.
    #[test]
    #[ignore = "daily"]
    fn a_disconnect_restores_the_snap() {
        with_snap_game(|game| {
            capture_ready(game);
            game.common.world.day_time = 18_000;
            game.render_clocks_command(&["render-clocks", "snap"])
                .expect("render-clocks snap");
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

    /// The effects a snap takes out come back at its end, and a song that started meanwhile stays.
    #[test]
    #[ignore = "daily"]
    fn a_capture_returns_the_effects_it_hid() {
        with_snap_game(|game| {
            capture_ready(game);
            game.client.toast_manager.drawn.push([1.0; 4]);
            let mut before = sunrise_client::toasts::NowPlayingToast::default();
            before.title = sunrise_game_data::text::Text::literal("before");
            game.client.now_playing = Some(before);
            game.client.mod_clear_particles.set(true);
            game.render_clocks_command(&["render-clocks", "snap"])
                .expect("render-clocks snap");
            assert!(game.client.toast_manager.drawn.is_empty());
            assert!(game.client.now_playing.is_none());
            assert!(!game.client.mod_clear_particles.get());

            // A song and a toast posted while the capture runs are kept, not overwritten.
            let mut during = sunrise_client::toasts::NowPlayingToast::default();
            during.title = sunrise_game_data::text::Text::literal("during");
            game.client.now_playing = Some(during);
            game.client.toast_manager.drawn.push([2.0; 4]);
            game.render_clocks_command(&["render-clocks", "snap"])
                .expect("second snap");
            game.end_screenshot_sequence(Err("cancelled".into()));

            assert_eq!(game.client.toast_manager.drawn, [[1.0; 4], [2.0; 4]]);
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

    /// A finished sequence or screenshot ends the capture, even while the world stays frozen.
    #[test]
    #[ignore = "daily"]
    fn a_completed_capture_ends_the_pin() {
        with_snap_game(|game| {
            capture_ready(game);
            game.common.world.day_time = 6_000;
            game.render_clocks_command(&["render-clocks", "snap"])
                .expect("render-clocks snap");
            assert_eq!(game.client.frame_clock_pin, Some(6_000));
            game.end_screenshot_sequence(Ok(serde_json::json!({"ok": true})));
            assert_eq!(game.client.frame_clock_pin, None);
            assert!(game.client.render_clock_snap.is_none());
        });
    }
}
