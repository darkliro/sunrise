use super::*;
use std::sync::Arc;

#[test]
#[ignore = "daily"]
fn flight_effects_reset_accumulated_fall_distance_even_without_ai() {
    let root = std::path::PathBuf::from(std::env::var_os("SUNRISE_TEST_RESOURCES").unwrap());
    let ran = crate::mobs::world::with_resource_test_world(
        &root,
        &[],
        true,
        true,
        |world, _| {
            world
                .chunks
                .insert((0, 0), Arc::new(crate::chunk::Chunk::empty(0, 0)));
        },
        |world, types| {
            let mut failures = Vec::new();
            let mut rows = Vec::new();
            for effect in [
                None,
                Some("minecraft:levitation"),
                Some("minecraft:slow_falling"),
            ] {
                for no_ai in [false, true] {
                    for velocity_y in [0.0, 0.2, -0.2] {
                        let kind = Arc::new(types.types["minecraft:cow"].clone());
                        let mut mob = Mob::new(1, kind, Vec3::new(2.5, 64.0, 2.5), 0.0);
                        mob.no_ai = no_ai;
                        mob.no_gravity = true;
                        mob.persistent = true;
                        mob.fall_distance = 12.0;
                        mob.core.velocity.y = velocity_y;
                        if let Some(effect) = effect {
                            mob.add_effect(effect, 100, 0);
                        }
                        let mut test_level = crate::health::TestLevel::new(0);
                        assert!(tick(
                            &mut mob,
                            world,
                            &mut test_level.level(),
                            &mut Vec::new()
                        ));
                        // The pinned Java aiStep resets before travel. A
                        // downward move then adds 0.2F of NEW fall distance;
                        // NoAI skips movement but must still erase the old fall.
                        let expected = match (effect.is_some(), no_ai, velocity_y < 0.0) {
                            (false, false, true) => 12.200000002980232,
                            (true, false, true) => 0.20000000298023224,
                            (false, _, _) => 12.0,
                            (true, _, _) => 0.0,
                        };
                        let name = effect.unwrap_or("none").trim_start_matches("minecraft:");
                        rows.push(format!(
                            "{name} {no_ai} {:016x} {:016x}",
                            velocity_y.to_bits(),
                            mob.fall_distance.to_bits()
                        ));
                        if mob.fall_distance != expected {
                            failures.push((effect, no_ai, velocity_y, mob.fall_distance));
                        }
                    }
                }
            }
            if let Some(path) = std::env::var_os("SUNRISE_MOB_FALL_RESET_OUTPUT") {
                std::fs::write(path, rows.join("\n") + "\n").unwrap();
            }
            assert!(failures.is_empty(), "fall distance differs: {failures:?}");
        },
    );
    assert!(ran, "prepared resources must run the integration fixture");
}
