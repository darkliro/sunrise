//! A live container as plugins see it: the engine slots are materialized into an SDK
//! [`Inventory`], the plugin edits that snapshot, and only the slots that changed are written
//! back.
//!
//! The bridge is a diff, not a copy. An untouched stack keeps its engine damage and
//! components byte for byte; a same-material amount change writes only the count; and a stack
//! the plugin creates carries material and count only because components are not exposed to
//! plugins yet. `ItemStack { amount: 0 }` clears the engine slot instead of storing a zero
//! stack.
//!
//! Intended panic behavior: a handler that panics unwinds out of [`with_resolved_view`] before
//! the write-back, so the panicking call's snapshot is discarded. Writes from earlier
//! successful callbacks are already in the engine and survive.

use sunrise_gameplay_common::game::machine_containers::View;
use sunrise_items::items::ItemStack as GameStack;
use sunrise_plugin_sdk::identity::WorldId;
use sunrise_plugin_sdk::inventory::{Inventory, InventoryHolder};
use sunrise_plugin_sdk::item::{ItemStack as SdkItemStack, MaterialId};
use sunrise_plugin_sdk::spatial::BlockPos;

use crate::game::ServerGame;

/// The block names whose container inventory a plugin may reach.
///
/// Keyed on the block name, not on `Kind`: a shelf is `Kind::Generic`, a chiseled bookshelf is
/// `Kind::Bookshelf`, and a mod block entity is `Kind::Mod`, and none of them may be exposed.
/// The furnace family, brewing stands, composters, shulker boxes, jukeboxes, lecterns and
/// crafters are all outside the allowlist too.
const ALLOWED_BLOCKS: [&str; 6] = [
    "minecraft:chest",
    "minecraft:trapped_chest",
    "minecraft:barrel",
    "minecraft:hopper",
    "minecraft:dropper",
    "minecraft:dispenser",
];

/// Whether a block name may expose its container inventory.
///
/// A mod-namespace name is never in the list, so it is rejected before any container view is
/// consulted: that is what keeps `Kind::Mod` block entities from leaking slots.
fn is_allowed(name: &str) -> bool {
    ALLOWED_BLOCKS.contains(&name)
}

/// Runs `f` with a snapshot of the allowed container at `pos` in `world`, then writes back the
/// slots that changed.
///
/// Returns `false` without calling `f` when the block is not allowlisted, no container view
/// exists there, or a slot cannot be resolved before `f` runs.
pub(in crate::game) fn with_container(
    game: &mut ServerGame<'_>,
    world: &WorldId,
    pos: BlockPos,
    f: &mut dyn FnMut(&mut Inventory),
) -> bool {
    let at = (pos.x, pos.y, pos.z);
    let state = game.common.world.block(at.0, at.1, at.2);
    if !is_allowed(&game.common.res.facts().get(state).name) {
        return false;
    }
    let Some(view) = game.containers().view(at, false) else {
        return false;
    };
    with_resolved_view(game, world, &view, f)
}

/// The resolved-container half of [`with_container`]: every slot position and its current
/// stack are read before `f` runs, so an incomplete or vanished container never reaches the
/// plugin.
fn with_resolved_view(
    game: &mut ServerGame<'_>,
    world: &WorldId,
    view: &View,
    f: &mut dyn FnMut(&mut Inventory),
) -> bool {
    let mut original: Vec<Option<GameStack>> = Vec::with_capacity(view.len());
    for slot in 0..view.len() {
        let Some((part, index)) = view.locate(slot) else {
            return false;
        };
        let Some(entity) = game.common.world.block_entities.get(&part) else {
            return false;
        };
        let Some(stack) = entity.slots().get(index) else {
            return false;
        };
        original.push(stack.clone());
    }

    let holder = game.container_world_pos(view);
    let mut inventory =
        Inventory::new(game.inventory_kind(view)).with_holder(InventoryHolder::Block {
            world: world.clone(),
            pos: BlockPos::new(holder[0], holder[1], holder[2]),
        });
    let mut snapshot: Vec<Option<SdkItemStack>> = Vec::with_capacity(original.len());
    for (index, stack) in original.iter().enumerate() {
        let sdk = stack.as_ref().and_then(sdk_stack);
        if let Some(stack) = sdk.clone() {
            let _ = inventory.set(index, Some(stack));
        }
        snapshot.push(sdk);
    }

    f(&mut inventory);

    let mut changed = false;
    for (slot, before) in snapshot.iter().enumerate() {
        let after = inventory
            .get(slot)
            .ok()
            .flatten()
            .filter(|stack| !stack.is_empty());
        if after == before.as_ref() {
            // Untouched: leave the engine stack whole (`damage` and `extra` included).
            continue;
        }
        let written = after.map(|stack| game_stack(original[slot].as_ref(), stack));
        if let Some(target) = game.slot_mut_at(view, slot) {
            *target = written;
            changed = true;
        }
    }

    if changed {
        // One notification per container view, after every write: `view_changed` re-derives a
        // double chest's other half itself.
        game.view_changed(view);
    }
    true
}

fn sdk_stack(stack: &GameStack) -> Option<SdkItemStack> {
    if stack.count == 0 || &*stack.item == "minecraft:air" {
        return None;
    }
    let material = MaterialId::parse(&stack.item).ok()?;
    let amount = u8::try_from(stack.count.min(99)).ok().filter(|a| *a > 0)?;
    let sdk = SdkItemStack::new(material, amount).ok()?;
    // Damage has to cross the boundary: a listener cannot see a damaged item otherwise, and
    // CoreProtect only fills its `item_nbt` column when damage or custom data is set.
    Some(if stack.damage > 0 {
        sdk.with_damage(stack.damage)
    } else {
        sdk
    })
}

/// The engine stack a plugin's edited slot becomes.
///
/// A same-material write reuses the engine stack, so its damage and components survive unless the
/// plugin set a damage of its own. A new material carries material, count, and the plugin's damage
/// when there is one.
fn game_stack(original: Option<&GameStack>, stack: &SdkItemStack) -> GameStack {
    let same_material = original.is_some_and(
        |base| matches!(MaterialId::parse(&base.item), Ok(material) if material == stack.material),
    );
    let mut written = match original {
        Some(base) if same_material => {
            let mut merged = base.clone();
            merged.count = u32::from(stack.amount);
            merged
        }
        _ => GameStack::new(&stack.material.to_string(), u32::from(stack.amount)),
    };
    if let Some(damage) = stack.components.damage {
        written.damage = damage;
    }
    written
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;

    use sunrise_core::nbt::Tag;
    use sunrise_gameplay_common::game::Dim;
    use sunrise_items::item_data::StackData;
    use sunrise_level::chunk::Chunk;
    use sunrise_level::containers::{
        BlockEntity, ChiseledBookshelf, Crafter, Furnace, FurnaceKind, Jukebox, Shelf,
    };
    use sunrise_plugin_sdk::server::ServerContext;
    use sunrise_world::block_state_properties::BlockProperties;
    use sunrise_world::chunk::BlockState as GameBlockState;

    use super::*;
    use crate::game::machines::VIEW_CHANGED_CALLS;
    use crate::game::native_guest_turn_tests::with_guests;
    use crate::game::plugin_host::SunrisePluginHost;

    const CHEST: (i32, i32, i32) = (0, 64, 0);

    fn world() -> WorldId {
        WorldId::new("minecraft:overworld").unwrap()
    }

    fn item(name: &str, amount: u8) -> SdkItemStack {
        SdkItemStack::new(MaterialId::parse(name).unwrap(), amount).unwrap()
    }

    fn damaged_stack() -> GameStack {
        let mut data = StackData::default();
        data.custom_name = Some(Tag::String("Excalibur".into()));
        data.enchantments = vec![("minecraft:sharpness".into(), 5)];
        GameStack {
            item: "minecraft:diamond_sword".into(),
            count: 1,
            damage: 37,
            extra: Some(Box::new(data)),
        }
    }

    fn furnace() -> Furnace {
        Furnace {
            kind: FurnaceKind::Furnace,
            items: Default::default(),
            lit_remaining: 0,
            lit_total: 0,
            cooking_timer: 0,
            cooking_total: 0,
            speed: 1.0,
            recipes_used: Default::default(),
        }
    }

    /// Puts a block state and its block entity at `pos`, creating its chunk first when needed.
    fn place(
        game: &mut ServerGame<'_>,
        pos: (i32, i32, i32),
        name: &str,
        properties: &[(&str, &str)],
        entity: BlockEntity,
    ) {
        let key = (pos.0 >> 4, pos.2 >> 4);
        if !game.world.chunks.contains_key(&key) {
            game.world
                .chunks
                .insert(key, Arc::new(Chunk::empty(key.0, key.1)));
        }
        let mut props = BlockProperties::new();
        for (key, value) in properties {
            props.insert((*key).to_owned(), (*value).to_owned());
        }
        let descriptor = GameBlockState {
            name: name.into(),
            properties: props,
        };
        let id = game
            .pack
            .assets
            .registry
            .resolve(&descriptor)
            .unwrap_or_else(|error| panic!("block {name} must resolve: {error:?}"));
        game.world.set(pos.0, pos.1, pos.2, id).unwrap();
        game.world.block_entities.insert(pos, entity);
    }

    fn place_chest(game: &mut ServerGame<'_>, pos: (i32, i32, i32)) {
        place(
            game,
            pos,
            "minecraft:chest",
            &[],
            BlockEntity::Chest(vec![None; 27]),
        );
    }

    fn slot_at(game: &ServerGame<'_>, pos: (i32, i32, i32), index: usize) -> Option<GameStack> {
        game.world
            .block_entities
            .get(&pos)
            .and_then(|entity| entity.slots().get(index).cloned().flatten())
    }

    fn set_slot(
        game: &mut ServerGame<'_>,
        pos: (i32, i32, i32),
        index: usize,
        stack: Option<GameStack>,
    ) {
        let entity = game.world.block_entities.get_mut(&pos).unwrap();
        *entity.slot_mut(index).unwrap() = stack;
    }

    fn total(game: &ServerGame<'_>, pos: (i32, i32, i32)) -> u32 {
        (0..27)
            .filter_map(|index| slot_at(game, pos, index))
            .map(|stack| stack.count)
            .sum()
    }

    /// 1. The requested dimension, not the one loaded when the call starts.
    #[test]
    fn a_write_lands_in_the_requested_dimension_and_not_the_loaded_level() {
        with_guests(|game| {
            let overworld = world();
            let nether = WorldId::new("minecraft:the_nether").unwrap();
            // A chest with the same position in each level, so a wrong-level write is visible.
            place_chest(game, CHEST);
            set_slot(game, CHEST, 0, Some(GameStack::new("minecraft:stone", 1)));

            assert_eq!(game.enter_command_level(Dim::Nether), Some(Dim::Overworld));
            place_chest(game, CHEST);
            game.enter_command_level(Dim::Overworld).unwrap();
            assert_eq!(game.common.dim, Dim::Overworld);

            let mut host = SunrisePluginHost::new();
            host.with_live_server(game, |live| {
                assert!(live.with_container_world(&nether, &mut |cw| {
                    assert!(cw.with_container(
                        BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                        &mut |inv| {
                            inv.set(0, Some(item("minecraft:diamond", 3))).unwrap();
                        }
                    ));
                }));
            });
            assert_eq!(
                game.common.dim,
                Dim::Overworld,
                "the call restores the loaded level"
            );
            assert_eq!(
                slot_at(game, CHEST, 0).map(|stack| stack.item.to_string()),
                Some("minecraft:stone".to_owned()),
                "the loaded overworld chest is untouched"
            );

            game.enter_command_level(Dim::Nether).unwrap();
            let written = slot_at(game, CHEST, 0).unwrap();
            assert_eq!(written.item.to_string(), "minecraft:diamond");
            assert_eq!(written.count, 3);
            game.enter_command_level(Dim::Overworld).unwrap();
            let _ = (overworld, nether);
        });
    }

    /// 2. Allowlisted by block name: every other real container is rejected before the closure.
    #[test]
    fn only_allowlisted_block_names_reach_the_plugin() {
        with_guests(|game| {
            let world = world();

            let allowed: [(&str, BlockEntity, usize); 6] = [
                ("minecraft:chest", BlockEntity::Chest(vec![None; 27]), 27),
                (
                    "minecraft:trapped_chest",
                    BlockEntity::Chest(vec![None; 27]),
                    27,
                ),
                ("minecraft:barrel", BlockEntity::Chest(vec![None; 27]), 27),
                ("minecraft:hopper", BlockEntity::Chest(vec![None; 5]), 5),
                ("minecraft:dropper", BlockEntity::Chest(vec![None; 9]), 9),
                ("minecraft:dispenser", BlockEntity::Chest(vec![None; 9]), 9),
            ];
            for (offset, (name, entity, expected_size)) in allowed.into_iter().enumerate() {
                let pos = (offset as i32, 64, 0);
                place(game, pos, name, &[], entity);
                let mut size = None;
                assert!(
                    with_container(
                        game,
                        &world,
                        BlockPos::new(pos.0, pos.1, pos.2),
                        &mut |inv| {
                            size = Some(inv.size());
                        }
                    ),
                    "{name} is allowlisted"
                );
                assert_eq!(size, Some(expected_size), "{name} size");
            }

            let rejected: [(&str, BlockEntity, bool); 8] = [
                (
                    "minecraft:oak_shelf",
                    BlockEntity::Shelf(Box::<Shelf>::default()),
                    true,
                ),
                (
                    "minecraft:chiseled_bookshelf",
                    BlockEntity::ChiseledBookshelf(Box::<ChiseledBookshelf>::default()),
                    true,
                ),
                ("minecraft:furnace", BlockEntity::Furnace(furnace()), true),
                (
                    "minecraft:brewing_stand",
                    BlockEntity::Brewing(Box::default()),
                    true,
                ),
                (
                    "minecraft:crafter",
                    BlockEntity::Crafter(Crafter::default()),
                    true,
                ),
                (
                    "minecraft:jukebox",
                    BlockEntity::Jukebox(Jukebox::default()),
                    true,
                ),
                (
                    "minecraft:composter",
                    BlockEntity::Chest(vec![None; 1]),
                    true,
                ),
                (
                    "minecraft:shulker_box",
                    BlockEntity::Chest(vec![None; 27]),
                    true,
                ),
            ];
            for (offset, (name, entity, is_container)) in rejected.into_iter().enumerate() {
                let pos = (offset as i32 + 10, 64, 0);
                place(game, pos, name, &[], entity);
                if is_container {
                    assert!(
                        game.containers().view(pos, false).is_some(),
                        "{name} really is an engine container the name gate must reject"
                    );
                }
                let mut called = false;
                assert!(
                    !with_container(
                        game,
                        &world,
                        BlockPos::new(pos.0, pos.1, pos.2),
                        &mut |_| {
                            called = true;
                        }
                    ),
                    "{name} is not allowlisted"
                );
                assert!(!called, "{name} never reaches the plugin");
            }

            // A mod-namespace block cannot be placed in a vanilla registry, so the gate is what
            // gets asserted: the name check runs before the container view, so a `Kind::Mod`
            // block entity can never hand its slots over no matter what it holds.
            assert!(!is_allowed("example:mod_barrel"));
            let pos = (30, 64, 0);
            place(
                game,
                pos,
                "minecraft:shulker_box",
                &[],
                BlockEntity::Chest(vec![None; 9]),
            );
            let mut called = false;
            assert!(!with_container(
                game,
                &world,
                BlockPos::new(pos.0, pos.1, pos.2),
                &mut |_| called = true
            ));
            assert!(!called);
        });
    }

    /// 3. A missing or incomplete container never runs the closure.
    #[test]
    fn an_incomplete_or_missing_container_never_calls_the_closure() {
        with_guests(|game| {
            let world = world();

            // The container block still exists but its block entity is gone.
            place_chest(game, CHEST);
            game.world.block_entities.remove(&CHEST);
            let mut called = false;
            assert!(!with_container(
                game,
                &world,
                BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                &mut |_| called = true
            ));
            assert!(!called, "a vanished container never reaches the plugin");

            // A double chest whose right half disappears after the view is resolved.
            let left = (40, 64, 0);
            let right = (41, 64, 0);
            place(
                game,
                left,
                "minecraft:chest",
                &[("type", "left"), ("facing", "north")],
                BlockEntity::Chest(vec![None; 27]),
            );
            place(
                game,
                right,
                "minecraft:chest",
                &[("type", "right"), ("facing", "north")],
                BlockEntity::Chest(vec![None; 27]),
            );
            let view = game.containers().view(left, false).unwrap();
            assert_eq!(view.len(), 54);
            game.world.block_entities.remove(&right);
            let mut called = false;
            assert!(!with_resolved_view(game, &world, &view, &mut |_| called = true));
            assert!(!called, "an incomplete view never reaches the plugin");
        });
    }

    /// 4. Diff, not copy: untouched stacks and counts keep engine damage and components.
    #[test]
    fn untouched_slots_and_same_material_writes_preserve_engine_damage_and_components() {
        with_guests(|game| {
            let world = world();
            place_chest(game, CHEST);
            let untouched = damaged_stack();
            let resized = damaged_stack();
            set_slot(game, CHEST, 0, Some(untouched.clone()));
            set_slot(game, CHEST, 1, Some(resized.clone()));

            assert!(with_container(
                game,
                &world,
                BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                &mut |inv| {
                    let mut stack = inv.get(1).unwrap().unwrap().clone();
                    stack.amount = 2;
                    inv.set(1, Some(stack)).unwrap();
                    inv.set(2, Some(item("minecraft:dirt", 5))).unwrap();
                }
            ));

            assert_eq!(
                slot_at(game, CHEST, 0),
                Some(untouched),
                "an untouched stack is byte-identical"
            );
            let mut expected = resized;
            expected.count = 2;
            assert_eq!(
                slot_at(game, CHEST, 1),
                Some(expected),
                "a same-material amount change keeps damage and extra"
            );
            let created = slot_at(game, CHEST, 2).unwrap();
            assert_eq!(created.item.to_string(), "minecraft:dirt");
            assert_eq!(created.count, 5);
            assert_eq!(
                created.damage, 0,
                "a created stack carries material+count only"
            );
            assert!(created.extra.is_none(), "a created stack has no components");
        });
    }

    /// 5. `amount: 0` clears the engine slot, never storing a zero stack.
    #[test]
    fn a_zero_amount_from_the_plugin_clears_the_engine_slot() {
        with_guests(|game| {
            let world = world();
            place_chest(game, CHEST);
            set_slot(game, CHEST, 0, Some(GameStack::new("minecraft:stone", 4)));
            assert!(with_container(
                game,
                &world,
                BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                &mut |inv| {
                    inv.set(0, Some(item("minecraft:stone", 0))).unwrap();
                }
            ));
            assert_eq!(slot_at(game, CHEST, 0), None);
        });
    }

    /// 6. Double chest: 54 slots, both halves addressed, one announcement.
    #[test]
    fn a_double_chest_exposes_54_slots_and_announces_the_change_once() {
        with_guests(|game| {
            let world = world();
            let left = (50, 64, 0);
            let right = (51, 64, 0);
            place(
                game,
                left,
                "minecraft:chest",
                &[("type", "left"), ("facing", "north")],
                BlockEntity::Chest(vec![None; 27]),
            );
            place(
                game,
                right,
                "minecraft:chest",
                &[("type", "right"), ("facing", "north")],
                BlockEntity::Chest(vec![None; 27]),
            );
            set_slot(game, right, 0, Some(GameStack::new("minecraft:stone", 1)));
            set_slot(game, left, 0, Some(GameStack::new("minecraft:dirt", 2)));

            VIEW_CHANGED_CALLS.with(|calls| calls.set(0));
            let mut size = None;
            assert!(with_container(
                game,
                &world,
                BlockPos::new(left.0, left.1, left.2),
                &mut |inv| {
                    size = Some(inv.size());
                    let mut first = inv.get(0).unwrap().unwrap().clone();
                    first.amount = 5;
                    inv.set(0, Some(first)).unwrap();
                    inv.set(27, Some(item("minecraft:diamond", 1))).unwrap();
                }
            ));

            assert_eq!(size, Some(54), "both halves are exposed");
            assert_eq!(
                slot_at(game, right, 0).map(|stack| stack.count),
                Some(5),
                "slot 0 is the right half's slot 0"
            );
            assert_eq!(
                slot_at(game, left, 0).map(|stack| stack.item.to_string()),
                Some("minecraft:diamond".to_owned()),
                "slot 27 is the left half's slot 0"
            );
            VIEW_CHANGED_CALLS.with(|calls| {
                assert_eq!(
                    calls.get(),
                    1,
                    "one announcement for the whole double chest"
                )
            });
        });
    }

    /// 7. No duplication or loss across a no-op and a same-material change.
    #[test]
    fn total_counts_survive_a_noop_and_a_same_material_change() {
        with_guests(|game| {
            let world = world();
            place_chest(game, CHEST);
            set_slot(game, CHEST, 0, Some(GameStack::new("minecraft:stone", 10)));
            set_slot(game, CHEST, 1, Some(GameStack::new("minecraft:stone", 5)));
            let original = total(game, CHEST);
            assert_eq!(original, 15);

            assert!(with_container(
                game,
                &world,
                BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                &mut |_| {}
            ));
            assert_eq!(total(game, CHEST), original, "a no-op keeps every item");

            assert!(with_container(
                game,
                &world,
                BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                &mut |inv| {
                    let mut first = inv.get(0).unwrap().unwrap().clone();
                    let mut second = inv.get(1).unwrap().unwrap().clone();
                    (first.amount, second.amount) = (second.amount, first.amount);
                    inv.set(0, Some(first)).unwrap();
                    inv.set(1, Some(second)).unwrap();
                }
            ));
            assert_eq!(
                total(game, CHEST),
                original,
                "a same-material swap neither duplicates nor loses"
            );
            assert_eq!(slot_at(game, CHEST, 0).map(|stack| stack.count), Some(5));
            assert_eq!(slot_at(game, CHEST, 1).map(|stack| stack.count), Some(10));
        });
    }

    /// 8. A no-op writes nothing and announces nothing.
    #[test]
    fn a_noop_closure_writes_nothing_and_announces_nothing() {
        with_guests(|game| {
            let world = world();
            place_chest(game, CHEST);
            let original = damaged_stack();
            set_slot(game, CHEST, 0, Some(original.clone()));
            game.world.modified.clear();
            VIEW_CHANGED_CALLS.with(|calls| calls.set(0));

            let mut calls = 0;
            assert!(with_container(
                game,
                &world,
                BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                &mut |_| calls += 1
            ));
            assert_eq!(calls, 1, "the closure still runs for an allowed container");
            assert_eq!(slot_at(game, CHEST, 0), Some(original));
            assert!(
                game.world.modified.is_empty(),
                "no container_changed for an untouched container"
            );
            VIEW_CHANGED_CALLS.with(|calls| {
                assert_eq!(calls.get(), 0, "no view_changed for an untouched container")
            });
        });
    }

    /// 9. Reachable through `ServerContext::with_container_world`, not only the concrete type.
    #[test]
    fn the_bridge_is_reachable_through_the_server_context() {
        with_guests(|game| {
            let world = world();
            place_chest(game, CHEST);
            let mut host = SunrisePluginHost::new();
            host.with_live_server(game, |live| {
                let context: &mut dyn ServerContext = live;
                let mut ran = false;
                assert!(context.with_container_world(&world, &mut |cw| {
                    ran = true;
                    assert!(cw.with_container(
                        BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                        &mut |inv| {
                            inv.set(0, Some(item("minecraft:emerald", 2))).unwrap();
                        }
                    ));
                }));
                assert!(ran);
            });
            assert_eq!(slot_at(game, CHEST, 0).map(|stack| stack.count), Some(2));
        });
    }

    /// 10. A panicking handler discards its own snapshot; earlier writes survive.
    #[test]
    fn a_panicking_handler_discards_its_snapshot_but_keeps_earlier_writes() {
        with_guests(|game| {
            let world = world();
            place_chest(game, CHEST);
            set_slot(game, CHEST, 0, Some(GameStack::new("minecraft:stone", 1)));
            set_slot(game, CHEST, 1, Some(GameStack::new("minecraft:dirt", 1)));
            let mut host = SunrisePluginHost::new();

            let result = catch_unwind(AssertUnwindSafe(|| {
                host.with_live_server(game, |live| {
                    let _ = live.with_container_world(&world, &mut |cw| {
                        assert!(cw.with_container(
                            BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                            &mut |inv| {
                                inv.set(0, Some(item("minecraft:diamond", 2))).unwrap();
                            }
                        ));
                        let _ = cw.with_container(
                            BlockPos::new(CHEST.0, CHEST.1, CHEST.2),
                            &mut |inv| {
                                inv.set(1, Some(item("minecraft:emerald", 9))).unwrap();
                                panic!("the handler panicked");
                            },
                        );
                    });
                });
            }));

            assert!(result.is_err(), "the panic reaches the host");
            assert_eq!(
                slot_at(game, CHEST, 0).map(|stack| (stack.item.to_string(), stack.count)),
                Some(("minecraft:diamond".to_owned(), 2)),
                "the earlier successful callback's write survives"
            );
            assert_eq!(
                slot_at(game, CHEST, 1),
                Some(GameStack::new("minecraft:dirt", 1)),
                "the panicking call's snapshot is discarded"
            );
            assert_eq!(game.common.dim, Dim::Overworld, "the level is restored");
        });
    }
}
