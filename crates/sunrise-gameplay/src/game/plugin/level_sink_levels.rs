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
use sunrise_plugin_sdk::level::{LevelContext, dispatch_level_event};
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
    let mut level = SinkLevelContext { read, world };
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
    use sunrise_world::level::LevelAccess as _;

    #[test]
    fn game_level_offers_itself_as_the_level_read() {
        crate::game::native_entity_refs::tests::with_game(|game| {
            game.with_level_access(false, |_, level, _| {
                assert!(level.level_read().is_some());
            });
        });
    }
}
