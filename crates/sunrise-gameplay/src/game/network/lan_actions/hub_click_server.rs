use super::*;
use std::cell::RefCell;
use sunrise_gameplay_common::game::{lan_menu_data::ClickReply, stacked_on_other::Pickup};
use sunrise_plugin_sdk::event::Cancellable;
use sunrise_plugin_sdk::events::inventory::InventoryClickEvent;
use sunrise_plugin_sdk::identity::{InventoryId, PlayerId, WorldId};
use sunrise_plugin_sdk::inventory::{
    ClickType, InventoryAction, InventoryHolder, InventoryKind, InventorySection,
};
use sunrise_plugin_sdk::spatial::BlockPos as SdkBlockPos;
use sunrise_sim::lan::menu::input;
use sunrise_sim::menu::StackedOutcome;

/// What one hub click did: the stacks it threw out, the slots it changed, and whether a plugin
/// vetoed it, in which case nothing was written.
pub(in crate::game::server_side) struct HubClick {
    drops: Vec<ItemStack>,
    changed: Vec<usize>,
    cancelled: bool,
}

impl crate::game::ServerGame<'_> {
    /// Run the prepared click with the LAN host lifted out of the game, the game lent to it as
    /// the mods' `menu_slot_rules` (their read-only `Host`; what it reads of the LAN host answers
    /// as if none were open) and the mods' answer to the pickup, if they gave one. A plugin's
    /// `InventoryClickEvent` is asked first, before the click changes anything; a vetoed click
    /// writes nothing and is spent.
    pub(in crate::game::server_side) fn hub_click_run(
        &mut self,
        conn: u32,
        p: &play::ContainerClick,
        prepared: &RefCell<Option<sunrise_sim::lan::containers::PreparedClick>>,
        answer: Option<&StackedOutcome>,
    ) -> Option<HubClick> {
        if self.hub_click_event(conn, p) {
            return Some(HubClick {
                drops: Vec::new(),
                changed: Vec::new(),
                cancelled: true,
            });
        }
        let mut click = prepared.take()?;
        self.with_lan_lifted(|game, host| {
            let rules = ItemRules(
                game.items(),
                &game.stations().enchantments,
                Some(&*game),
                answer,
                click.container_insert_rules().to_vec(),
            );
            let (drops, changed) = host.hub.run_click(&mut click, p, &rules);
            host.hub.write_click(click, &mut game.world);
            HubClick {
                drops,
                changed,
                cancelled: false,
            }
        })
    }
    /// `InventoryClickEvent` for a hub click, asked with the LAN host in place and before the
    /// click runs: a plugin hears what the click would do and may stop it. Only the packet's
    /// input and button and the stacks the click finds name the type and the action; no drag
    /// event is emitted on this route, and a `QUICK_CRAFT` click is reported with
    /// `InventoryAction::Nothing`. A pickup the mods decide first (`item_stacked_on_other`) is
    /// asked before the click, so a refused pickup never reaches this event. True when a
    /// listener vetoed the click.
    fn hub_click_event(&mut self, conn: u32, p: &play::ContainerClick) -> bool {
        if !self.plugin_host().event_listeners::<InventoryClickEvent>() {
            return false;
        }
        let Some(host) = self.server.lan.as_ref() else {
            return false;
        };
        let Some(guest) = host.hub.guest(conn) else {
            return false;
        };
        let player = PlayerId::new(guest.uuid);
        let world = self.plugin_world_id();
        let menu = guest.menu.as_ref().filter(|m| m.window == p.container);
        let raw = i32::from(p.slot);
        let (section, slot) = click_section(menu.map_or(0, |m| m.size), raw);
        let (cursor, clicked) = usize::try_from(p.slot)
            .ok()
            .and_then(|slot| host.hub.click_stacks(conn, slot, &self.common.world))
            .unwrap_or((guest.carried.clone(), None));
        let (kind, holder) = match menu {
            Some(menu) => (
                hub_inventory_kind(&menu.registry_id, menu.slots, menu.size),
                hub_inventory_holder(&world, player, &menu.registry_id, menu.slots),
            ),
            None => (InventoryKind::Player, InventoryHolder::Player(player)),
        };
        let limit = cursor
            .as_ref()
            .or(clicked.as_ref())
            .map_or(64, |stack| self.stack_max_size(stack));
        let mut event = InventoryClickEvent {
            player,
            // The player's own inventory is window 0; a menu names its own.
            inventory_id: InventoryId::new(u64::try_from(p.container.max(0)).unwrap_or(0)),
            inventory_kind: kind,
            holder: Some(holder),
            title: None,
            clicked_section: Some(section),
            slot,
            raw_slot: raw,
            click: click_type(p, section),
            action: click_action(p, section, cursor.as_ref(), clicked.as_ref(), limit),
            current_item: clicked.as_ref().and_then(sdk_stack),
            cursor: cursor.as_ref().and_then(sdk_stack),
            hotbar_button: (p.input == input::SWAP && (0..=8).contains(&p.button))
                .then_some(p.button as u8),
            cancelled: false,
        };
        self.plugin_dispatch(&mut event);
        event.is_cancelled()
    }
    /// `ServerGamePacketListenerImpl.handleContainerClick` for the guest `conn`. The hub reads
    /// what the click may do and the container it clicks; a pickup the mods listen to is then
    /// decided with the game whole (`stacked_pickup`: they are fired with `HostSide`, the LAN host
    /// still in place); and the click itself runs with the host lifted out of the game. Returns
    /// the stacks the click threw out, or `None` for a refused click.
    pub(in crate::game::server_side) fn lan_hub_click(
        &mut self,
        conn: u32,
        p: &play::ContainerClick,
    ) -> Option<Vec<ItemStack>> {
        let host = self.server.lan.as_mut()?;
        let mut prepared = host.hub.prepare_click(conn, p, &self.common.world, false)?;
        let frozen = if sunrise_gameplay_common::game::stacked_listened() {
            host.hub
                .stacked_click(&mut prepared, p)
                .filter(sunrise_gameplay_common::game::stacked_listens_for)
        } else {
            None
        };
        let route = host.menus.entry(conn).or_default().hub.id();
        // The block entities behind the container the click writes into.
        let blocks: Vec<_> = host
            .hub
            .guest(conn)
            .and_then(|g| g.menu.as_ref())
            .map(|m| match m.slots {
                Slots::Block(key) => vec![key],
                Slots::Double(first, second) => vec![first, second],
                _ => Vec::new(),
            })
            .unwrap_or_default();
        let prepared = RefCell::new(Some(prepared));
        let outcome = RefCell::new(None);
        if let Some(frozen) = frozen {
            let shared = &prepared;
            let outcome_ref = &outcome;
            let (stacks, slot, primary) = (frozen.clone(), frozen.slot, frozen.primary);
            let picked = self.stacked_pickup(
                route,
                frozen,
                move |game| {
                    let (carried, clicked) =
                        game.server
                            .lan
                            .as_ref()?
                            .hub
                            .click_stacks(conn, slot, &game.world)?;
                    (carried == stacks.carried && clicked == stacks.clicked).then(|| stacks.clone())
                },
                |game, carried, clicked| {
                    game.with_lan_lifted(|game, host| {
                        let mut prepared = prepared.borrow_mut();
                        let Some(prepared) = prepared.as_mut() else {
                            return false;
                        };
                        let rules = ItemRules(
                            game.items(),
                            &game.stations().enchantments,
                            Some(&*game),
                            None,
                            prepared.container_insert_rules().to_vec(),
                        );
                        host.hub.probe_carried_vanilla_override(
                            prepared, slot, primary, carried, clicked, &rules,
                        )
                    })
                    .unwrap_or(false)
                },
                move |game, answer| {
                    // What the click writes belongs to the action: the guest's inventory and
                    // cursor, and the container's block entities.
                    game.journal_guest_click(conn);
                    for key in blocks {
                        game.journal_block_entity(key);
                    }
                    *outcome_ref.borrow_mut() = game.hub_click_run(conn, p, shared, answer);
                },
            );
            if matches!(picked, Pickup::Refused) {
                self.reply_menu_click(conn, ClickReply::Resend(p.container));
                return None;
            }
        } else {
            // Plain hub routing writes the parked guest's inventory and cursor directly.
            // A surrounding transaction must keep that storage before the hub takes it.
            if !self.common.transactions.is_empty() {
                self.journal_parked_player(self.guest_index(conn)?);
            }
            for key in blocks {
                self.journal_block_entity(key);
            }
            *outcome.borrow_mut() = self.hub_click_run(conn, p, &prepared, None);
        }
        let click = outcome.into_inner()?;
        // A veto wrote nothing: the client is told the slots it predicted and the cursor it
        // claimed, which the untouched menu answers.
        self.reply_predicted_menu_click(
            conn,
            p,
            if click.cancelled {
                Vec::new()
            } else {
                click.changed
            },
        );
        Some(click.drops)
    }
    /// Run `f` with the LAN host taken out of `self.lan`, then put it back. `f` is given the whole
    /// game (`self.lan` is `None` while it runs) and the host. The host is restored on every
    /// path, including a panic in `f`, which is then propagated: no borrow of the host outlives
    /// the call and the game is not left without it. `None` when there is no host to lift,
    /// which includes a call made while the host is already lifted.
    pub fn with_lan_lifted<R>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut LanHost) -> R,
    ) -> Option<R> {
        let mut host = self.server.lan.take()?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self, &mut host)));
        debug_assert!(self.server.lan.is_none(), "a lifted LAN host was replaced");
        self.server.lan = Some(host);
        match result {
            Ok(result) => Some(result),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
}

/// The section a packet slot names and its index within that section, as the SDK's
/// `InventoryView::convert_slot` reads a view whose top inventory holds `size` slots.
fn click_section(size: usize, raw: i32) -> (InventorySection, i32) {
    if raw < 0 {
        return (InventorySection::Outside, 0);
    }
    if size == 0 || (raw as usize) < size {
        return (InventorySection::Top, raw);
    }
    let offset = raw as usize - size;
    let slot = match offset {
        0..27 => 9 + offset,
        27..36 => offset - 27,
        _ => offset,
    };
    (InventorySection::Bottom, slot as i32)
}

/// The click type a packet input and button name. `CLONE` is the creative middle click;
/// `CREATIVE` belongs to the creative-slot packet and is never emitted here.
fn click_type(p: &play::ContainerClick, section: InventorySection) -> ClickType {
    match p.input {
        input::PICKUP if section == InventorySection::Outside => {
            if p.button == 0 {
                ClickType::WindowBorderLeft
            } else {
                ClickType::WindowBorderRight
            }
        }
        input::PICKUP => {
            if p.button == 1 {
                ClickType::Right
            } else {
                ClickType::Left
            }
        }
        input::QUICK_MOVE => {
            if p.button == 1 {
                ClickType::ShiftRight
            } else {
                ClickType::ShiftLeft
            }
        }
        input::SWAP => {
            if p.button == 40 {
                ClickType::SwapOffhand
            } else {
                ClickType::NumberKey
            }
        }
        input::CLONE => ClickType::Middle,
        input::THROW => {
            if p.button == 0 {
                ClickType::Drop
            } else {
                ClickType::ControlDrop
            }
        }
        input::QUICK_CRAFT => match p.button & 3 {
            1 => ClickType::Right,
            2 => ClickType::Middle,
            _ => ClickType::Left,
        },
        input::PICKUP_ALL => ClickType::DoubleClick,
        _ => ClickType::Left,
    }
}

/// The action a click would take, from its input and button and the cursor and clicked slot it
/// finds. `limit` is the clicked item's maximum stack size. The engine's result is not read:
/// a veto must precede the click, so `PICKUP_SOME` and `PLACE_SOME` are predicted from the room
/// the stack leaves and the room the slot has.
fn click_action(
    p: &play::ContainerClick,
    section: InventorySection,
    cursor: Option<&ItemStack>,
    clicked: Option<&ItemStack>,
    limit: u32,
) -> InventoryAction {
    let room = clicked.map_or(limit, |stack| limit.saturating_sub(stack.count));
    match p.input {
        input::PICKUP if section == InventorySection::Outside => {
            if p.button == 0 {
                InventoryAction::DropAllCursor
            } else {
                InventoryAction::DropOneCursor
            }
        }
        input::PICKUP => match (p.button, cursor, clicked) {
            (0, None, Some(_)) => InventoryAction::PickupAll,
            (0, Some(cursor), clicked) if clicked.is_none_or(|c| c.item == cursor.item) => {
                if cursor.count <= room {
                    InventoryAction::PlaceAll
                } else {
                    InventoryAction::PlaceSome
                }
            }
            (0, Some(_), Some(_)) => InventoryAction::SwapWithCursor,
            (1, None, Some(_)) => InventoryAction::PickupHalf,
            (1, Some(cursor), clicked) if clicked.is_none_or(|c| c.item == cursor.item) => {
                InventoryAction::PlaceOne
            }
            _ => InventoryAction::Nothing,
        },
        input::QUICK_MOVE => InventoryAction::MoveToOtherInventory,
        input::SWAP if p.button == 40 => InventoryAction::SwapWithCursor,
        input::SWAP if (0..=8).contains(&p.button) => InventoryAction::HotbarSwap,
        input::CLONE => InventoryAction::CloneStack,
        input::THROW if section == InventorySection::Outside => {
            if p.button == 0 {
                InventoryAction::DropOneCursor
            } else {
                InventoryAction::DropAllCursor
            }
        }
        input::THROW => {
            if p.button == 0 {
                InventoryAction::DropOneSlot
            } else {
                InventoryAction::DropAllSlot
            }
        }
        input::PICKUP_ALL => InventoryAction::CollectToCursor,
        _ => InventoryAction::Nothing,
    }
}

/// The inventory a hub menu shows. Only the kinds this route reaches are named; a menu without
/// one reads as a chest of its row count.
fn hub_inventory_kind(registry: &str, slots: Slots, size: usize) -> InventoryKind {
    if slots == Slots::Ender {
        return InventoryKind::EnderChest;
    }
    match registry {
        "minecraft:barrel" => InventoryKind::Barrel,
        "minecraft:shulker_box" => InventoryKind::ShulkerBox,
        "minecraft:hopper" => InventoryKind::Hopper,
        "minecraft:dispenser" | "minecraft:generic_3x3" => InventoryKind::Dispenser,
        "minecraft:dropper" => InventoryKind::Dropper,
        "minecraft:crafter_3x3" => InventoryKind::Crafter,
        _ => InventoryKind::Chest(size.div_ceil(9).clamp(1, 6) as u8),
    }
}

/// The holder an inventory event names for a hub menu: its block, the player's own ender chest,
/// or a blockless mod menu attributed to the engine.
fn hub_inventory_holder(
    world: &WorldId,
    player: PlayerId,
    registry: &str,
    slots: Slots,
) -> InventoryHolder {
    match slots {
        Slots::Ender => InventoryHolder::Player(player),
        Slots::Block(key) | Slots::Double(key, _) => InventoryHolder::Block {
            world: world.clone(),
            pos: SdkBlockPos::new(key.0, key.1, key.2),
        },
        Slots::Native => InventoryHolder::Custom {
            plugin: "sunrise".into(),
            tag: registry.into(),
        },
    }
}

/// The SDK view of an engine stack.
fn sdk_stack(stack: &ItemStack) -> Option<sunrise_plugin_sdk::item::ItemStack> {
    if stack.count == 0 || &*stack.item == "minecraft:air" {
        return None;
    }
    let material = sunrise_plugin_sdk::item::MaterialId::parse(&stack.item).ok()?;
    let amount = u8::try_from(stack.count.min(99)).ok().filter(|a| *a > 0)?;
    sunrise_plugin_sdk::item::ItemStack::new(material, amount).ok()
}

use sunrise_gameplay_common::game::tables::GameItems as _;

use sunrise_gameplay_common::game::transactions::TransactionsGameExt as _;

use sunrise_gameplay_common::game::stacked_on_other::StackedOnOtherGameExt1 as _;

use sunrise_gameplay_common::game::commands_common::CommandsCommonGameExt1 as _;

#[cfg(test)]
mod click_event_tests {
    use super::*;
    use crate::game::native_guest_turn_tests::with_guests;
    use crate::game::server_side::native_level_sound_except_tests::decode_packets;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use sunrise_level::chunk::Chunk;
    use sunrise_level::containers::BlockEntity;
    use sunrise_plugin_sdk::event::EventPriority;
    use sunrise_plugin_sdk::manager::{Plugin, PluginContext};
    use sunrise_plugin_sdk::plugin::PluginMeta;
    use sunrise_plugin_sdk::prelude::SdkResult;
    use sunrise_protocol::packets::play::{Clientbound as C, Serverbound as S};
    use sunrise_sim::lan::{Out, PlayerSender};

    const GUEST: u32 = 12;
    const POS: (i32, i32, i32) = (1, 64, 1);

    #[derive(Default)]
    struct Control {
        seen: Mutex<Vec<String>>,
        veto: AtomicBool,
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
            // `InventoryHolder` is `#[non_exhaustive]`: a new holder kind must stay
            // distinguishable from "no holder" in the assertion text.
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
            ctx.subscribe::<InventoryClickEvent>(EventPriority::Normal, move |event, _server| {
                let stack = |item: &Option<sunrise_plugin_sdk::item::ItemStack>| {
                    item.as_ref().map_or_else(
                        || "-".to_owned(),
                        |s| format!("{}:{}", s.material, s.amount),
                    )
                };
                control.seen.lock().unwrap().push(format!(
                    "{}:{}:{:?}:{:?}:{}:{}:{:?}:{:?}:{}:{}:{:?}:{}",
                    event.player.as_u128(),
                    event.inventory_id.as_u64(),
                    event.inventory_kind,
                    event.clicked_section,
                    event.slot,
                    event.raw_slot,
                    event.click,
                    event.action,
                    stack(&event.current_item),
                    stack(&event.cursor),
                    event.hotbar_button,
                    holder_label(&event.holder),
                ));
                if control.veto.load(Ordering::Relaxed) {
                    event.set_cancelled(true);
                }
            });
            Ok(())
        }
    }

    fn record(game: &mut crate::game::ServerGame<'_>) -> (Arc<Control>, mpsc::Receiver<Out>) {
        let (tx, rx) = mpsc::channel();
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
                meta: PluginMeta::new("click-recorder", "1.0.0")
                    .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                control: Arc::clone(&control),
            }))
            .unwrap();
        game.plugin_boot().unwrap();
        (control, rx)
    }

    fn contents() -> Vec<Option<ItemStack>> {
        let mut items = vec![None; 27];
        items[0] = Some(ItemStack::new("minecraft:stone", 5));
        items
    }

    fn chest(game: &mut crate::game::ServerGame<'_>, items: Vec<Option<ItemStack>>) {
        game.world.chunks.insert(
            (POS.0 >> 4, POS.2 >> 4),
            Arc::new(Chunk::empty(POS.0 >> 4, POS.2 >> 4)),
        );
        let state = game
            .pack
            .assets
            .registry
            .default_state("minecraft:chest")
            .unwrap();
        game.world.set(POS.0, POS.1, POS.2, state).unwrap();
        game.world
            .block_entities
            .insert(POS, BlockEntity::Chest(items));
    }

    fn open_chest(game: &mut crate::game::ServerGame<'_>, items: Vec<Option<ItemStack>>) -> i32 {
        let host = game.server.lan.as_mut().unwrap();
        host.hub.open_container(
            &game.common.world,
            GUEST,
            "minecraft:generic_9x3",
            sunrise_core::nbt::Tag::String("test".into()),
            POS,
            Slots::Block(POS),
            items,
            None,
        );
        host.hub.guests[0].menu.as_ref().unwrap().window
    }

    fn packet(window: i32, slot: i16, button: i8, input: i32) -> play::ContainerClick {
        play::ContainerClick {
            container: window,
            state: 0,
            slot,
            button,
            input,
            changed: Vec::new(),
            carried: None,
        }
    }

    fn slot_stack(game: &crate::game::ServerGame<'_>) -> Option<(String, u32)> {
        game.world
            .block_entities
            .get(&POS)
            .and_then(|entity| entity.slots().first().cloned().flatten())
            .map(|stack| (stack.item.to_string(), stack.count))
    }

    fn carried(game: &crate::game::ServerGame<'_>) -> Option<(String, u32)> {
        game.server.lan.as_ref().unwrap().hub.guests[0]
            .carried
            .as_ref()
            .map(|stack| (stack.item.to_string(), stack.count))
    }

    /// The click packet's state: the one the open left the client with, so a click is not stale.
    fn menu_state(game: &crate::game::ServerGame<'_>) -> i32 {
        game.server.lan.as_ref().unwrap().hub.guests[0]
            .menu
            .as_ref()
            .map_or(0, |menu| menu.state)
    }

    fn fresh_click(
        game: &crate::game::ServerGame<'_>,
        window: i32,
        slot: i16,
        button: i8,
        input: i32,
    ) -> play::ContainerClick {
        play::ContainerClick {
            state: menu_state(game),
            ..packet(window, slot, button, input)
        }
    }

    /// The listener hears the click with its window, kind, holder, slot, stacks, type and action.
    #[test]
    fn a_hub_click_reaches_the_listener_with_its_slot_and_stacks() {
        with_guests(|game| {
            let (control, rx) = record(game);
            chest(game, contents());
            let window = open_chest(game, contents());
            decode_packets(&rx);
            game.lan_guest_packet(GUEST, S::ContainerClick(fresh_click(game, window, 0, 0, 0)));
            assert_eq!(
                control.seen.lock().unwrap().clone(),
                vec![format!(
                    "12:{window}:Chest(3):Some(Top):0:0:Left:PickupAll:minecraft:stone:5:-:None:\
                     block:minecraft:overworld:1:64:1"
                )]
            );
        });
    }

    /// A veto writes nothing, keeps the cursor, and the client is sent the stack it predicted
    /// away.
    #[test]
    fn a_veto_leaves_the_slot_and_tells_the_client_the_old_stack() {
        with_guests(|game| {
            let (control, rx) = record(game);
            control.veto.store(true, Ordering::Relaxed);
            chest(game, contents());
            let window = open_chest(game, contents());
            decode_packets(&rx);
            let mut click = fresh_click(game, window, 0, 0, 0);
            click.changed = vec![(0, None)];
            game.lan_guest_packet(GUEST, S::ContainerClick(click));
            assert_eq!(control.seen.lock().unwrap().len(), 1, "the click was heard");
            assert_eq!(
                slot_stack(game),
                Some(("minecraft:stone".to_owned(), 5)),
                "the slot kept its stack"
            );
            assert_eq!(carried(game), None, "the cursor stayed empty");
            let corrected = decode_packets(&rx)
                .into_iter()
                .find_map(|packet| match packet {
                    C::ContainerSetSlot(set) if set.container == window && set.slot == 0 => {
                        set.item
                    }
                    _ => None,
                });
            assert_eq!(
                corrected.map(|stack| stack.count),
                Some(5),
                "the client is sent the old stack back"
            );
        });
    }

    /// With no veto the click applies: the slot gives its stack to the cursor.
    #[test]
    fn an_allowed_click_applies() {
        with_guests(|game| {
            let (control, _rx) = record(game);
            chest(game, contents());
            let window = open_chest(game, contents());
            game.lan_guest_packet(GUEST, S::ContainerClick(fresh_click(game, window, 0, 0, 0)));
            assert_eq!(control.seen.lock().unwrap().len(), 1, "the click was heard");
            assert_eq!(slot_stack(game), None, "the slot gave up its stack");
            assert_eq!(
                carried(game),
                Some(("minecraft:stone".to_owned(), 5)),
                "the cursor took it"
            );
        });
    }

    /// The documented table: every input and button this route can carry, with the action the
    /// stacks it finds make it.
    #[test]
    fn the_mapping_table_names_each_click_and_action() {
        use sunrise_plugin_sdk::inventory::{ClickType as T, InventoryAction as A};
        let (top, outside) = (InventorySection::Top, InventorySection::Outside);
        let stone = |count| ItemStack::new("minecraft:stone", count);
        let dirt = ItemStack::new("minecraft:dirt", 1);
        let at = |slot, button, input| packet(1, slot, button, input);

        assert_eq!(click_type(&at(0, 0, 0), top), T::Left);
        assert_eq!(click_type(&at(0, 1, 0), top), T::Right);
        assert_eq!(click_type(&at(-999, 0, 0), outside), T::WindowBorderLeft);
        assert_eq!(click_type(&at(-999, 1, 0), outside), T::WindowBorderRight);
        assert_eq!(click_type(&at(0, 0, 1), top), T::ShiftLeft);
        assert_eq!(click_type(&at(0, 1, 1), top), T::ShiftRight);
        assert_eq!(click_type(&at(0, 3, 2), top), T::NumberKey);
        assert_eq!(click_type(&at(0, 40, 2), top), T::SwapOffhand);
        assert_eq!(click_type(&at(0, 0, 3), top), T::Middle);
        assert_eq!(click_type(&at(0, 0, 4), top), T::Drop);
        assert_eq!(click_type(&at(0, 1, 4), top), T::ControlDrop);
        assert_eq!(click_type(&at(0, 0, 5), top), T::Left);
        assert_eq!(click_type(&at(0, 1, 5), top), T::Right);
        assert_eq!(click_type(&at(0, 2, 5), top), T::Middle);
        assert_eq!(click_type(&at(0, 0, 6), top), T::DoubleClick);

        assert_eq!(
            click_action(&at(0, 0, 0), top, None, Some(&stone(5)), 64),
            A::PickupAll
        );
        assert_eq!(
            click_action(&at(0, 1, 0), top, None, Some(&stone(5)), 64),
            A::PickupHalf
        );
        assert_eq!(
            click_action(&at(0, 0, 0), top, Some(&stone(5)), None, 64),
            A::PlaceAll
        );
        assert_eq!(
            click_action(&at(0, 0, 0), top, Some(&stone(40)), Some(&stone(32)), 64),
            A::PlaceSome
        );
        assert_eq!(
            click_action(&at(0, 1, 0), top, Some(&stone(5)), None, 64),
            A::PlaceOne
        );
        assert_eq!(
            click_action(&at(0, 0, 0), top, Some(&stone(1)), Some(&dirt), 64),
            A::SwapWithCursor
        );
        assert_eq!(
            click_action(&at(0, 0, 1), top, None, Some(&stone(5)), 64),
            A::MoveToOtherInventory
        );
        assert_eq!(
            click_action(&at(0, 3, 2), top, None, Some(&stone(5)), 64),
            A::HotbarSwap
        );
        assert_eq!(
            click_action(&at(0, 40, 2), top, None, Some(&stone(5)), 64),
            A::SwapWithCursor
        );
        assert_eq!(
            click_action(&at(0, 0, 3), top, None, Some(&stone(5)), 64),
            A::CloneStack
        );
        assert_eq!(
            click_action(&at(0, 0, 4), top, None, Some(&stone(5)), 64),
            A::DropOneSlot
        );
        assert_eq!(
            click_action(&at(0, 1, 4), top, None, Some(&stone(5)), 64),
            A::DropAllSlot
        );
        assert_eq!(
            click_action(&at(-999, 0, 0), outside, Some(&stone(5)), None, 64),
            A::DropAllCursor
        );
        assert_eq!(
            click_action(&at(-999, 1, 0), outside, Some(&stone(5)), None, 64),
            A::DropOneCursor
        );
        assert_eq!(
            click_action(&at(0, 0, 6), top, None, Some(&stone(5)), 64),
            A::CollectToCursor
        );
        assert_eq!(
            click_action(&at(0, 0, 5), top, None, Some(&stone(5)), 64),
            A::Nothing
        );
        assert_eq!(
            click_action(&at(0, 9, 2), top, None, Some(&stone(5)), 64),
            A::Nothing
        );
    }
}
