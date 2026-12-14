//! A container's contents survive a save and a fresh decode.
//!
//! One drill: put known stacks into a chest, save every loaded level with `save_all_levels(true)`,
//! then decode the written region through a brand-new `SaveDir` and compare the slot contents. It
//! proves the save path, not the write path (the open/click drills cover that), and makes no
//! CoreProtect row claim: those rows live in SQLite and the milestone suite already reopens them.
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use sunrise_assets::resource_source::ResourceRoot;
use sunrise_game_data::lang::{self, Language};
use sunrise_gameplay_common::game::{
    Options, PackResources, Resources,
    execution_role::ExecutionRole,
    machine_containers::{Kind, View},
    resource_load::{Progress, with_skip_facts_memo},
    test_fixtures::{
        acquire_in_process_load_permit, fixture_root, offline_profiles, resolve_parts, tempfile,
    },
};
use sunrise_items::items::ItemStack;
use sunrise_level::chunk::Chunk;
use sunrise_level::containers::BlockEntity;
use sunrise_level::sim_settings::SimSettings;
use sunrise_sim::save::{LevelShape, SaveDir};

use crate::game::ServerGame;
use crate::game::server_side::resource_load_server::load_resources_for_role;

const CHEST: [i32; 3] = [3, 64, 5];
const CHEST_SLOTS: usize = 27;

fn fixture_resources(root: &Path, role: ExecutionRole) -> (Arc<Resources>, PackResources) {
    mod_platform::__private::test_platform::install();
    let _permit = acquire_in_process_load_permit();
    let _language = lang::isolate_publication(Language::of("en_us", []));
    with_skip_facts_memo(|| {
        load_resources_for_role(
            ResourceRoot::directory(root.to_path_buf()),
            Vec::new(),
            root,
            role.into(),
            1,
            Instant::now(),
            &Default::default(),
            &Progress::new(),
            true,
        )
    })
    .expect("the fixture's server resources load")
}

/// A server-role game over a private save folder, with the origin column resident.
fn with_fixture(test: impl FnOnce(&mut ServerGame<'_>)) {
    let root = fixture_root();
    let _data_map_publication = sunrise_sim::data_map_net::isolate_server_publication();
    mod_platform::__private::test_platform::install();
    sunrise_gameplay_common::game::test_fixtures::prepare_game_boot(
        &root,
        mod_api::testing::engine_platform::register_game_keys,
    );
    let saves = tempfile::tempdir().expect("a private save folder");
    let role = ExecutionRole::IntegratedServer;
    let _language = lang::isolate_publication(Language::of("en_us", []));
    let (resources, pack) = fixture_resources(&root, role);
    let mut options = Options::parse(std::iter::empty())
        .expect("the default options parse")
        .expect("the default options are a game");
    options.resources = root.clone();
    options.execution_role = role;
    options.game_dir = Some(saves.path().to_path_buf());
    let mut game = ServerGame::new(
        &resources,
        pack,
        options,
        SimSettings::default(),
        None,
        offline_profiles,
    )
    .expect("the fixture game starts");
    game.reset_entity_residency();
    game.native_lifecycle.begin_open(role.native_authority());
    resolve_parts(&game).expect("the fixture's content parts resolve");
    game.install_root_registry_snapshots();
    game.server.save.0 = Arc::new(SaveDir::new(
        saves.path().to_path_buf(),
        LevelShape::OVERWORLD,
        Some(Default::default()),
    ));
    game.refresh_attachment_codec_context();

    let mut column = Chunk::empty(0, 0);
    column.lit = true;
    game.common.world.chunks.insert((0, 0), Arc::new(column));

    test(&mut game);
}

#[test]
#[ignore = "daily"]
fn container_contents_survive_save_and_a_fresh_decode() {
    with_fixture(|game| {
        let registry = game.common.pack.assets.registry;
        let chest = registry
            .default_state("minecraft:chest")
            .expect("minecraft:chest has a default state");
        game.common
            .world
            .set(CHEST[0], CHEST[1], CHEST[2], chest)
            .expect("the chest block is set");
        game.common.world.block_entities.insert(
            (CHEST[0], CHEST[1], CHEST[2]),
            BlockEntity::Chest(vec![None; CHEST_SLOTS]),
        );

        let sword = ItemStack {
            item: "minecraft:diamond_sword".into(),
            count: 1,
            damage: 7,
            extra: None,
        };
        let logs = ItemStack {
            item: "minecraft:oak_log".into(),
            count: 32,
            damage: 0,
            extra: None,
        };
        let view = View {
            first: ((CHEST[0], CHEST[1], CHEST[2]), CHEST_SLOTS),
            second: None,
            kind: Kind::Generic,
            container: None,
        };
        *game.slot_mut_at(&view, 0).expect("chest slot 0") = Some(sword.clone());
        *game.slot_mut_at(&view, 13).expect("chest slot 13") = Some(logs.clone());
        game.common.world.modified.insert((0, 0));

        let root = game.server.save.0.root.clone();
        let shape = game.server.save.0.shape;
        game.save_all_levels(true).expect("the level save flushes");

        // A brand-new SaveDir has no in-memory chunk or pending write from the save above.
        let reopened = SaveDir::new(root, shape, Some(game.res.shared_items()));
        let saved = reopened
            .load(0, 0, registry, game.res.biomes())
            .expect("the saved chunk decodes through a fresh SaveDir");
        let block = saved.block(CHEST[0], CHEST[1], CHEST[2]);
        assert_eq!(
            registry.state(block).map(|state| state.name.as_str()),
            Some("minecraft:chest"),
            "the chest block itself is in the freshly decoded column"
        );

        let entity = saved
            .block_entities
            .iter()
            .find_map(|(pos, entity)| (*pos == (CHEST[0], CHEST[1], CHEST[2])).then_some(entity))
            .expect("the chest block entity is in the freshly decoded column");
        let BlockEntity::Chest(slots) = entity else {
            panic!("the saved block entity is not a chest: {entity:?}");
        };
        assert_eq!(slots.len(), CHEST_SLOTS, "the chest keeps its 27 slots");
        assert_eq!(
            slots[0],
            Some(sword),
            "slot 0 keeps its item, count and damage"
        );
        assert_eq!(slots[1], None, "an untouched slot stays empty");
        assert_eq!(slots[13], Some(logs), "slot 13 keeps its item and count");
        assert_eq!(
            slots.iter().filter(|slot| slot.is_some()).count(),
            2,
            "no stack was duplicated or invented by the round trip"
        );
    });
}
