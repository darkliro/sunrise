//! Level-scoped read seam for host plugins: a piston move is the first event that uses it.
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

/// Host-defined sink for level events; the game calls it before and after a piston moves.
pub trait LevelSink {
    /// Whether the move may happen; false leaves the piston retracted.
    fn piston_move(&self, _piston: &PistonMove<'_>) -> bool {
        true
    }

    /// Observes a move that already happened.
    fn piston_moved(&self, _piston: &PistonMove<'_>) {}
}
