//! Level sink hooks that turn an engine payload into one SDK event for the level's listeners.
use std::panic::{AssertUnwindSafe, catch_unwind};

use sunrise_core::geometry::Direction;
use sunrise_core::position::BlockPos;
use sunrise_plugin_sdk::block_data::BlockFace;
use sunrise_plugin_sdk::environment::{Difficulty, GameRuleValue, WeatherState, WorldBorder};
use sunrise_plugin_sdk::event::{Cancellable, EventBus};
use sunrise_plugin_sdk::events::block::{
    BlockBurnEvent, BlockFadeEvent, BlockFormEvent, BlockFromToEvent, BlockGrowEvent,
    BlockIgniteEvent, BlockPistonExtendEvent, BlockPistonRetractEvent, BlockSpreadEvent,
    LeavesDecayEvent,
};
use sunrise_plugin_sdk::identity::WorldId;
use sunrise_plugin_sdk::item::MaterialId;
use sunrise_plugin_sdk::level::{
    LevelContext, LevelServerContext, TestLevelServer, dispatch_level_event,
};
use sunrise_plugin_sdk::spatial::BlockPos as SdkBlockPos;
use sunrise_plugin_sdk::world::BlockState;
use sunrise_world::level::sink::{
    Burn, Decay, Fade, Flow, Form, GameRuleRead, Grow, Ignite, LevelRead, LevelSink, PistonMove,
    Spread, WeatherRead,
};
use sunrise_world::registry::BlockStateId;

use super::plugin_level_sink::PluginLevelSink;

impl PluginLevelSink {
    /// The one listener short-circuit: `None` means this level has no listener for `E`, so the
    /// caller answers with its default and no payload is built or allocated.
    fn level_event<E: Cancellable + 'static>(
        &self,
        read: &dyn LevelRead,
        event: impl FnOnce() -> E,
    ) -> Option<bool> {
        if self.bus.listener_count_level_for::<E>() == 0 {
            return None;
        }
        let mut event = event();
        let mut level = SinkLevelContext {
            read,
            world: &self.world,
            server: Some(&self.server),
        };
        let dispatched = catch_unwind(AssertUnwindSafe(|| {
            dispatch_level_event(&self.bus, &mut level, &mut event)
        }));
        // Fail open: a panicking or over-budget listener never blocks the world.
        Some(match dispatched {
            Ok(Ok(())) => !event.is_cancelled(),
            _ => true,
        })
    }
}

/// Dispatches a level event no handler can cancel; the payload is built only when one listens.
pub(in crate::game) fn observe_level_event<E: 'static>(
    bus: &EventBus,
    world: &WorldId,
    read: &dyn LevelRead,
    event: impl FnOnce() -> E,
) -> bool {
    if bus.listener_count_level_for::<E>() == 0 {
        return false;
    }
    let mut event = event();
    // This free function has no sink handle, so it cannot lend the world's server state.
    let mut level = SinkLevelContext {
        read,
        world,
        server: None,
    };
    // Fail open: a panicking or over-budget listener never blocks the world.
    catch_unwind(AssertUnwindSafe(|| {
        let _ = dispatch_level_event(bus, &mut level, &mut event);
    }))
    .is_ok()
}

impl LevelSink for PluginLevelSink {
    fn piston_move(&self, piston: &PistonMove<'_>) -> bool {
        // The SDK event reports the piston's facing, which a retract reverses from the step.
        let face = block_face(if piston.extending {
            piston.direction
        } else {
            piston.direction.opposite()
        });
        let blocks = || piston.push.iter().copied().map(sdk_pos).collect();
        if piston.extending {
            return self
                .level_event::<BlockPistonExtendEvent>(piston.read, || BlockPistonExtendEvent {
                    pos: sdk_pos(piston.piston),
                    world: self.world.clone(),
                    direction: face,
                    blocks: blocks(),
                    is_sticky: piston.sticky,
                    cancelled: false,
                })
                .unwrap_or(true);
        }
        self.level_event::<BlockPistonRetractEvent>(piston.read, || BlockPistonRetractEvent {
            pos: sdk_pos(piston.piston),
            world: self.world.clone(),
            direction: face,
            blocks: blocks(),
            is_sticky: piston.sticky,
            cancelled: false,
        })
        .unwrap_or(true)
    }

    fn burn(&self, burn: &Burn<'_>) -> bool {
        self.level_event::<BlockBurnEvent>(burn.read, || BlockBurnEvent {
            pos: sdk_pos(burn.pos),
            world: self.world.clone(),
            block: block_at(burn.read, burn.pos),
            igniting_block: burn.igniting.map(sdk_pos),
            cancelled: false,
        })
        .unwrap_or(true)
    }

    fn ignite(&self, ignite: &Ignite<'_>) -> bool {
        // Fire spread reports here, never as a BlockSpreadEvent.
        self.level_event::<BlockIgniteEvent>(ignite.read, || BlockIgniteEvent {
            pos: sdk_pos(ignite.pos),
            world: self.world.clone(),
            block: block_at(ignite.read, ignite.pos),
            igniting_block: ignite.source.map(sdk_pos),
            igniting_entity: None,
            cancelled: false,
        })
        .unwrap_or(true)
    }

    fn spread(&self, spread: &Spread<'_>) -> bool {
        self.level_event::<BlockSpreadEvent>(spread.read, || BlockSpreadEvent {
            source: sdk_pos(spread.from),
            pos: sdk_pos(spread.to),
            world: self.world.clone(),
            new_state: block_state(spread.read, spread.to_state),
            cancelled: false,
        })
        .unwrap_or(true)
    }

    fn flow(&self, flow: &Flow<'_>) -> bool {
        self.level_event::<BlockFromToEvent>(flow.read, || BlockFromToEvent {
            from: sdk_pos(flow.from),
            to: sdk_pos(flow.to),
            world: self.world.clone(),
            block: block_at(flow.read, flow.from),
            face: block_face_between(flow.from, flow.to),
            cancelled: false,
        })
        .unwrap_or(true)
    }

    fn fade(&self, fade: &Fade<'_>) -> bool {
        self.level_event::<BlockFadeEvent>(fade.read, || BlockFadeEvent {
            pos: sdk_pos(fade.pos),
            world: self.world.clone(),
            old_state: block_state(fade.read, fade.from),
            new_state: block_state(fade.read, fade.to),
            cancelled: false,
        })
        .unwrap_or(true)
    }

    fn form(&self, form: &Form<'_>) -> bool {
        self.level_event::<BlockFormEvent>(form.read, || BlockFormEvent {
            pos: sdk_pos(form.pos),
            world: self.world.clone(),
            old_state: block_state(form.read, form.from),
            new_state: block_state(form.read, form.to),
            cancelled: false,
        })
        .unwrap_or(true)
    }

    fn grow(&self, grow: &Grow<'_>) -> bool {
        self.level_event::<BlockGrowEvent>(grow.read, || BlockGrowEvent {
            pos: sdk_pos(grow.pos),
            world: self.world.clone(),
            old_state: block_state(grow.read, grow.from),
            new_state: block_state(grow.read, grow.to),
            cancelled: false,
        })
        .unwrap_or(true)
    }

    fn decay(&self, decay: &Decay<'_>) -> bool {
        self.level_event::<LeavesDecayEvent>(decay.read, || LeavesDecayEvent {
            pos: sdk_pos(decay.pos),
            world: self.world.clone(),
            block: block_at(decay.read, decay.pos),
            cancelled: false,
        })
        .unwrap_or(true)
    }
}

struct SinkLevelContext<'a> {
    read: &'a dyn LevelRead,
    world: &'a WorldId,
    /// The sink's world-scoped server state; `None` for the free observation path.
    server: Option<&'a TestLevelServer>,
}

impl LevelContext for SinkLevelContext<'_> {
    fn world_id(&self) -> &WorldId {
        self.world
    }

    fn block(&self, pos: SdkBlockPos) -> Option<BlockState> {
        self.read
            .block_name(engine_pos(pos))
            .map(|name| BlockState::new(MaterialId::parse(name).unwrap_or(MaterialId::STONE)))
    }

    fn is_chunk_loaded(&self, pos: SdkBlockPos) -> bool {
        self.read.is_chunk_loaded(engine_pos(pos))
    }

    fn highest_block_y(&self, x: i32, z: i32) -> i32 {
        self.read.highest_block_y(x, z)
    }

    fn time(&self) -> i64 {
        self.read.time()
    }

    fn full_time(&self) -> i64 {
        self.read.full_time()
    }

    fn weather(&self) -> WeatherState {
        let weather = self.read.weather();
        weather_state(weather)
    }

    fn difficulty(&self) -> Difficulty {
        match self.read.difficulty() {
            0 => Difficulty::Peaceful,
            1 => Difficulty::Easy,
            2 => Difficulty::Normal,
            _ => Difficulty::Hard,
        }
    }

    fn game_rule(&self, rule: &str) -> Option<GameRuleValue> {
        self.read.game_rule(rule).map(|value| match value {
            GameRuleRead::Bool(value) => GameRuleValue::Bool(value),
            GameRuleRead::Int(value) => GameRuleValue::Int(value),
        })
    }

    fn world_border(&self) -> Option<WorldBorder> {
        let border = self.read.world_border()?;
        WorldBorder::new(
            border.center[0],
            border.center[1],
            border.size,
            0.0,
            0.0,
            5,
            300,
        )
        .ok()
    }

    fn biome(&self, pos: SdkBlockPos) -> Option<&str> {
        self.read.biome(engine_pos(pos))
    }

    fn with_server(&mut self, f: &mut dyn FnMut(&mut dyn LevelServerContext)) -> bool {
        let Some(server) = self.server else {
            return false;
        };
        // One lock for this call only: `f` runs inside the guard and the guard drops on return,
        // so no later dispatch (or scheduled task) can meet a state lock this one left held.
        server.with_capability(f);
        true
    }
}

fn weather_state(weather: WeatherRead) -> WeatherState {
    if weather.thundering {
        WeatherState::Thunder {
            duration_ticks: weather.thunder_ticks.max(0) as u32,
        }
    } else if weather.raining {
        WeatherState::Rain {
            duration_ticks: weather.rain_ticks.max(0) as u32,
        }
    } else {
        WeatherState::Clear {
            duration_ticks: weather.clear_ticks.max(0) as u32,
        }
    }
}

fn block_at(read: &dyn LevelRead, pos: BlockPos) -> BlockState {
    read.block_name(pos)
        .map(|name| BlockState::new(MaterialId::parse(name).unwrap_or(MaterialId::STONE)))
        .unwrap_or_else(|| BlockState::new(MaterialId::STONE))
}

fn block_state(read: &dyn LevelRead, state: BlockStateId) -> BlockState {
    read.block_name_of(state)
        .map(|name| BlockState::new(MaterialId::parse(name).unwrap_or(MaterialId::STONE)))
        .unwrap_or_else(|| BlockState::new(MaterialId::STONE))
}

fn sdk_pos(pos: BlockPos) -> SdkBlockPos {
    SdkBlockPos::new(pos.x, pos.y, pos.z)
}

fn engine_pos(pos: SdkBlockPos) -> BlockPos {
    BlockPos::new(pos.x, pos.y, pos.z)
}

fn block_face(direction: Direction) -> BlockFace {
    match direction.normal() {
        [0, -1, 0] => BlockFace::Down,
        [0, 1, 0] => BlockFace::Up,
        [0, 0, -1] => BlockFace::North,
        [0, 0, 1] => BlockFace::South,
        [-1, 0, 0] => BlockFace::West,
        _ => BlockFace::East,
    }
}

fn block_face_between(from: BlockPos, to: BlockPos) -> BlockFace {
    use std::cmp::Ordering::{Equal, Greater, Less};
    match (to.x.cmp(&from.x), to.y.cmp(&from.y), to.z.cmp(&from.z)) {
        (Equal, Equal, Equal) => BlockFace::Self_,
        (Greater, Equal, Equal) => BlockFace::East,
        (Less, Equal, Equal) => BlockFace::West,
        (Equal, Equal, Greater) => BlockFace::South,
        (Equal, Equal, Less) => BlockFace::North,
        (Equal, Greater, Equal) => BlockFace::Up,
        (Equal, Less, Equal) => BlockFace::Down,
        (Greater, Equal, Less) => BlockFace::NorthEast,
        (Less, Equal, Less) => BlockFace::NorthWest,
        (Greater, Equal, Greater) => BlockFace::SouthEast,
        (Less, Equal, Greater) => BlockFace::SouthWest,
        _ => BlockFace::Self_,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use sunrise_core::position::BlockPos;
    use sunrise_plugin_sdk::component::Component;
    use sunrise_plugin_sdk::event::EventPriority;
    use sunrise_plugin_sdk::events::block::LeavesDecayEvent;
    use sunrise_plugin_sdk::identity::{PlayerId, PlayerRef, WorldId};
    use sunrise_plugin_sdk::level::LevelServerContext;
    use sunrise_world::level::LevelAccess as _;
    use sunrise_world::level::sink::{
        BorderRead, Decay, GameRuleRead, LevelRead, LevelSink, WeatherRead,
    };
    use sunrise_world::registry::BlockStateId;

    use super::PluginLevelSink;

    use crate::game::plugin_host::SunrisePluginHost;

    struct FakeRead;

    impl LevelRead for FakeRead {
        fn world_id(&self) -> &str {
            "overworld"
        }
        fn block_name(&self, _pos: BlockPos) -> Option<&str> {
            None
        }
        fn block_name_of(&self, _state: BlockStateId) -> Option<&str> {
            None
        }
        fn is_chunk_loaded(&self, _pos: BlockPos) -> bool {
            false
        }
        fn highest_block_y(&self, _x: i32, _z: i32) -> i32 {
            64
        }
        fn time(&self) -> i64 {
            6_000
        }
        fn full_time(&self) -> i64 {
            12_000
        }
        fn weather(&self) -> WeatherRead {
            WeatherRead {
                raining: false,
                thundering: false,
                clear_ticks: 0,
                rain_ticks: 0,
                thunder_ticks: 0,
            }
        }
        fn difficulty(&self) -> i32 {
            2
        }
        fn game_rule(&self, _rule: &str) -> Option<GameRuleRead> {
            None
        }
        fn world_border(&self) -> Option<BorderRead> {
            None
        }
        fn biome(&self, _pos: BlockPos) -> Option<&str> {
            None
        }
    }

    fn decay(sink: &PluginLevelSink) {
        let read = FakeRead;
        assert!(sink.decay(&Decay {
            read: &read,
            pos: BlockPos::new(1, 64, 1),
        }));
    }

    fn subscribe_level(
        host: &mut SunrisePluginHost,
        handler: impl Fn(&mut LeavesDecayEvent, &mut dyn sunrise_plugin_sdk::level::LevelContext)
        + Send
        + Sync
        + 'static,
    ) {
        let mut ctx = host.plugin_context("l5-level-server");
        ctx.subscribe_level::<LeavesDecayEvent>(EventPriority::Normal, handler);
    }

    #[test]
    fn level_handler_broadcasts_sends_and_schedules_through_with_server() {
        let world = WorldId::new("overworld").unwrap();
        let alice = PlayerId::new(7);
        let mut host = SunrisePluginHost::new_empty();
        let reached = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&reached);
        let handler_world = world.clone();
        subscribe_level(&mut host, move |_event, level| {
            let hit = level.with_server(&mut |server| {
                assert_eq!(server.world_id(), &handler_world);
                assert_eq!(
                    server.players_in_world(),
                    vec![PlayerRef::new(alice, "Alice")]
                );
                server.broadcast(&Component::text("hello"));
                assert!(
                    server
                        .send_component(alice, &Component::text("direct"))
                        .is_ok()
                );
                assert!(
                    server
                        .send_plugin_message(alice, "sunrise:test", b"payload")
                        .is_ok()
                );
                assert!(
                    server
                        .schedule(
                            "l5-level-server",
                            2,
                            Box::new(|server: &mut dyn LevelServerContext| {
                                server.broadcast(&Component::text("later"));
                            }),
                        )
                        .is_ok()
                );
            });
            seen.lock().unwrap().push(hit);
        });
        let sink = PluginLevelSink::new(host.runtime().event_bus().clone(), world);
        sink.server
            .with_state(|state| state.add_player(alice, "Alice"));

        decay(&sink);

        assert_eq!(*reached.lock().unwrap(), vec![true]);
        assert_eq!(sink.server.with_state(|state| state.broadcasts().len()), 1);
        assert_eq!(
            sink.server
                .with_state(|state| state.sent_components(alice).map(|sent| sent.len())),
            Some(2)
        );
        assert_eq!(
            sink.server
                .with_state(|state| state.plugin_messages().len()),
            1
        );
        assert_eq!(
            sink.server.with_state(|state| state.pending_tasks().len()),
            1
        );
        assert_eq!(sink.server.with_state(|state| state.advance_ticks(2)), 1);
        assert_eq!(sink.server.with_state(|state| state.broadcasts().len()), 2);
        assert_eq!(sink.bus.dispatch_depth(), 0);
    }

    #[test]
    fn with_server_cannot_reach_a_player_in_another_world() {
        let overworld = WorldId::new("overworld").unwrap();
        let nether = WorldId::new("the_nether").unwrap();
        let alice = PlayerId::new(1);
        let bob = PlayerId::new(2);
        let mut host = SunrisePluginHost::new_empty();
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&outcomes);
        subscribe_level(&mut host, move |_event, level| {
            level.with_server(&mut |server| {
                let record = |value| seen.lock().unwrap().push(value);
                record(server.players_in_world() == vec![PlayerRef::new(alice, "Alice")]);
                record(
                    server
                        .send_component(bob, &Component::text("cross"))
                        .is_err(),
                );
                record(
                    server
                        .send_plugin_message(bob, "sunrise:test", b"x")
                        .is_err(),
                );
                server.broadcast(&Component::text("local"));
            });
        });
        let sink = PluginLevelSink::new(host.runtime().event_bus().clone(), overworld);
        let other = PluginLevelSink::new(sunrise_plugin_sdk::event::EventBus::new(), nether);
        sink.server
            .with_state(|state| state.add_player(alice, "Alice"));
        other
            .server
            .with_state(|state| state.add_player(bob, "Bob"));

        decay(&sink);

        assert_eq!(*outcomes.lock().unwrap(), vec![true, true, true]);
        assert_eq!(sink.server.with_state(|state| state.broadcasts().len()), 1);
        assert_eq!(
            sink.server
                .with_state(|state| state.sent_components(alice).map(|sent| sent.len())),
            Some(1)
        );
        assert_eq!(other.server.with_state(|state| state.broadcasts().len()), 0);
        assert_eq!(
            other
                .server
                .with_state(|state| state.sent_components(bob).map(|sent| sent.len())),
            Some(0)
        );
        assert!(
            other
                .server
                .with_state(|state| state.plugin_messages().is_empty())
        );
    }

    #[test]
    fn repeated_dispatch_does_not_leave_the_state_lock_held() {
        let world = WorldId::new("overworld").unwrap();
        let alice = PlayerId::new(3);
        let mut host = SunrisePluginHost::new_empty();
        let dispatches = Arc::new(Mutex::new(0usize));
        let count = Arc::clone(&dispatches);
        subscribe_level(&mut host, move |_event, level| {
            assert!(level.with_server(&mut |server| {
                server.broadcast(&Component::text("each"));
                assert!(
                    server
                        .schedule(
                            "l5-level-server",
                            1,
                            Box::new(|server: &mut dyn LevelServerContext| {
                                server.broadcast(&Component::text("tick"));
                            }),
                        )
                        .is_ok()
                );
            }));
            *count.lock().unwrap() += 1;
        });
        let sink = PluginLevelSink::new(host.runtime().event_bus().clone(), world);
        sink.server
            .with_state(|state| state.add_player(alice, "Alice"));

        for _ in 0..8 {
            decay(&sink);
        }

        assert_eq!(*dispatches.lock().unwrap(), 8);
        assert_eq!(sink.bus.dispatch_depth(), 0);
        assert_eq!(sink.server.with_state(|state| state.advance_ticks(1)), 8);
        assert_eq!(sink.server.with_state(|state| state.broadcasts().len()), 16);
    }

    #[test]
    fn game_level_offers_itself_as_the_level_read() {
        crate::game::native_entity_refs::tests::with_game(|game| {
            game.with_level_access(false, |_, level, _| {
                assert!(level.level_read().is_some());
            });
        });
    }
}
