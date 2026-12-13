use super::GameLevel;
use sunrise_core::position::BlockPos;
use sunrise_world::level::LevelAccess;
use sunrise_world::level::sink::{BorderRead, GameRuleRead, LevelRead, WeatherRead};

impl LevelRead for GameLevel<'_> {
    fn world_id(&self) -> &str {
        self.dimension.key().id()
    }

    fn block_name(&self, pos: BlockPos) -> Option<&str> {
        if !self.world.loaded(pos.x, pos.z) {
            return None;
        }
        Some(&self.facts.get(self.block_state(pos)).name)
    }

    fn block_name_of(&self, state: sunrise_world::registry::BlockStateId) -> Option<&str> {
        Some(&self.facts.get(state).name)
    }

    fn is_chunk_loaded(&self, pos: BlockPos) -> bool {
        self.world.loaded(pos.x, pos.z)
    }

    fn highest_block_y(&self, x: i32, z: i32) -> i32 {
        self.world.world_surface(x, z, |s| self.facts.is_air(s))
    }

    fn time(&self) -> i64 {
        self.world.day_time
    }

    fn full_time(&self) -> i64 {
        self.world.game_time
    }

    fn weather(&self) -> WeatherRead {
        let weather = &self.world.weather;
        WeatherRead {
            raining: weather.raining,
            thundering: weather.thundering,
            clear_ticks: weather.clear_time,
            rain_ticks: weather.rain_time,
            thunder_ticks: weather.thunder_time,
        }
    }

    fn difficulty(&self) -> i32 {
        self.difficulty
    }

    fn game_rule(&self, rule: &str) -> Option<GameRuleRead> {
        let rules = self.rules;
        Some(match rule {
            "water_source_conversion" => GameRuleRead::Bool(rules.water_source_conversion),
            "lava_source_conversion" => GameRuleRead::Bool(rules.lava_source_conversion),
            "random_tick_speed" => GameRuleRead::Int(rules.random_tick_speed),
            "block_drops" => GameRuleRead::Bool(rules.block_drops),
            "mob_griefing" => GameRuleRead::Bool(rules.mob_griefing),
            "max_snow_accumulation_height" => GameRuleRead::Int(rules.max_snow_accumulation_height),
            "spawn_mobs" => GameRuleRead::Bool(rules.spawn_mobs),
            "spawn_monsters" => GameRuleRead::Bool(rules.spawn_monsters),
            "fire_spread_radius_around_player" => {
                GameRuleRead::Int(rules.fire_spread_radius_around_player)
            }
            "spread_vines" => GameRuleRead::Bool(rules.spread_vines),
            _ => return None,
        })
    }

    fn world_border(&self) -> Option<BorderRead> {
        Some(BorderRead {
            center: self.border.center(),
            size: self.border.size(),
        })
    }

    fn biome(&self, pos: BlockPos) -> Option<&str> {
        self.biome_name(pos)
    }
}
