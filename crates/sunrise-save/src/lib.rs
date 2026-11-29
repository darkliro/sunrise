//! The `level.dat` codec: what Sunrise and the vanilla game both read from a
//! world's directory. `sunrise-sim` keeps the rest of the `save` module (regions,
//! columns, entities, player data) and re-exports this through `save`, so
//! callers keep their paths.
pub mod level_dat;

pub use level_dat::*;
