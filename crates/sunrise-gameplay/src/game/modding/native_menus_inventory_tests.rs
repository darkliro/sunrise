//! Engine-driven `InventoryOpenEvent` and `InventoryCloseEvent`: the veto keeps the previous
//! menu open, and every removal reports exactly one close.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::game::server_side::lan_crafting::MenuRemoval;
use sunrise_gameplay_common::game::lan_actions::MenuOpen;
use sunrise_level::chunk::Chunk;
use sunrise_level::containers::BlockEntity;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::inventory::{InventoryCloseEvent, InventoryOpenEvent};
use sunrise_plugin_sdk::inventory::{InventoryHolder, InventoryKind};
use sunrise_plugin_sdk::manager::{Plugin, PluginContext};
use sunrise_plugin_sdk::plugin::PluginMeta;
use sunrise_plugin_sdk::prelude::SdkResult;
use sunrise_sim::lan::PlayerSender;

use super::*;
use crate::game::ServerGame;
use crate::game::native_guest_turn_tests::with_guests;

const GUEST: u32 = 12;

#[derive(Default)]
struct Control {
    seen: Mutex<Vec<String>>,
    veto_open: AtomicBool,
}

impl Control {
    fn push(&self, line: String) {
        self.seen.lock().unwrap().push(line);
    }

    fn lines(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    fn closes(&self) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|line| line.starts_with("close:"))
            .collect()
    }
}

struct Recorder {
    meta: PluginMeta,
    control: Arc<Control>,
}

fn holder_label(holder: &Option<InventoryHolder>) -> String {
    match holder {
        Some(InventoryHolder::Block { world, pos }) => {
            format!("block:{world}:{}:{}:{}", pos.x, pos.y, pos.z)
        }
        Some(InventoryHolder::Entity(id)) => format!("entity:{}", id.as_u64()),
        Some(InventoryHolder::Player(id)) => format!("player:{}", id.as_u128()),
        Some(InventoryHolder::Custom { plugin, tag }) => format!("custom:{plugin}:{tag}"),
        // `InventoryHolder` is `#[non_exhaustive]`: a new holder kind must stay distinguishable
        // from "no holder" in the assertion text.
        Some(_) => "unknown-holder".to_owned(),
        None => "none".to_owned(),
    }
}

impl Plugin for Recorder {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let control = Arc::clone(&self.control);
        ctx.subscribe::<InventoryOpenEvent>(EventPriority::Normal, move |event, _server| {
            control.push(format!(
                "open:{}:{}:{:?}:{}",
                event.player.as_u128(),
                event.inventory_id.as_u64(),
                event.inventory_kind,
                holder_label(&event.holder)
            ));
            if control.veto_open.load(Ordering::Relaxed) {
                event.cancelled = true;
            }
        });
        let control = Arc::clone(&self.control);
        ctx.subscribe::<InventoryCloseEvent>(EventPriority::Normal, move |event, _server| {
            control.push(format!(
                "close:{}:{}:{:?}:{}",
                event.player.as_u128(),
                event.inventory_id.as_u64(),
                event.inventory_kind,
                holder_label(&event.holder)
            ));
        });
        Ok(())
    }
}

/// Boot the recorder plugin and keep at least one receiver alive for the guest's packets.
fn record(game: &mut ServerGame<'_>) -> Arc<Control> {
    let (tx, _rx) = std::sync::mpsc::channel();
    game.server
        .lan
        .as_mut()
        .unwrap()
        .hub
        .guests
        .update(0, |guest| {
            guest.sender = PlayerSender::new(tx, Arc::default())
        });
    let control = Arc::new(Control::default());
    game.plugin_host_mut()
        .plugins_mut()
        .register(Box::new(Recorder {
            meta: PluginMeta::new("inventory-recorder", "1.0.0")
                .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(4, 0)),
            control: Arc::clone(&control),
        }))
        .unwrap();
    game.plugin_boot().unwrap();
    control
}

/// A single chest at `pos`, in a loaded chunk.
fn chest(game: &mut ServerGame<'_>, pos: (i32, i32, i32)) {
    // Two chests can share a column; replacing its chunk would erase the first block.
    let key = (pos.0 >> 4, pos.2 >> 4);
    if !game.world.chunks.contains_key(&key) {
        game.world
            .chunks
            .insert(key, Arc::new(Chunk::empty(key.0, key.1)));
    }
    let state = game
        .pack
        .assets
        .registry
        .default_state("minecraft:chest")
        .unwrap();
    game.world.set(pos.0, pos.1, pos.2, state).unwrap();
    game.world
        .block_entities
        .insert(pos, BlockEntity::Chest(vec![None; 27]));
}

fn open_window(game: &ServerGame<'_>, conn: u32) -> i32 {
    game.server
        .lan
        .as_ref()
        .unwrap()
        .hub
        .guest(conn)
        .and_then(|guest| guest.menu.as_ref())
        .map(|menu| menu.window)
        .expect("a menu is open")
}

/// An engine block open names the chest's block and kind to the listener.
#[test]
fn engine_inventory_open_names_the_chest_holder_and_kind() {
    with_guests(|game| {
        let control = record(game);
        chest(game, (1, 64, 1));
        assert_eq!(game.open_block_menu(GUEST, (1, 64, 1)), MenuOpen::Opened);
        let window = open_window(game, GUEST);
        let expected = format!("open:12:{window}:Chest(3):block:minecraft:overworld:1:64:1");
        assert_eq!(
            control.lines().first().map(String::as_str),
            Some(expected.as_str())
        );
    });
}

/// A vetoed open returns the still-open reply and leaves the previous menu installed.
#[test]
fn a_cancelled_inventory_open_keeps_the_previous_menu() {
    with_guests(|game| {
        let control = record(game);
        chest(game, (1, 64, 1));
        chest(game, (3, 64, 1));
        assert_eq!(game.open_block_menu(GUEST, (1, 64, 1)), MenuOpen::Opened);
        let before = open_window(game, GUEST);
        control.veto_open.store(true, Ordering::Relaxed);
        assert_eq!(game.open_block_menu(GUEST, (3, 64, 1)), MenuOpen::Cancelled);
        assert_eq!(open_window(game, GUEST), before, "the old menu stays open");
        assert!(
            control
                .lines()
                .iter()
                .any(|line| line.ends_with(":block:minecraft:overworld:3:64:1")),
            "the vetoed inventory was announced: {:?}",
            control.lines()
        );
        assert!(
            control.closes().is_empty(),
            "a vetoed open closes nothing: {:?}",
            control.lines()
        );
    });
}

/// One removal reports one close with the inventory's holder, and a second removal finds
/// nothing left to close.
#[test]
fn inventory_close_fires_once_per_removal() {
    with_guests(|game| {
        let control = record(game);
        chest(game, (1, 64, 1));
        assert_eq!(game.open_block_menu(GUEST, (1, 64, 1)), MenuOpen::Opened);
        let window = open_window(game, GUEST);
        assert_eq!(
            game.guest_remove_menus(GUEST, MenuRemoval::Live, false),
            Some(window)
        );
        assert_eq!(
            control.closes(),
            vec![format!(
                "close:12:{window}:Chest(3):block:minecraft:overworld:1:64:1"
            )]
        );
        assert_eq!(
            game.guest_remove_menus(GUEST, MenuRemoval::Live, false),
            None,
            "nothing is left to close"
        );
        assert_eq!(control.closes().len(), 1, "the close fired exactly once");
    });
}

/// The menu registry ids the engine opens map to the kinds the SDK names.
#[test]
fn menu_ids_map_to_their_inventory_kinds() {
    let at = Slots::Block((0, 64, 0));
    assert_eq!(
        inventory_kind("minecraft:generic_9x1", at),
        InventoryKind::Chest(1)
    );
    assert_eq!(
        inventory_kind("minecraft:generic_9x3", at),
        InventoryKind::Chest(3)
    );
    assert_eq!(
        inventory_kind("minecraft:generic_9x6", at),
        InventoryKind::Chest(6)
    );
    assert_eq!(
        inventory_kind("minecraft:generic_3x3", at),
        InventoryKind::Dispenser
    );
    assert_eq!(
        inventory_kind("minecraft:hopper", at),
        InventoryKind::Hopper
    );
    assert_eq!(
        inventory_kind("minecraft:barrel", at),
        InventoryKind::Barrel
    );
    assert_eq!(
        inventory_kind("minecraft:shulker_box", at),
        InventoryKind::ShulkerBox
    );
    assert_eq!(
        inventory_kind("minecraft:furnace", at),
        InventoryKind::Furnace
    );
    assert_eq!(
        inventory_kind("minecraft:crafting", at),
        InventoryKind::Workbench
    );
    assert_eq!(
        inventory_kind("minecraft:merchant", Slots::Native),
        InventoryKind::Merchant
    );
    assert_eq!(
        inventory_kind("sunrise:mount_inventory", Slots::Native),
        InventoryKind::Chest(3)
    );
    // The ender chest shares `generic_9x3` with chests; its slots decide.
    assert_eq!(
        inventory_kind("minecraft:generic_9x3", Slots::Ender),
        InventoryKind::EnderChest
    );
}
