use super::*;

/// `Mob.serverAiStep`, which `ai_step` calls for a living mob that isn't immobile. With
/// `pause_movement`, it pauses on goal movement, live breeding birth, or a bee's own hurt
/// (`Break`), and the rest of the step resumes later without coming back through here. A native
/// mod takes the step here through `[[native.mixin]]`, where a Java mod's mixin on `serverAiStep`
/// skips it for a tick (#4678): a cancelling `HEAD` makes it return `Continue(())`, and `ai_step`
/// goes on as after the step.
#[sunrise_mod_api_macros::replaceable]
pub(crate) fn server_ai_step(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    pause_movement: bool,
) -> ControlFlow<AiPause> {
    // The staged build's head check: when a native row's copy of this function is
    // installed, the copy runs instead of this body. A test installs its copy here.
    #[cfg(test)]
    if let Some(copy) = server_ai_slot::installed() {
        return copy(m, w, level, events, pause_movement);
    }
    // A Java `int`: past `i32::MAX` it wraps, as there.
    m.ai.no_action_time = m.ai.no_action_time.wrapping_add(1);
    // The start of the piglin's, brute's and hoglin's `Brain.tick`: memories that
    // run out, then the sensors, before the goals that stand in for its behaviours.
    if matches!(
        m.species(),
        Species::Piglin | Species::PiglinBrute | Species::Hoglin
    ) {
        super::piglin::brain_start(m, w, events);
    }
    // The piglin brain's `StartCelebratingIfTargetDead`, before the target goals
    // drop the dead target.
    if m.species() == Species::Piglin {
        super::piglin::celebrate(m, w);
    }
    // A happy ghast set up for its age (ageBoundaryReached runs at once).
    if m.species() == Species::HappyGhast {
        super::happy_ghast::ensure_setup(m, Some(w));
    }
    // A saddled mount follows its rider instead of its goals.
    if super::equine::controlled(m) {
        super::equine::ridden_step(m, w.loop_context);
        return ControlFlow::Continue(());
    }
    super::riders::drive(m, w);
    let tick_count = i64::from(m.age);
    let id_based = tick_count + i64::from(m.core.id);
    let pause_birth = pause_movement && w.asks_live_birth(m.species());
    {
        let BorrowedGoalSelectors {
            mob,
            targets,
            goals,
        } = &mut BorrowedGoalSelectors::new(m);
        let mut cx = Cx { w, level, events };
        let force = !(id_based % 2 != 0 && tick_count > 1);
        // Native mods can install BreathAir in either selector, not just on dolphins.
        for (selector, phase, breed) in [
            (targets, SelectorPhase::Targets, false),
            (goals, SelectorPhase::Goals, pause_birth),
        ] {
            if pause_movement {
                if let Some(paused) = selector.tick_until_pause(mob, &mut cx, force, breed) {
                    return ControlFlow::Break(goal_pause_to_ai(phase, paused));
                }
            } else if force {
                selector.tick(mob, &mut cx);
            } else {
                selector.tick_running(mob, &mut cx, false);
            }
        }
    }
    finish_server_ai_step_from(m, w, level, events, None, pause_movement, pause_birth)
}

pub(crate) fn finish_server_ai_step_from(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    stage: Option<BrainStage>,
    pause_owner: bool,
    pause_birth: bool,
) -> ControlFlow<AiPause> {
    // A creaking looked at stands still: its navigation, move, look and jump
    // controls wait (CreakingPathNavigation and the Creaking*Control).
    let frozen = super::creaking::is_creaking(m) && !super::creaking::can_move(m);
    let animal_brain_active = m.species() == Species::Sniffer
        || m.species() == Species::HappyGhast && m.is_baby()
        || m.species() == Species::CopperGolem
        || m.species() == Species::Axolotl
        || m.species() == Species::Tadpole;
    if stage.is_none() {
        // The bee's navigation waits while it pollinates.
        if !frozen && !super::bee::pollinating(m) {
            m.nav_tick(w);
        }
        if pause_owner {
            if super::monster_brain::has_brain(m.species()) {
                super::monster_brain::ensure_brain(m);
            }
            if m.species() == Species::Villager {
                super::villager_brain::ensure_brain(m, w.game_time, w.day_time);
            }
            if animal_brain_active {
                super::animal_brain::ensure_brain(m);
            }
            if m.staged_parts.pending_behaviors.is_some() {
                return ControlFlow::Break(AiPause::RegisterBehaviors(BrainStage::BeforeBrain));
            }
        }
    }
    if !matches!(stage, Some(BrainStage::AfterVillagerBrain)) {
        if super::monster_brain::has_brain(m.species()) {
            // Breeze/Creaking.customServerAiStep: the brain, then updateActivity.
            super::monster_brain::tick(m, w, level, events);
        }
        if m.species() == Species::Villager {
            // Villager.customServerAiStep: the brain, then the raid sound roll.
            super::villager::tick_brain(m, w, level, events);
            if pause_owner && m.staged_parts.pending_behaviors.is_some() {
                return ControlFlow::Break(AiPause::RegisterBehaviors(
                    BrainStage::AfterVillagerBrain,
                ));
            }
        }
    }
    if m.species() == Species::Villager {
        if let Some(player) = super::villager::ext_mut(m).last_traded_player.take() {
            events.push(MobEvent::VillagerTrade {
                mob: m.core.id,
                player,
            });
        }
        let _ = m.random.next_int_bound(100);
    }
    // The Warden's and the animals' brains tick here, once per step (#6469, #6470): a staged
    // resume after the villager's brain is a villager's, so it never reaches them twice.
    if m.species() == Species::Warden {
        // Warden.customServerAiStep: the brain and its bookkeeping.
        super::warden::server_ai_step(m, w, level, events);
    }
    // Sniffer and HappyGhast.customServerAiStep: the brain (a happy ghast's
    // only while it is a ghastling), then updateActivity.
    if animal_brain_active
        && let Some((event, resume)) =
            super::animal_brain::tick_until_birth(m, w, level, events, pause_birth)
    {
        return ControlFlow::Break(AiPause::Breed(event, BreedingPhase::Brain(resume)));
    }
    server_ai_controls(m, w, level, events, frozen)
}

pub(crate) fn server_ai_controls(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    frozen: bool,
) -> ControlFlow<AiPause> {
    if m.species() == Species::Bee {
        return bee_server_ai_step(m, w, level, events, super::bee::ServerAiStage::Start)
            .map_break(AiPause::BeeDamage);
    }
    custom_server_ai_step(m, &mut Cx { w, level, events });
    tick_ai_controls(m, w, events, frozen);
    ControlFlow::Continue(())
}

/// A bee rejoins `Mob.serverAiStep` at the controls only after its own step is done.
pub(crate) fn bee_server_ai_step(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    stage: super::bee::ServerAiStage,
) -> ControlFlow<super::bee::ServerAiStage> {
    super::bee::server_ai_step(m, w, level, stage)?;
    tick_ai_controls(m, w, events, false);
    ControlFlow::Continue(())
}

pub(crate) fn tick_ai_controls(
    m: &mut Mob,
    w: &MobWorld,
    events: &mut Vec<MobEvent>,
    frozen: bool,
) {
    if frozen {
        m.ai.jumping = false;
        return;
    }
    if !super::axolotl::is_playing_dead(m) {
        m.move_control_tick(w, events);
        // BeeLookControl: still while angry.
        if !(m.species() == Species::Bee && super::bee::angry(m, w)) {
            m.look_control_tick();
        }
    }
    m.jump_control_tick();
}

/// `Armadillo.pickNextScuteDropTime`: 5 to 10 minutes.
pub(crate) fn next_scute_time(m: &mut Mob) -> i32 {
    m.random.next_int_bound(20 * 60 * 5).unwrap_or(0) + 20 * 60 * 5
}

/// `Armadillo.customServerAiStep`: the scute timer keeps counting down and is
/// only reset once `shouldDropLoot` (not a baby, `mob_drops` on) lets it shed.
pub(crate) fn armadillo_server_ai_step(m: &mut Mob, mob_drops: bool, events: &mut Vec<MobEvent>) {
    if !m.alive() {
        return;
    }
    m.extra.egg_time -= 1;
    if m.extra.egg_time <= 0 && !m.is_baby() && mob_drops {
        let pitch = (m.random.next_float() - m.random.next_float()) * 0.2 + 1.0;
        events.push(MobEvent::ShedScute {
            mob: m.core.id,
            at: [m.core.position.x, m.core.position.y, m.core.position.z],
            pitch,
        });
        m.extra.egg_time = next_scute_time(m);
    }
}

pub(crate) fn custom_server_ai_step(m: &mut Mob, cx: &mut Cx) {
    match m.species() {
        Species::Rabbit => {
            let target = m.target_info(cx.w).map(|t| t.position);
            super::rabbit::server_ai_step(m, target)
        }
        Species::Cat | Species::Ocelot => super::tame::feline_server_ai_step(m),
        // Armadillo.customServerAiStep: the brain and its activity, then the scute.
        Species::Armadillo => {
            super::armadillo::server_ai_step(m, cx);
            armadillo_server_ai_step(m, cx.w.mob_drops, cx.events);
        }
        Species::Sheep => {}
        Species::Zombie
        | Species::Husk
        | Species::Drowned
        | Species::ZombieVillager
        | Species::Skeleton
        | Species::Stray
        | Species::Bogged
        | Species::Parched
        | Species::WitherSkeleton
        | Species::ZombifiedPiglin => undead::custom_server_ai_step(m, cx),
        Species::Vindicator => super::illager::vindicator_server_ai_step(m),
        Species::Enderman => super::enderman::custom_server_ai_step(m, cx),
        Species::Blaze => super::nether::blaze_server_ai_step(m, cx),
        Species::ElderGuardian => super::guardian::elder_server_ai_step(m, cx),
        Species::Wither if m.alive() => super::wither::custom_server_ai_step(m, cx.w, cx.events),
        // SpellcasterIllager.customServerAiStep.
        Species::Evoker | Species::Illusioner if m.extra.counter > 0 => m.extra.counter -= 1,
        Species::Bat => super::bat::server_ai_step(m, cx.w, cx.events),
        Species::Frog => super::frog::server_ai_step(m, cx.w),
        // Hoglin, Piglin and PiglinBrute.customServerAiStep: the brain, then updateActivity,
        // then (AbstractPiglin.customServerAiStep for both piglins) the zombification.
        Species::Piglin | Species::Hoglin => {
            super::piglin::brain_tick(m, cx.w, cx.level.random(), cx.events);
            super::piglin::brain_step(m, cx);
            super::piglin::zombification_tick(m, cx.w, cx.events);
        }
        Species::PiglinBrute => {
            super::piglin::brain_tick(m, cx.w, cx.level.random(), cx.events);
            super::piglin::zombification_tick(m, cx.w, cx.events);
        }
        Species::Zoglin => super::piglin::zoglin_step(m, cx),
        _ => {}
    }
}

pub(crate) fn species_ai_step(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
) -> AiStage {
    if family(m.species()) == Family::Aquatic && aquatic::ai_step(m, w, level, events) {
        return AiStage::DolphinHop;
    }
    match m.species() {
        Species::Enderman => super::enderman::ai_step(m, w, events),
        // Endermite.aiStep: `counter` is the life; an endermite not required
        // to persist is discarded at 2400.
        Species::Endermite => super::hostile::endermite_lifetime(m),
        Species::Wolf => super::tame::ai_step(m, w, events),
        Species::Cat => super::tame::cat_ai_step(m, w, events),
        Species::IronGolem => super::golem::iron_ai_step(m, w),
        Species::Piglin | Species::PiglinBrute | Species::Hoglin => super::piglin::ai_step(m),
        Species::Zoglin if m.extra.anim_ticks > 0 => m.extra.anim_ticks -= 1,
        s if super::equine::is_equine(s) => super::equine::ai_step(m, w, events),
        Species::Phantom => super::phantom::flap_sound(m, events),
        Species::Warden => super::warden::ai_step(m, events),
        Species::Guardian | Species::ElderGuardian => super::guardian::ai_step(m, w, events),
        Species::Vex => super::vex::ai_step(m, w, level),
        Species::Ravager => super::ravager::ai_step(m, w, events),
        Species::Wither => super::wither::ai_step(m, w, level.random(), events),
        Species::Allay => super::allay::ai_step(m, w),
        Species::Bee => super::bee::ai_step(m, w),
        Species::PolarBear => super::polar_bear::ai_step(m, w),
        Species::Breeze => super::breeze::ai_step(m),
        Species::Sniffer => super::sniffer::ai_step(m, events),
        Species::HappyGhast => super::happy_ghast::ai_step(m, w),
        Species::Villager => super::villager::ai_step(m, w),
        Species::WanderingTrader => {
            super::villager::ai_step(m, w);
            super::trader::ai_step(m, w);
        }
        Species::Shulker => {
            super::shulker::tick(m, w, events);
            super::shulker::ai_step(m, w, level.random(), events);
        }
        Species::SnowGolem => super::golem::snow_ai_step(m, w, events),
        Species::CopperGolem => super::copper_golem::ai_step(m, w, events),
        Species::Slime | Species::MagmaCube => super::cube::ai_step(m, w, events),
        Species::SulfurCube => {
            super::cube::ai_step(m, w, events);
            super::sulfur_cube::ai_step(m, w, events);
        }
        Species::Nautilus | Species::ZombieNautilus => {
            super::nautilus::ai_step(m, w, level.random(), events)
        }
        Species::Chicken => farm::chicken_ai_step(m, w, events),
        Species::Parrot => super::parrot::calculate_flapping(m),
        Species::Armadillo => super::armadillo::tick(m),
        Species::Frog => super::frog::tick(m),
        Species::Goat => super::goat::tick(m),
        Species::Fox => super::fox::finish_ai_step(m, w, events),
        Species::Turtle => super::turtle::ai_step(m, w, events),
        Species::Sheep if m.extra.anim_ticks > 0 => {
            m.extra.anim_ticks -= 1;
        }
        _ => {}
    }
    AiStage::Finish
}

/// `Entity.checkDespawn` alone, for a mob outside the entity-ticking
/// chunks. Returns false when the mob is gone.
pub fn despawn_check(m: &mut Mob, w: &MobWorld) -> bool {
    if m.removed {
        return false;
    }
    if !check_despawn(m, w) {
        m.removed = true;
        return false;
    }
    true
}

/// `Mob.requiresCustomPersistence` and its overrides: a passenger or a leashed
/// mob, a raider in a raid, an enderman carrying a block, a tame nautilus, a
/// sulfur cube holding a block or let out of a bucket, a fish or axolotl let
/// out of a bucket and every tadpole (`AbstractFish`/`Axolotl`: `fromBucket()`).
/// The spawn caps do not count these mobs either (`NaturalSpawner.createState`).
pub fn requires_custom_persistence(m: &Mob) -> bool {
    super::riders::keeps_alive(m)
        || super::aquatic::from_bucket(m)
        || m.extra.leash.is_some()
        || super::raider::state(m).is_some_and(|s| s.raid_id.is_some())
        || m.species() == Species::Enderman && m.extra.carried.is_some()
        || super::nautilus::is_nautilus(m.species()) && m.extra.tame
        || m.species() == Species::SulfurCube
            && (super::sulfur_cube::has_body(m) || m.extra.scratch[3] != 0)
}

/// The ambient, hurt and death sounds of species that pick them by state
/// (`getHurtSound` / `getDeathSound` overrides); the type's otherwise.
/// `Goat.getAmbientSound`, `Goat.getHurtSound`, and `Goat.getDeathSound`
/// select the screaming voices from the goat's saved flag.
pub(crate) fn inherited_voice_sounds(m: &Mob) -> [&'static str; 3] {
    match m.species() {
        Species::Goat if m.extra.screaming => [
            "entity.goat.screaming.ambient",
            "entity.goat.screaming.hurt",
            "entity.goat.screaming.death",
        ],
        Species::Nautilus | Species::ZombieNautilus => super::nautilus::sounds(m),
        Species::SulfurCube => super::sulfur_cube::sounds(m),
        Species::Armadillo => super::armadillo::sounds(m),
        // HappyGhast.getHurtSound and getDeathSound: the ghastling's by age.
        Species::HappyGhast => super::happy_ghast::sounds(m),
        // Panda.getAmbientSound.
        Species::Panda => {
            let ambient = if super::panda::is_aggressive(m) {
                "entity.panda.aggressive_ambient"
            } else if super::panda::is_worried(m) {
                "entity.panda.worried_ambient"
            } else {
                m.kind.sounds[0]
            };
            [ambient, m.kind.sounds[1], m.kind.sounds[2]]
        }
        // Horse.getAmbientSound, getHurtSound and getDeathSound by age.
        Species::Horse if m.is_baby() => [
            "entity.baby_horse.ambient",
            "entity.baby_horse.hurt",
            "entity.baby_horse.death",
        ],
        // Drowned, Guardian and ElderGuardian: the hurt and death sounds by
        // water or land.
        Species::Drowned if m.fluids.in_water => [
            "entity.drowned.ambient_water",
            "entity.drowned.hurt_water",
            "entity.drowned.death_water",
        ],
        Species::Guardian if !m.fluids.in_water => [
            m.kind.sounds[0],
            "entity.guardian.hurt_land",
            "entity.guardian.death_land",
        ],
        Species::ElderGuardian if !m.fluids.in_water => [
            m.kind.sounds[0],
            "entity.elder_guardian.hurt_land",
            "entity.elder_guardian.death_land",
        ],
        // Slime and MagmaCube.getHurtSound and getDeathSound: tiny ones.
        Species::Slime if m.extra.size <= 1 => [
            m.kind.sounds[0],
            "entity.slime.hurt_small",
            "entity.slime.death_small",
        ],
        Species::MagmaCube if m.extra.size <= 1 => [
            m.kind.sounds[0],
            "entity.magma_cube.hurt_small",
            "entity.magma_cube.death_small",
        ],
        // Shulker.getHurtSound: a closed shell.
        Species::Shulker if m.extra.counter == 0 => [
            m.kind.sounds[0],
            "entity.shulker.hurt_closed",
            m.kind.sounds[2],
        ],
        // Creaking.getHurtSound: bound to a heart it sways, unbound it hands
        // the blow to `Monster.getHurtSound`. `Monster`'s own sounds are the
        // hostile pair, which the giant keeps too.
        Species::Creaking => [
            m.kind.sounds[0],
            if super::creaking::heart_bound(m) {
                "entity.creaking.sway"
            } else {
                "entity.hostile.hurt"
            },
            m.kind.sounds[2],
        ],
        Species::Giant => [
            m.kind.sounds[0],
            "entity.hostile.hurt",
            "entity.hostile.death",
        ],
        // Turtle.getHurtSound and getDeathSound by age.
        Species::Turtle if m.is_baby() => [
            m.kind.sounds[0],
            "entity.turtle.hurt_baby",
            "entity.turtle.death_baby",
        ],
        // SkeletonHorse.getAmbientSound: its own under water.
        Species::SkeletonHorse if m.fluids.eye_in_water => [
            "entity.skeleton_horse.ambient_water",
            m.kind.sounds[1],
            m.kind.sounds[2],
        ],
        _ => m.kind.sounds,
    }
}

/// `Wolf.getSoundSet`: resolves `kind` (`ambient`, `death`, `growl`, `hurt`,
/// `pant`, `whine`, `step`) from the world's `minecraft:wolf_sound_variant` table.
pub(crate) fn wolf_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.wolf_sound_variant(&variants.wolf_sound)?;
    variants.wolf_sound.get(r)?.sound(m.is_baby(), kind)
}

/// `Pig.getSoundSet`: resolves `kind` (`ambient`, `hurt`, `death`, `step`, `eat`)
/// from the world's `minecraft:pig_sound_variant` table.
pub(crate) fn pig_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.pig_sound_variant(&variants.pig_sound)?;
    variants.pig_sound.get(r)?.sound(m.is_baby(), kind)
}

/// `Cow.getSoundSet`: resolves `kind` (`ambient`, `hurt`, `death`, `step`)
/// from the world's `minecraft:cow_sound_variant` table.
pub(crate) fn cow_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.cow_sound_variant(&variants.cow_sound)?;
    variants.cow_sound.get(r)?.sound(kind)
}

/// `Chicken.getSoundSet`: resolves `kind` (`ambient`, `hurt`, `death`, `step`)
/// from the world's `minecraft:chicken_sound_variant` table.
pub(crate) fn chicken_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.chicken_sound_variant(&variants.chicken_sound)?;
    variants.chicken_sound.get(r)?.sound(m.is_baby(), kind)
}

/// `Pig`/`Cow`/`Chicken.getSoundSet` for `kind` (`ambient`, `hurt`, `death`): the
/// sound variant every such mob holds, which `Mob::pig_sound_variant` and its
/// siblings resolve to the registry default when the mob stores none.
pub(crate) fn farm_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    match m.species() {
        Species::Pig => pig_sound(m, variants, kind),
        Species::Cow => cow_sound(m, variants, kind),
        Species::Chicken => chicken_sound(m, variants, kind),
        _ => None,
    }
}

/// `Pig`/`Cow`/`Chicken.getAmbientSound` + `Mob.playAmbientSound` over the world's
/// sound-variant tables.
pub(crate) fn play_farm_ambient(
    m: &mut Mob,
    variants: Option<&super::variants::VariantTables>,
    events: &mut Vec<MobEvent>,
) {
    if let Some(sound) = farm_sound(m, variants, "ambient") {
        m.voice_id(sound, events);
    }
}

/// `Wolf.getAmbientSound` + `Mob.playAmbientSound` over the world's sound-variant table.
pub(crate) fn play_wolf_ambient(
    m: &mut Mob,
    variants: Option<&super::variants::VariantTables>,
    events: &mut Vec<MobEvent>,
) {
    let kind = if super::tame::angry(m) {
        "growl"
    } else if m.random.next_int_bound(3).unwrap_or(1) == 0 {
        if m.extra.tame && m.health < 20.0 {
            "whine"
        } else {
            "pant"
        }
    } else {
        "ambient"
    };
    if let Some(sound) = wolf_sound(m, variants, kind) {
        m.voice_id(sound, events);
    }
}

/// `Cat.getSoundSet`: resolves `kind` (`ambient`, `stray_ambient`, `hiss`,
/// `hurt`, `death`, `eat`, `beg_for_food`, `purr`, `purreow`) from the world's
/// `minecraft:cat_sound_variant` table.
pub fn cat_sound<'a>(
    m: &Mob,
    variants: Option<&'a super::variants::VariantTables>,
    kind: &str,
) -> Option<&'a str> {
    let variants = variants?;
    let r = m.cat_sound_variant(&variants.cat_sound)?;
    variants.cat_sound.get(r)?.sound(m.is_baby(), kind)
}

/// `Cat.getAmbientSound` + `Mob.playAmbientSound` over the world's sound-variant table.
pub(crate) fn play_cat_ambient(
    m: &mut Mob,
    variants: Option<&super::variants::VariantTables>,
    events: &mut Vec<MobEvent>,
) {
    let kind = if m.extra.tame {
        if m.extra.in_love > 0 {
            "purr"
        } else if m.random.next_int_bound(4).unwrap_or(1) == 0 {
            "purreow"
        } else {
            "ambient"
        }
    } else {
        "stray_ambient"
    };
    if let Some(sound) = cat_sound(m, variants, kind) {
        m.voice_id(sound, events);
    }
}

/// `Animal.mobInteract` with its food in hand: an adult that can fall in
/// love does, a baby grows up by a tenth, and either plays its eating sound
/// (`Strider.mobInteract` plays its own afterwards). `None` when the animal
/// does not take the food; otherwise the sound to play, if any.
pub fn feed_animal(
    m: &mut Mob,
    level: &mut impl RandomSource,
    love_cause: Option<[i32; 4]>,
) -> Option<Option<(&'static str, f32, f32)>> {
    let sound = feed_animal_with_variants(m, level, love_cause, None)?;
    Some(sound.and_then(|(s, v, p)| match s {
        std::borrow::Cow::Borrowed(s) => Some((s, v, p)),
        std::borrow::Cow::Owned(_) => None,
    }))
}

/// [`feed_animal`] resolving registry-backed sound variants against `variants`.
pub fn feed_animal_with_variants(
    m: &mut Mob,
    level: &mut impl RandomSource,
    love_cause: Option<[i32; 4]>,
    variants: Option<&super::variants::VariantTables>,
) -> Option<Option<(std::borrow::Cow<'static, str>, f32, f32)>> {
    // Armadillo.mobInteract: a ball takes no food.
    if super::armadillo::scared(m) {
        return None;
    }
    if !takes_food(m) {
        return None;
    }
    if m.extra.age == 0 {
        m.extra.in_love = 600;
        m.extra.love_player = true;
        // Animal.setInLove: the player who fed it, for a fox baby to trust.
        m.extra.love_cause = love_cause;
    } else {
        // AgeableMob.ageUp(getSpeedUpSecondsWhenFeeding(-age), true): a tenth.
        let secs = ((-m.extra.age / 20) as f32 * 0.1) as i32;
        age_up(m, secs, true);
    }
    let mut sound = eating_sound_with_variants(m, level, variants);
    if m.species() == Species::Strider && !m.silent {
        let pitch = 1.0 + (m.random.next_float() - m.random.next_float()) * 0.2;
        sound = Some((std::borrow::Cow::Borrowed("entity.strider.eat"), 1.0, pitch));
    }
    Some(sound)
}

/// `AgeableMob.canAgeUp`: a baby that no age lock holds back. `SkeletonHorse.canAgeUp` and
/// `ZombieHorse.canAgeUp` are `false`: an undead foal never grows.
pub fn can_age_up(m: &Mob) -> bool {
    m.is_baby()
        && !m.extra.age_locked
        && !matches!(m.species(), Species::SkeletonHorse | Species::ZombieHorse)
}

/// `AgeableMob.canUseGoldenDandelion`: a golden dandelion in hand, a baby
/// whose particle timer has run out, and a type outside
/// `#minecraft:cannot_be_age_locked`.
pub fn can_use_golden_dandelion(
    item: &str,
    baby: bool,
    cooldown: i32,
    cannot_be_age_locked: bool,
) -> bool {
    item == "minecraft:golden_dandelion" && baby && cooldown == 0 && !cannot_be_age_locked
}

/// `AgeableMob.setAgeLockedData`: a golden dandelion flips the lock, puts the
/// age back to a baby's starting age (`getBabyStartAge`) and starts the
/// particle timer (40 ticks).
pub fn set_age_locked_data(m: &mut Mob) {
    m.extra.age_locked = !m.extra.age_locked;
    let start = super::finalize::baby_start_age(m.species());
    super::finalize::set_age(m, start, None);
    m.extra.age_lock_particle_timer = 40;
}

/// `AgeableMob.makeAgeLockedParticle`: while the golden dandelion's timer
/// runs, every other tick one pause (locked) or reset (unlocked) growth
/// particle rises above the mob (`sendParticles`, so the players are sent it).
pub fn make_age_locked_particle(m: &mut Mob, events: &mut Vec<MobEvent>) {
    if m.extra.age_lock_particle_timer <= 0 {
        return;
    }
    if m.extra.age_lock_particle_timer % 2 == 0 {
        let locked = m.extra.age_locked;
        let (w, h) = (f64::from(m.width()), f64::from(m.height()));
        let r = &mut m.random;
        // getRandomX(1.0), getRandomY(0.2) + getBbHeight() + 0.2F or 0, getRandomZ(1.0).
        let x = m.core.position.x + w * (2.0 * r.next_double() - 1.0);
        let y = m.core.position.y
            + h * ((2.0 * r.next_double() - 1.0) * 0.2)
            + h
            + if locked { f64::from(0.2_f32) } else { 0.0 };
        let z = m.core.position.z + w * (2.0 * r.next_double() - 1.0);
        events.push(MobEvent::LevelParticles {
            kind: if locked {
                "pause_mob_growth"
            } else {
                "reset_mob_growth"
            },
            at: [x, y, z],
            spread: [0.0; 3],
            speed: 0.0,
            count: 1,
        });
    }
    m.extra.age_lock_particle_timer -= 1;
}

/// `AgeableMob.ageUp(seconds, forced)`: both writes go through `setAge`, whose
/// crossing is where a species' `ageBoundaryReached` runs (a goat's and a
/// hoglin's attack damage, a sulfur cube's size); a field write skipped it.
pub fn age_up(m: &mut Mob, seconds: i32, forced: bool) {
    let age = m.extra.age;
    let grown = (age + seconds * 20).min(0);
    super::finalize::set_age(m, grown, None);
    if forced {
        m.extra.forced_age += grown - age;
        if m.extra.forced_age_timer == 0 {
            m.extra.forced_age_timer = 40;
        }
    }
    if m.extra.age == 0 {
        let forced_age = m.extra.forced_age;
        super::finalize::set_age(m, forced_age, None);
    }
}

/// `Animal.playEatingSound` (empty) and its overrides, as (sound, volume,
/// pitch); `level` is the level's random. Pigs and cats play their sound
/// variant's set.
pub fn eating_sound(
    m: &mut Mob,
    level: &mut impl RandomSource,
) -> Option<(&'static str, f32, f32)> {
    let (s, v, p) = eating_sound_with_variants(m, level, None)?;
    match s {
        std::borrow::Cow::Borrowed(s) => Some((s, v, p)),
        std::borrow::Cow::Owned(_) => None,
    }
}

/// [`eating_sound`] resolving registry-backed sound variants against `variants`.
pub fn eating_sound_with_variants(
    m: &mut Mob,
    level: &mut impl RandomSource,
    variants: Option<&super::variants::VariantTables>,
) -> Option<(std::borrow::Cow<'static, str>, f32, f32)> {
    use std::borrow::Cow;
    // Mth.randomBetween(level.getRandom(), 0.8, 1.2).
    let mut between = || level.next_float() * 0.4 + 0.8;
    let (sound, volume, pitch, entity_sound) = match m.species() {
        // makeSound: getSoundVolume, getVoicePitch.
        Species::Armadillo | Species::Pig | Species::SulfurCube => {
            let sound: Cow<'static, str> = match m.species() {
                Species::Armadillo => Cow::Borrowed("entity.armadillo.eat"),
                Species::Pig => pig_sound(m, variants, "eat")
                    .map(|s| Cow::Owned(s.to_owned()))
                    .unwrap_or(Cow::Borrowed("entity.pig.eat")),
                _ => Cow::Borrowed("entity.small_sulfur_cube.eat"),
            };
            let pitch = m.voice_pitch();
            (sound, sound_volume(m), pitch, true)
        }
        // playSound(sound, 1, 1).
        Species::Cat => {
            let sound = Cow::Owned(cat_sound(m, variants, "eat")?.to_owned());
            (sound, 1.0, 1.0, true)
        }
        Species::Fox => (Cow::Borrowed("entity.fox.eat"), 1.0, 1.0, true),
        // level().playSound(null, this, sound, NEUTRAL, volume, pitch).
        Species::Frog => (Cow::Borrowed("entity.frog.eat"), 2.0, 1.0, false),
        Species::Goat if m.extra.screaming => (
            Cow::Borrowed("entity.goat.screaming.eat"),
            1.0,
            between(),
            false,
        ),
        Species::Goat => (Cow::Borrowed("entity.goat.eat"), 1.0, between(), false),
        Species::Sniffer => (Cow::Borrowed("entity.sniffer.eat"), 1.0, between(), false),
        _ => return None,
    };
    // Entity.playSound is skipped for a silent entity.
    if entity_sound && m.silent {
        return None;
    }
    Some((sound, volume, pitch))
}

/// Whether `playEatingSound` binds the sound to the animal: the frog's, the
/// goat's and the sniffer's are `level().playSound(null, this, ..., NEUTRAL,
/// ...)`, the others `Entity.playSound` at its position.
pub fn eating_sound_is_bound(species: Species) -> bool {
    matches!(species, Species::Frog | Species::Goat | Species::Sniffer)
}
