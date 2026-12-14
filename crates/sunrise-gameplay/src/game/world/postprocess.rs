//! LevelChunk.postProcessGeneration: positions that worldgen marked for
//! postprocessing (aquifer fluids next to open air, features' shape-dependent
//! blocks) are updated once the chunk is live, which starts cave waterfalls
//! and lava falls, raises bubble columns over magma and soul sand and fixes
//! block shapes against their neighbours.
use crate::game::ServerGame;
use crate::game::plugin_level_sink_levels::observe_level_event;
use std::sync::Arc;
use sunrise_core::position::{BlockPos, ChunkPos};
use sunrise_game_data::Result;
use sunrise_gameplay_common::game::GameGameExt1 as _;
use sunrise_items::blocks::Fluid;
use sunrise_plugin_sdk::events::world::ChunkPopulateEvent;
use sunrise_plugin_sdk::spatial::ChunkPos as SdkChunkPos;

/// Block.UPDATE_INVISIBLE | UPDATE_KNOWN_SHAPE | UPDATE_SKIP_BLOCK_ENTITY_SIDEEFFECTS.
const POSTPROCESS_FLAGS: i32 = 276;

impl ServerGame<'_> {
    pub(in crate::game::server_side) fn postprocess_chunks(&mut self) -> Result<()> {
        let ready: Vec<(i32, i32)> = self
            .common
            .world
            .chunks
            .iter()
            .filter(|(_, c)| c.lit && !c.postprocess.is_empty())
            .map(|(k, _)| *k)
            .filter(|&(x, z)| {
                (-1..=1).all(|dz| {
                    (-1..=1).all(|dx| self.common.world.chunks.contains_key(&(x + dx, z + dz)))
                })
            })
            .collect();
        if ready.is_empty() {
            return Ok(());
        }
        // The ticks the marks schedule go to the chunks' containers, which a
        // chunk that arrived since the last tick doesn't have yet
        // (`LevelChunk.registerTickContainerInLevel` comes before
        // `postProcessGeneration`).
        self.sync_tick_chunks();
        // One bus handle for the pass: the level is entered below, where `self` cannot be
        // borrowed again.
        let sink = self
            .plugin_level_sink
            .as_ref()
            .map(|sink| (sink.bus.clone(), sink.world.clone()));
        for key in ready {
            let Some(chunk) = self.common.world.chunks.get_mut(&key) else {
                continue;
            };
            let marks = std::mem::take(&mut Arc::make_mut(chunk).postprocess);
            // Generation marks are spent here, so a chunk is ready once: the insert
            // reports the first postprocess and later marks stay quiet.
            let populate = self.populated_chunks.insert(ChunkPos::new(key.0, key.1));
            self.with_level(|b, level, ticks| {
                for [x, y, z] in marks {
                    let pos = BlockPos::new(x, y, z);
                    let state = level.world.block(x, y, z);
                    let facts = level.facts.get(state);
                    let (fluid, liquid_block) = (
                        facts.fluid != Fluid::None,
                        matches!(&*facts.name, "minecraft:water" | "minecraft:lava"),
                    );
                    if fluid {
                        b.scheduled_fluid_tick(level, ticks, pos);
                    }
                    if liquid_block {
                        // LiquidBlock.tick: bubble columns over soul sand and magma.
                        b.scheduled_block_tick(level, ticks, pos);
                    } else {
                        let updated = b.update_from_neighbour_shapes(level, ticks, pos, state);
                        if updated != state {
                            b.set_block(level, ticks, pos, updated, POSTPROCESS_FLAGS);
                        }
                    }
                }
                if populate && let Some((bus, world)) = &sink {
                    observe_level_event(bus, world, level, || {
                        ChunkPopulateEvent::new(world.clone(), SdkChunkPos::new(key.0, key.1))
                    });
                }
            });
        }
        self.server_process_level_events()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use sunrise_plugin_sdk::event::EventPriority;
    use sunrise_plugin_sdk::manager::{Plugin, PluginContext};
    use sunrise_plugin_sdk::plugin::PluginMeta;
    use sunrise_plugin_sdk::prelude::SdkResult;

    use crate::game::native_guest_turn_tests::with_resident_guests;

    struct PopulateRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(String, i32, i32)>>>,
    }

    impl Plugin for PopulateRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe_level::<ChunkPopulateEvent>(EventPriority::Normal, move |event, _| {
                seen.lock()
                    .unwrap()
                    .push((event.world.to_string(), event.chunk.x, event.chunk.z));
            });
            Ok(())
        }
    }

    fn mark_postprocess(game: &mut ServerGame<'_>, x: i32, z: i32) {
        let chunk = game
            .common
            .world
            .chunks
            .get_mut(&(x, z))
            .expect("a loaded chunk");
        Arc::make_mut(chunk).postprocess.push([3, 64, 5]);
    }

    /// A chunk's first postprocess generation is announced once, even when later marks
    /// arrive; a chunk that never holds a mark is never announced.
    #[test]
    fn chunk_populate_fires_once_on_first_postprocess() {
        with_resident_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(PopulateRecorder {
                    meta: PluginMeta::new("chunk-populate-recorder", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(4, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            for _ in 0..3 {
                mark_postprocess(game, 0, 0);
                game.tick_world(true).unwrap();
            }
            assert!(game.populated_chunks.contains(&ChunkPos::new(0, 0)));
            let seen = seen.lock().unwrap().clone();
            assert_eq!(
                seen,
                vec![("minecraft:overworld".to_owned(), 0, 0)],
                "one event for the chunk's first postprocess, none for its later marks"
            );
        });
    }
}
