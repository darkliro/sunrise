use super::*;
use crate::mobs::world::with_test_world;

/// #2920: a saddled horse ridden forward, ticked on the server; with
/// `client` its rider's client moves it (`travelRidden` without
/// `canSimulateMovement`): it only turns to the rider's look and stops.
fn ridden(client: bool) -> Option<Mob> {
    let mut out = None;
    with_test_world(&[], |w, types| {
        let kind = std::sync::Arc::new(types.types["minecraft:horse"].clone());
        let mut m = Mob::new(1, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
        m.set_saddle(Some(crate::items::ItemStack::new("minecraft:saddle", 1)));
        m.persistent = true;
        m.rider = Some(super::super::equine::Rider {
            forward: 1.0,
            yaw: 90.0,
            client,
            ..Default::default()
        });
        let (mut test_level, mut events) = (crate::health::TestLevel::new(0), Vec::new());
        let level = &mut test_level.level();
        for _ in 0..5 {
            tick(&mut m, w, level, &mut events);
        }
        out = Some(m);
    });
    out
}

#[test]
#[ignore = "daily"]
fn the_server_leaves_a_horse_to_its_riders_client() {
    let Some(moved) = ridden(false) else {
        return;
    };
    // The host's own ride: the horse walks west and falls through the air.
    assert!(moved.core.position.x < 0.4, "{:?}", moved.core.position);
    assert!(moved.core.position.y < 64.0, "{:?}", moved.core.position);
    let held = ridden(true).unwrap();
    assert_eq!(held.core.position, Vec3::new(0.5, 64.0, 0.5));
    assert_eq!(held.core.velocity, Vec3::ZERO);
    assert_eq!(held.yaw, 90.0, "tickRidden still turns it");
}
