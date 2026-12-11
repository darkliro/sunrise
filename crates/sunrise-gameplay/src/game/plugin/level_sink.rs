use std::panic::{AssertUnwindSafe, catch_unwind};

use sunrise_core::geometry::Direction;
use sunrise_core::position::BlockPos;
use sunrise_plugin_sdk::block_data::BlockFace;
use sunrise_plugin_sdk::environment::{Difficulty, GameRuleValue, WeatherState, WorldBorder};
use sunrise_plugin_sdk::event::EventBus;
use sunrise_plugin_sdk::events::block::BlockPistonExtendEvent;
use sunrise_plugin_sdk::identity::WorldId;
use sunrise_plugin_sdk::item::MaterialId;
use sunrise_plugin_sdk::level::{LevelContext, dispatch_level_event};
use sunrise_plugin_sdk::spatial::BlockPos as SdkBlockPos;
use sunrise_plugin_sdk::world::BlockState;
use sunrise_world::level::sink::{GameRuleRead, LevelRead, LevelSink, PistonMove, WeatherRead};

/// The plugin side of the level sink: holds one shared bus handle and builds SDK events.
pub struct PluginLevelSink {
    bus: EventBus,
    world: WorldId,
}

impl PluginLevelSink {
    pub fn new(bus: EventBus, world: WorldId) -> Self {
        Self { bus, world }
    }
}

impl LevelSink for PluginLevelSink {
    fn piston_move(&self, piston: &PistonMove<'_>) -> bool {
        // Retraction is not part of this slice; only the extend event exists.
        if !piston.extending {
            return true;
        }
        if self
            .bus
            .listener_count_level_for::<BlockPistonExtendEvent>()
            == 0
        {
            return true;
        }
        let mut event = BlockPistonExtendEvent {
            pos: sdk_pos(piston.piston),
            world: self.world.clone(),
            direction: block_face(piston.direction),
            blocks: piston.push.iter().copied().map(sdk_pos).collect(),
            is_sticky: piston.sticky,
            cancelled: false,
        };
        let mut level = SinkLevelContext {
            read: piston.read,
            world: &self.world,
        };
        let dispatched = catch_unwind(AssertUnwindSafe(|| {
            dispatch_level_event(&self.bus, &mut level, &mut event)
        }));
        // Fail open: a panicking or over-budget listener never blocks the world.
        match dispatched {
            Ok(Ok(())) => !event.cancelled,
            _ => true,
        }
    }
}

struct SinkLevelContext<'a> {
    read: &'a dyn LevelRead,
    world: &'a WorldId,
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
