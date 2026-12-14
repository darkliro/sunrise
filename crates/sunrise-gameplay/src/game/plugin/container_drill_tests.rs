//! V2 container drills: the real host's container bridge, driven by the engine's own menus, with
//! CoreProtect reading and writing the chest.
//!
//! Drill 1 (`open_click_close_writes_amounts`) opens a stocked chest as a guest, shift-clicks two
//! stacks out, closes it, and checks that the close-diff rows carry exactly the amounts the
//! container lost, plus the damaged stack's `item_nbt`.
//! Drill 2 (`rollback_restores_container_totals`) repeats that edit, then runs the real
//! `/co rollback` command and checks the chest's per-material totals are back to the pre-edit set.
//! Slots are not asserted: `add_item` merges into any matching stack, so a rollback is free to
//! put a restored stack in a different slot.
//!
//! Neither drill makes a parity-ledger claim: `InventoryClick` stays partial for its own reason
//! (hub menus map `Slots::Native` to `InventoryHolder::Custom`) in another repository.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use sunrise_coreprotect::ContainerRow;
use sunrise_coreprotect::sdk_plugin::{CoreProtectPlugin, CoreProtectService, PLUGIN_NAME};
use sunrise_coreprotect::types::{Action, Position};
use sunrise_gameplay_common::game::lan_actions::MenuOpen;
use sunrise_items::items::ItemStack;
use sunrise_level::chunk::Chunk;
use sunrise_level::containers::BlockEntity;
use sunrise_protocol::packets::play::{ContainerClick, Serverbound};

use crate::game::ServerGame;
use crate::game::native_guest_turn_tests::with_resident_guests;
use crate::game::server_side::lan_crafting::MenuRemoval;

const WORLD: &str = "minecraft:overworld";
const GUEST: u32 = 12;
const CHEST: (i32, i32, i32) = (1, 64, 1);

fn install_coreprotect(game: &mut ServerGame<'_>) -> (tempfile::TempDir, Arc<CoreProtectService>) {
    let data = tempfile::tempdir().expect("a plugin data folder");
    game.plugin_host_mut().set_data_dir(data.path());
    game.plugin_host_mut()
        .plugins_mut()
        .register(Box::new(CoreProtectPlugin::new()))
        .expect("register CoreProtect");
    let enabled = game.plugin_boot().expect("plugin boot");
    assert!(
        enabled.iter().any(|name| name == PLUGIN_NAME),
        "CoreProtect did not enable: {enabled:?}"
    );
    let service = game
        .plugin_host()
        .services()
        .get::<CoreProtectService>()
        .expect("the CoreProtect service");
    (data, service)
}

/// A three-row chest at `pos` whose listed slots hold `items`.
fn stock_chest(game: &mut ServerGame<'_>, pos: (i32, i32, i32), items: &[(usize, ItemStack)]) {
    // Two chests can share a column; replacing the chunk would erase the world.
    let key = (pos.0 >> 4, pos.2 >> 4);
    if !game.common.world.chunks.contains_key(&key) {
        game.common
            .world
            .chunks
            .insert(key, Arc::new(Chunk::empty(key.0, key.1)));
    }
    let state = game
        .common
        .pack
        .assets
        .registry
        .default_state("minecraft:chest")
        .expect("the chest block state");
    game.common
        .world
        .set(pos.0, pos.1, pos.2, state)
        .expect("place the chest block");
    let mut slots = vec![None; 27];
    for (slot, item) in items {
        slots[*slot] = Some(item.clone());
    }
    game.common
        .world
        .block_entities
        .insert(pos, BlockEntity::Chest(slots));
}

/// The chest's own per-material totals, read straight from the block entity (not the SDK view).
fn chest_totals(game: &ServerGame<'_>, pos: (i32, i32, i32)) -> BTreeMap<String, u32> {
    let mut totals = BTreeMap::new();
    if let Some(BlockEntity::Chest(items)) = game.common.world.block_entities.get(&pos) {
        for stack in items.iter().flatten() {
            // An empty/air stack is not content, however it got left in the slot.
            if stack.count == 0 || &*stack.item == "minecraft:air" {
                continue;
            }
            *totals.entry(stack.item.to_string()).or_insert(0) += stack.count;
        }
    }
    totals
}

fn open_window(game: &ServerGame<'_>, conn: u32) -> i32 {
    game.server
        .lan
        .as_ref()
        .expect("the fixture hub")
        .hub
        .guest(conn)
        .and_then(|guest| guest.menu.as_ref())
        .map(|menu| menu.window)
        .expect("a menu is open")
}

/// The guest's shift-click on one menu slot.
fn quick_move(game: &mut ServerGame<'_>, conn: u32, slot: i16) {
    let window = open_window(game, conn);
    game.lan_guest_packet(
        conn,
        Serverbound::ContainerClick(ContainerClick {
            container: window,
            state: 0,
            slot,
            button: 0,
            input: sunrise_sim::lan::menu::input::QUICK_MOVE,
            changed: Vec::new(),
            carried: None,
        }),
    );
}

/// Open the stocked chest as the guest, shift-click the stone and the damaged sword out, close.
fn click_and_close(game: &mut ServerGame<'_>) {
    assert_eq!(game.open_block_menu(GUEST, CHEST), MenuOpen::Opened);
    quick_move(game, GUEST, 0);
    quick_move(game, GUEST, 2);
    assert!(
        game.guest_remove_menus(GUEST, MenuRemoval::Live, false)
            .is_some(),
        "the chest menu closed"
    );
}

fn row_for<'a>(rows: &'a [ContainerRow], material: &str) -> &'a ContainerRow {
    rows.iter()
        .find(|row| row.material == material)
        .unwrap_or_else(|| panic!("no {material} row in {rows:?}"))
}

/// The chest's contents: slot 0 stone 64, slot 1 dirt 64, slot 2 a damaged sword.
fn stocked_chest(game: &mut ServerGame<'_>) -> BTreeMap<String, u32> {
    stock_chest(
        game,
        CHEST,
        &[
            (0, ItemStack::new("minecraft:stone", 64)),
            (1, ItemStack::new("minecraft:dirt", 64)),
            (
                2,
                ItemStack {
                    damage: 5,
                    ..ItemStack::new("minecraft:diamond_sword", 1)
                },
            ),
        ],
    );
    chest_totals(game, CHEST)
}

#[test]
#[ignore = "daily"]
fn open_click_close_writes_amounts() {
    with_resident_guests(|game| {
        let (_data, service) = install_coreprotect(game);
        let before = stocked_chest(game);
        click_and_close(game);
        let after = chest_totals(game, CHEST);
        assert_ne!(before, after, "the clicks changed the container");
        service.flush().expect("the log worker flushed");

        let rows = service
            .containers_at(WORLD, Position::new(CHEST.0, CHEST.1, CHEST.2), 50, 0)
            .expect("the container rows");
        assert!(!rows.is_empty(), "the close diff logged the edit");

        // One row per changed material, with the exact delta the container took.
        let materials: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        let mut changed = 0;
        for material in materials {
            let before_count = before.get(material).copied().unwrap_or(0);
            let after_count = after.get(material).copied().unwrap_or(0);
            if before_count == after_count {
                assert!(
                    rows.iter().all(|row| &row.material != material),
                    "{material} did not change, so it has no row: {rows:?}"
                );
                continue;
            }
            changed += 1;
            let row = row_for(&rows, material);
            let delta = i64::from(after_count) - i64::from(before_count);
            assert_eq!(
                row.amount, delta,
                "{material}'s row amount is the container delta: {rows:?}"
            );
            assert_eq!(row.user, "guest12");
            assert_eq!(row.world, WORLD);
            assert_eq!(row.pos, Position::new(CHEST.0, CHEST.1, CHEST.2));
            assert_eq!(
                row.action,
                if delta < 0 {
                    Action::ContainerRemove
                } else {
                    Action::ContainerAdd
                }
            );
        }
        assert_eq!(
            changed,
            rows.len(),
            "one row per changed material, no phantom rows: {rows:?}"
        );

        // The amounts are the stacks the chest actually held, not just self-consistent.
        assert_eq!(before.get("minecraft:stone"), Some(&64));
        assert_eq!(before.get("minecraft:diamond_sword"), Some(&1));
        assert_eq!(
            after.get("minecraft:stone"),
            None,
            "the stone stack left the chest"
        );
        assert_eq!(row_for(&rows, "minecraft:stone").amount, -64);

        // `item_nbt` is only meaningful for a stack that carries damage or custom data, so the
        // damaged sword is the one stack whose row is asserted on it.
        assert_eq!(
            row_for(&rows, "minecraft:diamond_sword")
                .item_nbt
                .as_deref(),
            Some("{Damage:5}"),
            "the damaged stack's nbt survives the close diff"
        );
    });
}

#[test]
#[ignore = "daily"]
fn rollback_restores_container_totals() {
    with_resident_guests(|game| {
        let (_data, service) = install_coreprotect(game);
        let before = stocked_chest(game);
        click_and_close(game);
        let after = chest_totals(game, CHEST);
        assert_ne!(before, after, "the clicks changed the container");
        service.flush().expect("the log worker flushed");

        let rows = service
            .containers_at(WORLD, Position::new(CHEST.0, CHEST.1, CHEST.2), 50, 0)
            .expect("the container rows");
        assert_eq!(rows.len(), 2, "the two removals were logged: {rows:?}");
        assert!(
            rows.iter().all(|row| !row.rolled_back),
            "the rows are live before the rollback: {rows:?}"
        );

        // CoreProtect's own rollback command, through the host's command dispatcher. The console
        // actor is the trusted source, so no permission grant is needed; `u:` names the actor and
        // `c:1,64,1 r:0` pins the one chest the rows belong to.
        assert!(
            game.run_command("co rollback u:guest12 c:1,64,1 r:0"),
            "the /co rollback command succeeded"
        );

        let restored = chest_totals(game, CHEST);
        assert_eq!(
            restored, before,
            "the rollback restored every material's total"
        );
        assert_eq!(restored.get("minecraft:stone"), Some(&64));
        assert_eq!(restored.get("minecraft:diamond_sword"), Some(&1));

        let rolled = service
            .containers_at(WORLD, Position::new(CHEST.0, CHEST.1, CHEST.2), 50, 0)
            .expect("the container rows after the rollback");
        assert!(
            rolled.iter().all(|row| row.rolled_back),
            "the rollback flagged every container row it applied: {rolled:?}"
        );
    });
}
