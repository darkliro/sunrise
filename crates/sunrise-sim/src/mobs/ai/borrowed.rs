use super::*;

pub(crate) struct BorrowedGoalSelectors<'a> {
    pub(crate) mob: &'a mut Mob,
    pub(crate) targets: GoalSelector,
    pub(crate) goals: GoalSelector,
}

impl<'a> BorrowedGoalSelectors<'a> {
    pub(crate) fn new(mob: &'a mut Mob) -> Self {
        Self {
            targets: std::mem::take(&mut mob.ai.targets),
            goals: std::mem::take(&mut mob.ai.goals),
            mob,
        }
    }
}

impl Drop for BorrowedGoalSelectors<'_> {
    fn drop(&mut self) {
        self.mob.ai.targets = std::mem::take(&mut self.targets);
        self.mob.ai.goals = std::mem::take(&mut self.goals);
    }
}

pub(crate) fn ridden_without_ai(
    m: &mut Mob,
    w: &MobWorld,
    level: &mut DamageLevel<'_>,
    events: &mut Vec<MobEvent>,
    pause_movement: bool,
) -> ControlFlow<AiPause> {
    if !m.alive() || !super::equine::controlled(m) {
        return ControlFlow::Continue(());
    }
    super::equine::ridden_step(m, w.loop_context);
    m.handle_jumping(w);
    let input = Vec3::new(
        f64::from(m.ai.xxa),
        f64::from(m.ai.yya),
        f64::from(m.ai.zza),
    );
    if super::equine::moved_by_client(m) {
        m.core.velocity = Vec3::ZERO;
    } else {
        m.travel_until_pause(w, level, input, events, pause_movement)
            .map_break(|travel| AiPause::Movement(MovementPhase::Travel(travel)))?;
        hurt_teleports(m, w, events);
    }
    ControlFlow::Continue(())
}
