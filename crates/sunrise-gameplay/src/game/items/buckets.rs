//! A bucket's aim and target: `getPlayerPOVHitResult(..., SOURCE_ONLY)` for an empty bucket (the block outline or a source fluid, whichever is nearer) and `BucketItem.use`'s place position.
use super::*;

#[cfg(test)]
#[path = "tests/bucket_hook_moment_tests.rs"]
mod bucket_hook_moment_tests;

impl crate::game::ServerGame<'_> {
    /// A plugin hears a filled bucket's pour before any fluid is written; true when it vetoes.
    pub(in crate::game) fn bucket_empty_event(
        &mut self,
        stack: &ItemStack,
        target: [i32; 3],
        hit: &Hit,
    ) -> bool {
        if !self
            .plugin_host
            .event_listeners::<sunrise_plugin_sdk::events::player::PlayerBucketEmptyEvent>()
        {
            return false;
        }
        let Ok(bucket) = sdk_stack(stack) else {
            return false;
        };
        let item_stack = (!self.common.creative)
            .then(|| {
                sunrise_plugin_sdk::item::ItemStack::new(
                    sunrise_plugin_sdk::item::MaterialId::vanilla("bucket"),
                    1,
                )
                .ok()
            })
            .flatten();
        let mut event = sunrise_plugin_sdk::events::player::PlayerBucketEmptyEvent {
            player: sunrise_plugin_sdk::identity::PlayerId::new(self.own_uuid()),
            world: self.plugin_world_id(),
            block: sunrise_plugin_sdk::spatial::BlockPos::new(target[0], target[1], target[2]),
            block_face: sdk_face(hit.face),
            bucket,
            item_stack,
            hand: sunrise_plugin_sdk::entity::EquipmentSlot::Hand,
            cancelled: false,
        };
        self.plugin_dispatch(&mut event);
        event.cancelled
    }

    /// A plugin hears an empty bucket's fill before the fluid is taken; true when it vetoes.
    pub(in crate::game) fn bucket_fill_event(&mut self, stack: &ItemStack, hit: &Hit) -> bool {
        if !self
            .plugin_host
            .event_listeners::<sunrise_plugin_sdk::events::player::PlayerBucketFillEvent>()
        {
            return false;
        }
        let Ok(bucket) = sdk_stack(stack) else {
            return false;
        };
        let mut event = sunrise_plugin_sdk::events::player::PlayerBucketFillEvent {
            player: sunrise_plugin_sdk::identity::PlayerId::new(self.own_uuid()),
            world: self.plugin_world_id(),
            block: sunrise_plugin_sdk::spatial::BlockPos::new(hit.pos[0], hit.pos[1], hit.pos[2]),
            block_face: sdk_face(hit.face),
            bucket,
            // The filled item depends on the block's fluid, which the fill itself reads.
            item_stack: None,
            hand: sunrise_plugin_sdk::entity::EquipmentSlot::Hand,
            cancelled: false,
        };
        self.plugin_dispatch(&mut event);
        event.cancelled
    }

    /// The tail of `BucketItem.use` once `emptyContents` succeeded, after the
    /// criteria: `player.awardStat(Stats.ITEM_USED.get(this))`, then
    /// `ItemUtils.createFilledResult(itemStack, player,
    /// getEmptySuccessItem(itemStack, player))` — a survival bucket becomes an
    /// empty one, a creative one stays.
    pub(in crate::game::server_side) fn bucket_emptied(&mut self, item: &str) {
        self.award_stat("used", item, 1);
        if !self.common.creative {
            *self.common.held_mut() = Some(ItemStack::new("minecraft:bucket", 1));
        }
    }

    pub(in crate::game) fn server_bucket_liquid_user_entity_id(&self) -> Option<u32> {
        self.server
            .lan_acting_entity
            .or_else(|| self.common.player.as_ref().map(|p| p.entity_id as u32))
    }

    pub(in crate::game) fn server_item_pick(&self) -> Option<Hit> {
        self.item_pick()
    }

    /// `BucketItem.use`'s guard before it touches the world: `level.mayInteract`,
    /// which on a dedicated server refuses a non-operator inside the spawn
    /// protection radius (at the block the bucket's own ray met), then
    /// `player.mayUseItemAt` (adventure mode's `can_place_on`).
    pub(in crate::game::server_side) fn bucket_use_refused(&self, pos: [i32; 3]) -> bool {
        self.server
            .lan_acting_spawn_protection
            .is_some_and(|radius| {
                self.common
                    .spawn_protects(radius, self.common.dim.id(), pos)
            })
            || (!self.may_build() && !self.can_place_on_in_adventure(pos))
    }
}

use sunrise_gameplay_common::game::game_mode_common::GameModeCommonGameExt1 as _;

/// The SDK view of an engine stack.
fn sdk_stack(
    stack: &ItemStack,
) -> sunrise_plugin_sdk::prelude::SdkResult<sunrise_plugin_sdk::item::ItemStack> {
    let material = sunrise_plugin_sdk::item::MaterialId::parse(&stack.item)?;
    sunrise_plugin_sdk::item::ItemStack::new(
        material,
        u8::try_from(stack.count.min(99)).unwrap_or(1),
    )
}

/// The SDK face of an engine hit face.
fn sdk_face(face: [i32; 3]) -> sunrise_plugin_sdk::block_data::BlockFace {
    match face {
        [0, -1, 0] => sunrise_plugin_sdk::block_data::BlockFace::Down,
        [0, 1, 0] => sunrise_plugin_sdk::block_data::BlockFace::Up,
        [0, 0, -1] => sunrise_plugin_sdk::block_data::BlockFace::North,
        [0, 0, 1] => sunrise_plugin_sdk::block_data::BlockFace::South,
        [-1, 0, 0] => sunrise_plugin_sdk::block_data::BlockFace::West,
        _ => sunrise_plugin_sdk::block_data::BlockFace::East,
    }
}

use sunrise_gameplay_common::game::player_identity::PlayerIdentityGameExt1 as _;
