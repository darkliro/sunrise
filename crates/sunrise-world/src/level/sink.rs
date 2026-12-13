//! Level-scoped read seam for host plugins: the game calls a host sink at each block event.
use crate::fluid::FluidKind;
use crate::registry::BlockStateId;
use sunrise_core::{geometry::Direction, position::BlockPos};

/// Weather as a level read sees it: the flags plus each state's remaining ticks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WeatherRead {
    pub raining: bool,
    pub thundering: bool,
    pub clear_ticks: i32,
    pub rain_ticks: i32,
    pub thunder_ticks: i32,
}

/// One game rule value, narrowed to the types a level read can report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GameRuleRead {
    Bool(bool),
    Int(i32),
}

/// The world border's centre and side length; damage and warning settings are host policy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorderRead {
    pub center: [f64; 2],
    pub size: f64,
}

/// Read-only level view handed to a [`LevelSink`]; implemented by the game's level adapter.
pub trait LevelRead {
    fn world_id(&self) -> &str;
    fn block_name(&self, pos: BlockPos) -> Option<&str>;
    /// The name of the block state `state`, whether or not a chunk at a position holds it.
    fn block_name_of(&self, state: BlockStateId) -> Option<&str>;
    fn is_chunk_loaded(&self, pos: BlockPos) -> bool;
    fn highest_block_y(&self, x: i32, z: i32) -> i32;
    fn time(&self) -> i64;
    fn full_time(&self) -> i64;
    fn weather(&self) -> WeatherRead;
    fn difficulty(&self) -> i32;
    fn game_rule(&self, rule: &str) -> Option<GameRuleRead>;
    fn world_border(&self) -> Option<BorderRead>;
    fn biome(&self, pos: BlockPos) -> Option<&str>;
}

/// One resolved piston move: the level reading it, the piston, and the blocks it resolved.
pub struct PistonMove<'a> {
    pub read: &'a dyn LevelRead,
    pub piston: BlockPos,
    pub direction: Direction,
    pub extending: bool,
    pub sticky: bool,
    pub push: &'a [BlockPos],
    pub destroy: &'a [BlockPos],
}

/// What lit a block, as a host plugin logs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgniteCause {
    Lava,
    FlintAndSteel,
    Spread,
    Lightning,
    Fireball,
    Explosion,
    Unknown,
}

/// A block caught fire; `igniting` is the block that lit it, when there is one.
pub struct Burn<'a> {
    pub read: &'a dyn LevelRead,
    pub pos: BlockPos,
    pub igniting: Option<BlockPos>,
}

/// Fire appeared at `pos`: `cause` says what lit it and `source` where that was.
pub struct Ignite<'a> {
    pub read: &'a dyn LevelRead,
    pub pos: BlockPos,
    pub cause: IgniteCause,
    pub source: Option<BlockPos>,
}

/// A block spread from `from` into `to`, which becomes `to_state` (sculk, vines).
pub struct Spread<'a> {
    pub read: &'a dyn LevelRead,
    pub from: BlockPos,
    pub to: BlockPos,
    pub to_state: BlockStateId,
}

/// A fluid at `from` flows into `to`, which becomes `to_state`.
pub struct Flow<'a> {
    pub read: &'a dyn LevelRead,
    pub from: BlockPos,
    pub to: BlockPos,
    pub to_state: BlockStateId,
    pub fluid: FluidKind,
}

/// The block at `pos` fades from `from` to `to` (ice and snow melting).
pub struct Fade<'a> {
    pub read: &'a dyn LevelRead,
    pub pos: BlockPos,
    pub from: BlockStateId,
    pub to: BlockStateId,
}

/// The block at `pos` forms into `to` without a player (ice, snow, a fluid placing a block).
pub struct Form<'a> {
    pub read: &'a dyn LevelRead,
    pub pos: BlockPos,
    pub from: BlockStateId,
    pub to: BlockStateId,
}

/// The block at `pos` grows from `from` to `to`; `feature` names what grew it.
pub struct Grow<'a> {
    pub read: &'a dyn LevelRead,
    pub pos: BlockPos,
    pub from: BlockStateId,
    pub to: BlockStateId,
    pub feature: &'a str,
}

/// The leaves at `pos` decay.
pub struct Decay<'a> {
    pub read: &'a dyn LevelRead,
    pub pos: BlockPos,
}

/// Host-defined sink for level events; the game calls it before and after a piston moves.
pub trait LevelSink {
    /// Whether the move may happen; false leaves the piston retracted.
    fn piston_move(&self, _piston: &PistonMove<'_>) -> bool {
        true
    }

    /// Observes a move that already happened.
    fn piston_moved(&self, _piston: &PistonMove<'_>) {}

    /// Whether the block at `pos` may burn. The default allows.
    fn burn(&self, _burn: &Burn<'_>) -> bool {
        true
    }

    /// Whether fire may ignite at `pos`. The default allows.
    fn ignite(&self, _ignite: &Ignite<'_>) -> bool {
        true
    }

    /// Whether the block may spread into `to`. The default allows.
    fn spread(&self, _spread: &Spread<'_>) -> bool {
        true
    }

    /// Whether the fluid may flow into `to`. The default allows.
    fn flow(&self, _flow: &Flow<'_>) -> bool {
        true
    }

    /// Whether the block may fade to `to`. The default allows.
    fn fade(&self, _fade: &Fade<'_>) -> bool {
        true
    }

    /// Whether the block may form into `to`. The default allows.
    fn form(&self, _form: &Form<'_>) -> bool {
        true
    }

    /// Whether the block may grow to `to`. The default allows.
    fn grow(&self, _grow: &Grow<'_>) -> bool {
        true
    }

    /// Whether the leaves at `pos` may decay. The default allows.
    fn decay(&self, _decay: &Decay<'_>) -> bool {
        true
    }
}

/// The sink's cause for the engine's `block_ignite` string.
pub fn ignite_cause(cause: &str) -> IgniteCause {
    match cause {
        "lava" => IgniteCause::Lava,
        "flint_and_steel" => IgniteCause::FlintAndSteel,
        "spread" => IgniteCause::Spread,
        "lightning" => IgniteCause::Lightning,
        "fireball" | "fire_charge" => IgniteCause::Fireball,
        "explosion" => IgniteCause::Explosion,
        _ => IgniteCause::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Reads;

    impl LevelRead for Reads {
        fn world_id(&self) -> &str {
            "minecraft:overworld"
        }
        fn block_name(&self, _pos: BlockPos) -> Option<&str> {
            None
        }
        fn block_name_of(&self, _state: BlockStateId) -> Option<&str> {
            None
        }
        fn is_chunk_loaded(&self, _pos: BlockPos) -> bool {
            true
        }
        fn highest_block_y(&self, _x: i32, _z: i32) -> i32 {
            0
        }
        fn time(&self) -> i64 {
            0
        }
        fn full_time(&self) -> i64 {
            0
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

    struct Defaults;

    impl LevelSink for Defaults {}

    #[test]
    fn default_hooks_allow_every_level_event() {
        let read = Reads;
        let sink = Defaults;
        let pos = BlockPos::new(1, 2, 3);
        let to = BlockPos::new(2, 2, 3);
        let state = BlockStateId(0);
        let moved = PistonMove {
            read: &read,
            piston: pos,
            direction: Direction::Up,
            extending: true,
            sticky: false,
            push: &[],
            destroy: &[],
        };
        assert!(sink.piston_move(&moved));
        sink.piston_moved(&moved);
        assert!(sink.burn(&Burn {
            read: &read,
            pos,
            igniting: Some(to),
        }));
        assert!(sink.ignite(&Ignite {
            read: &read,
            pos,
            cause: IgniteCause::Lava,
            source: Some(to),
        }));
        assert!(sink.spread(&Spread {
            read: &read,
            from: pos,
            to,
            to_state: state,
        }));
        assert!(sink.flow(&Flow {
            read: &read,
            from: pos,
            to,
            to_state: state,
            fluid: FluidKind::Water,
        }));
        assert!(sink.fade(&Fade {
            read: &read,
            pos,
            from: state,
            to: state,
        }));
        assert!(sink.form(&Form {
            read: &read,
            pos,
            from: state,
            to: state,
        }));
        assert!(sink.grow(&Grow {
            read: &read,
            pos,
            from: state,
            to: state,
            feature: "minecraft:oak",
        }));
        assert!(sink.decay(&Decay { read: &read, pos }));
    }

    struct Bare {
        random: sunrise_core::random::LegacyRandom,
    }

    impl crate::level::BlockEntityNeighbors for Bare {}

    impl crate::level::LevelAccess for Bare {
        fn block_state(&self, _pos: BlockPos) -> BlockStateId {
            BlockStateId(0)
        }
        fn set_raw(&mut self, _pos: BlockPos, _state: BlockStateId) -> Option<BlockStateId> {
            None
        }
        fn is_loaded(&self, _pos: BlockPos) -> bool {
            false
        }
        fn random(&mut self) -> &mut sunrise_core::random::LegacyRandom {
            &mut self.random
        }
        fn game_time(&self) -> i64 {
            0
        }
    }

    #[test]
    fn a_level_without_a_read_returns_none() {
        let level = Bare {
            random: sunrise_core::random::LegacyRandom::new(0),
        };
        assert!(crate::level::LevelAccess::level_read(&level).is_none());
    }
}
