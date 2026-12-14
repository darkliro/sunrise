use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sunrise_game_data::text::Text;
use sunrise_gameplay_common::game::Dim;
use sunrise_plugin_sdk::actor::VecMessageSink;
use sunrise_plugin_sdk::admin::{BanList, OperatorList, Whitelist};
use sunrise_plugin_sdk::block_data::BlockFace;
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::component_json::to_mc_json;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::entity::EquipmentSlot;
use sunrise_plugin_sdk::error::SdkError;
use sunrise_plugin_sdk::event::{Cancellable, EventBus, dispatch_event, dispatch_event_observe};
use sunrise_plugin_sdk::events::block::BlockBreakEvent;
use sunrise_plugin_sdk::events::player::{
    EventResult, InteractAction, PlayerInteractEvent, PlayerJoinEvent,
};
use sunrise_plugin_sdk::feedback::{FeedbackSink, RecordingFeedbackSink};
use sunrise_plugin_sdk::folia::{
    AsyncScheduler, EntityScheduler, FoliaHost, FoliaOwner, FoliaSchedulerHandle, FoliaTaskHandle,
    FoliaTaskId, FoliaTaskTarget, GlobalRegionScheduler, OnceTask, RegionScheduler, RepeatingTask,
    TestFoliaScheduler,
};
use sunrise_plugin_sdk::identity::{PlayerId, PlayerRef, WorldId};
use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
use sunrise_plugin_sdk::lifecycle::{LifecycleEventManager, LifecyclePhase, PluginLogger};
use sunrise_plugin_sdk::live_host::{LiveServerBackend, LiveServerHost, PluginRuntime};
use sunrise_plugin_sdk::manager::PluginContext;
use sunrise_plugin_sdk::permission::{MapPermissionProvider, PermissionProvider, Tristate};
use sunrise_plugin_sdk::player::{MockOfflinePlayer, OfflinePlayer, Player};
use sunrise_plugin_sdk::prelude::{
    CommandActor, CommandResult, MessageSink, PluginManager, SdkResult,
};
use sunrise_plugin_sdk::recipe::RecipeRegistry;
use sunrise_plugin_sdk::scoreboard::Scoreboard;
use sunrise_plugin_sdk::server::{CommandHost, DynScheduler, PluginHost, ServerContext};
use sunrise_plugin_sdk::spatial::{BlockPos, Location};
use sunrise_plugin_sdk::world::{BlockState, ContainerWorld, World};
use sunrise_protocol::packets::play::{self, Clientbound as C};
use sunrise_sim::first_person_sim::Hand;
use sunrise_sim::lan::data::component_nbt;
use sunrise_world::registry::BlockStateId;

use crate::game::ServerGame;

#[path = "plugin/live_container.rs"]
mod live_container;
#[path = "plugin/live_player.rs"]
mod live_player;
#[path = "plugin/live_world.rs"]
mod live_world;
#[path = "plugin/player_index.rs"]
mod player_index;

pub use live_player::LivePlayer;
pub use live_world::LiveWorld;

/// Default permission provider for the live host: host-level overrides come first, then the
/// snapshotted guest op level (`permission >= 1`, matching `LivePlayer::is_op`), then
/// default-deny for everyone else.
#[derive(Clone, Default)]
pub struct LivePermissionProvider {
    inner: Arc<Mutex<LivePermissionState>>,
}

#[derive(Default)]
struct LivePermissionState {
    overrides: MapPermissionProvider,
    ops: BTreeSet<PlayerId>,
}

impl LivePermissionProvider {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LivePermissionState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set_override(&self, player: PlayerId, node: impl Into<String>, value: Tristate) {
        self.lock().overrides.set(player, node, value);
    }

    pub fn clear_override(&self, player: PlayerId, node: &str) -> Option<Tristate> {
        self.lock().overrides.remove(player, node)
    }

    /// Replaces the operator snapshot with the guests currently at `permission >= 1`.
    pub fn replace_ops(&self, ops: impl IntoIterator<Item = PlayerId>) {
        let mut state = self.lock();
        state.ops.clear();
        state.ops.extend(ops);
    }

    pub fn is_op(&self, player: PlayerId) -> bool {
        self.lock().ops.contains(&player)
    }
}

impl PermissionProvider for LivePermissionProvider {
    fn check_permission(&self, player: PlayerId, node: &str) -> Tristate {
        let state = self.lock();
        if let Some(value) = state.overrides.check_permission(player, node).as_option() {
            return Tristate::from(value);
        }
        if state.ops.contains(&player) {
            Tristate::True
        } else {
            Tristate::False
        }
    }
}

/// Façade ids live above every id the real scheduler or its handle can hand out, so a stable id
/// never collides with a `TestFoliaScheduler`/`FoliaSchedulerHandle` id (those start at 1).
const FORWARDED_ID_BIT: u64 = 1 << 63;

/// Stable, cancellation-safe façade over the Folia global scheduler.
///
/// The real scheduler hands out ids that it reuses across batches, so a plugin cannot cancel a
/// task it scheduled from inside another task. This façade submits a wrapper into the real
/// scheduler's handle queue and returns a high-bit id backed by a cancel flag: cancelling by that
/// id is always `Ok` while the task is pending and `TaskNotFound` once it has finished.
pub struct ForwardingGlobalScheduler {
    handle: FoliaSchedulerHandle,
    state: Arc<ForwardingState>,
}

#[derive(Default)]
struct ForwardingState {
    next: AtomicU64,
    tasks: Mutex<BTreeMap<FoliaTaskId, ForwardingEntry>>,
}

struct ForwardingEntry {
    plugin: String,
    cancelled: Arc<AtomicBool>,
}

impl ForwardingState {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<FoliaTaskId, ForwardingEntry>> {
        self.tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_cancelled(&self, id: FoliaTaskId) -> bool {
        match self.lock().get(&id) {
            Some(entry) => entry.cancelled.load(Ordering::SeqCst),
            // Cancelling removes the entry so a queued wrapper notices it was withdrawn.
            None => true,
        }
    }

    fn finish(&self, id: FoliaTaskId) {
        self.lock().remove(&id);
    }
}

enum ForwardedCallback {
    Once(OnceTask),
    Repeating(RepeatingTask),
}

/// Removes the forwarding entry even if the callback unwinds, since the SDK swallows task panics.
struct FinishOnDrop {
    state: Arc<ForwardingState>,
    id: FoliaTaskId,
    armed: bool,
}

impl FinishOnDrop {
    fn new(state: &Arc<ForwardingState>, id: FoliaTaskId) -> Self {
        Self {
            state: Arc::clone(state),
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.state.finish(self.id);
        }
    }
}

struct ForwardedJob {
    id: FoliaTaskId,
    handle: FoliaSchedulerHandle,
    state: Arc<ForwardingState>,
    remaining: u64,
    period: u64,
    callback: Arc<Mutex<Option<ForwardedCallback>>>,
}

impl ForwardedJob {
    /// Queues one wrapper run; every run re-arms itself until it is due, repeating, or cancelled.
    fn arm(self) -> SdkResult<()> {
        let handle = self.handle.clone();
        handle
            .submit(FoliaTaskTarget::Global, Box::new(move |ctx| self.run(ctx)))
            .map(|_| ())
    }

    fn run(mut self, ctx: &mut dyn ServerContext) {
        let mut finish = FinishOnDrop::new(&self.state, self.id);
        if self.state.is_cancelled(self.id) {
            return;
        }
        if self.remaining > 1 {
            self.remaining -= 1;
            if self.arm().is_ok() {
                finish.disarm();
            }
            return;
        }
        let callback = {
            let mut slot = self
                .callback
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.take()
        };
        match callback {
            Some(ForwardedCallback::Once(task)) => task(ctx),
            Some(ForwardedCallback::Repeating(mut task)) => {
                let mut handle = FoliaTaskHandle::new(self.id);
                task(ctx, &mut handle);
                if handle.is_cancelled() || self.state.is_cancelled(self.id) {
                    return;
                }
                *self
                    .callback
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    Some(ForwardedCallback::Repeating(task));
                self.remaining = self.period;
                if self.arm().is_ok() {
                    finish.disarm();
                }
            }
            None => {}
        }
    }
}

impl ForwardingGlobalScheduler {
    fn new(handle: FoliaSchedulerHandle) -> Self {
        Self {
            handle,
            state: Arc::new(ForwardingState::default()),
        }
    }

    /// Points the façade at the real scheduler's queue for the duration of a tick.
    fn set_handle(&mut self, handle: FoliaSchedulerHandle) {
        self.handle = handle;
    }

    fn enqueue(
        &mut self,
        plugin: &str,
        remaining: u64,
        period: u64,
        callback: ForwardedCallback,
    ) -> SdkResult<FoliaTaskId> {
        let id = FoliaTaskId(FORWARDED_ID_BIT | self.state.next.fetch_add(1, Ordering::SeqCst));
        self.state.lock().insert(
            id,
            ForwardingEntry {
                plugin: plugin.to_owned(),
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        let armed = ForwardedJob {
            id,
            handle: self.handle.clone(),
            state: Arc::clone(&self.state),
            remaining,
            period,
            callback: Arc::new(Mutex::new(Some(callback))),
        }
        .arm();
        if armed.is_err() {
            // A rejected submission was never queued, so its entry must not linger.
            self.state.finish(id);
        }
        armed.map(|()| id)
    }

    /// Host-only plugin teardown, reached through `FoliaHost::cancel_plugin`.
    pub fn cancel_plugin(&mut self, plugin: &str) -> usize {
        let mut tasks = self.state.lock();
        let ids: Vec<FoliaTaskId> = tasks
            .iter()
            .filter_map(|(&id, entry)| (entry.plugin == plugin).then_some(id))
            .collect();
        for id in &ids {
            if let Some(entry) = tasks.remove(id) {
                entry.cancelled.store(true, Ordering::SeqCst);
            }
        }
        ids.len()
    }
}

impl GlobalRegionScheduler for ForwardingGlobalScheduler {
    fn run(&mut self, owner: FoliaOwner<'_>, task: OnceTask) -> SdkResult<FoliaTaskId> {
        self.enqueue(owner.plugin_name(), 1, 1, ForwardedCallback::Once(task))
    }

    fn run_delayed(
        &mut self,
        owner: FoliaOwner<'_>,
        delay: u64,
        task: OnceTask,
    ) -> SdkResult<FoliaTaskId> {
        if delay == 0 {
            return Err(SdkError::InvalidArgument(
                "folia tick delay must be >= 1".to_string(),
            ));
        }
        self.enqueue(owner.plugin_name(), delay, 1, ForwardedCallback::Once(task))
    }

    fn run_at_fixed_rate(
        &mut self,
        owner: FoliaOwner<'_>,
        delay: u64,
        period: u64,
        task: RepeatingTask,
    ) -> SdkResult<FoliaTaskId> {
        if delay == 0 {
            return Err(SdkError::InvalidArgument(
                "folia tick delay must be >= 1".to_string(),
            ));
        }
        if period == 0 {
            return Err(SdkError::InvalidArgument(
                "folia tick period must be >= 1".to_string(),
            ));
        }
        self.enqueue(
            owner.plugin_name(),
            delay,
            period,
            ForwardedCallback::Repeating(task),
        )
    }
    fn cancel(&mut self, owner: FoliaOwner<'_>, id: FoliaTaskId) -> SdkResult<()> {
        let mut tasks = self.state.lock();
        match tasks.get(&id) {
            Some(entry) if entry.plugin == owner.plugin_name() => {
                if let Some(entry) = tasks.remove(&id) {
                    entry.cancelled.store(true, Ordering::SeqCst);
                }
                Ok(())
            }
            // Another plugin's id is indistinguishable from a finished one, like the real scheduler.
            _ => Err(SdkError::TaskNotFound(id.0)),
        }
    }
}

pub struct SunriseLiveServer<'a, 'g> {
    game: &'a mut ServerGame<'g>,
    host: &'a mut LiveServerHost,
    global_scheduler: &'a mut ForwardingGlobalScheduler,
    folia_handle: Option<FoliaSchedulerHandle>,
    broadcasts: Vec<Component>,
}

impl<'a, 'g> SunriseLiveServer<'a, 'g> {
    pub fn new(
        game: &'a mut ServerGame<'g>,
        host: &'a mut LiveServerHost,
        global_scheduler: &'a mut ForwardingGlobalScheduler,
    ) -> Self {
        Self {
            game,
            host,
            global_scheduler,
            folia_handle: None,
            broadcasts: Vec::new(),
        }
    }

    pub fn game(&self) -> &ServerGame<'g> {
        self.game
    }

    pub fn game_mut(&mut self) -> &mut ServerGame<'g> {
        self.game
    }

    pub fn runtime(&self) -> &PluginRuntime {
        self.host.runtime()
    }

    pub fn runtime_mut(&mut self) -> &mut PluginRuntime {
        self.host.runtime_mut()
    }

    pub fn host(&self) -> &LiveServerHost {
        self.host
    }

    pub fn host_mut(&mut self) -> &mut LiveServerHost {
        self.host
    }

    pub fn broadcasts(&self) -> &[Component] {
        &self.broadcasts
    }

    /// Deny path: the first handler fault cancels the event and fails the call.
    pub fn dispatch_event<E: Cancellable + 'static>(&mut self, event: &mut E) -> SdkResult<()> {
        dispatch_event(self, event)
    }

    /// Observe path, for host events that cannot be cancelled.
    pub fn dispatch_event_observe<E: 'static>(&mut self, event: &mut E) -> SdkResult<()> {
        dispatch_event_observe(self, event)
    }

    pub fn tick_folia(&mut self) {
        let mut folia = std::mem::take(self.host.runtime_mut().folia_mut());
        let handle = folia.folia_handle();
        self.global_scheduler.set_handle(handle.clone());
        self.folia_handle = Some(handle);
        let advanced = catch_unwind(AssertUnwindSafe(|| {
            folia.advance_async(Duration::from_millis(50));
        }));
        contain("async", advanced);
        let ticked = catch_unwind(AssertUnwindSafe(|| folia.tick_with(self)));
        self.folia_handle = None;
        *self.host.runtime_mut().folia_mut() = folia;
        contain("tick", ticked);
    }

    pub fn tick_scheduler(&mut self, now: u64) -> usize {
        self.host.tick_scheduler(now)
    }
}

fn plugin_online_players(game: &ServerGame<'_>) -> Vec<(u128, String)> {
    game.server
        .lan
        .as_ref()
        .map(|host| {
            host.hub
                .online_players()
                .map(|guest| (guest.uuid, guest.name.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn guest_operators(game: &ServerGame<'_>) -> Vec<PlayerId> {
    game.server
        .lan
        .as_ref()
        .map(|host| {
            host.hub
                .online_players()
                .filter(|guest| guest.permission >= 1)
                .map(|guest| PlayerId::new(guest.uuid))
                .collect()
        })
        .unwrap_or_default()
}

fn broadcast_packet(msg: &Component) -> C {
    C::SystemChat(play::SystemChat {
        content: component_nbt(&component_value(msg)),
        overlay: false,
    })
}

/// Minecraft wire JSON for a component, which is what the network NBT projection expects.
fn component_value(component: &Component) -> serde_json::Value {
    serde_json::from_str(&to_mc_json(component))
        .unwrap_or_else(|_| serde_json::Value::String(component.to_plain_text()))
}

/// Logs a plugin panic so a hook can carry on with its state intact.
fn contain<T>(hook: &str, result: std::thread::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(payload) => {
            let message = crate::game::dedicated::panic_message(payload.as_ref());
            log::error!("plugin {hook} panicked: {message}");
            None
        }
    }
}

impl ServerContext for SunriseLiveServer<'_, '_> {
    fn with_world(&mut self, id: &WorldId, f: &mut dyn FnMut(&mut dyn World)) -> bool {
        if !Dim::exists(id.as_str()) {
            return false;
        }
        let dim = Dim::from_id(id.as_str());
        let back = if dim == self.game.common.dim {
            None
        } else {
            match self.game.enter_command_level(dim) {
                Some(back) if self.game.common.dim == dim => Some(back),
                _ => return false,
            }
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut world = LiveWorld::new(&mut *self.game, id.clone());
            f(&mut world);
        }));
        if let Some(back) = back {
            let _ = self.game.enter_command_level(back);
        }
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
        true
    }

    fn with_container_world(
        &mut self,
        id: &WorldId,
        f: &mut dyn FnMut(&mut dyn ContainerWorld),
    ) -> bool {
        // `Containers` reads the level in place, so switch to the requested dimension exactly
        // as `with_world` does before resolving anything.
        if !Dim::exists(id.as_str()) {
            return false;
        }
        let dim = Dim::from_id(id.as_str());
        let back = if dim == self.game.common.dim {
            None
        } else {
            match self.game.enter_command_level(dim) {
                Some(back) if self.game.common.dim == dim => Some(back),
                _ => return false,
            }
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut world = LiveWorld::new(&mut *self.game, id.clone());
            f(&mut world);
        }));
        if let Some(back) = back {
            let _ = self.game.enter_command_level(back);
        }
        if let Err(payload) = result {
            std::panic::resume_unwind(payload);
        }
        true
    }

    fn world_ids(&self) -> Vec<WorldId> {
        Dim::all()
            .into_iter()
            .filter_map(|dim| WorldId::new(dim.id()).ok())
            .collect()
    }

    fn online_players(&self) -> Vec<PlayerRef> {
        plugin_online_players(self.game)
            .into_iter()
            .map(|(uuid, name)| PlayerRef::new(PlayerId::new(uuid), name))
            .collect()
    }

    fn with_player(&mut self, id: PlayerId, f: &mut dyn FnMut(&mut dyn Player)) -> bool {
        let Some(mut player) = LivePlayer::enter(self.game, id) else {
            return false;
        };
        f(&mut player);
        true
    }

    fn player_by_name(&self, name: &str) -> Option<PlayerId> {
        plugin_online_players(self.game)
            .into_iter()
            .find(|(_, player_name)| player_name.eq_ignore_ascii_case(name))
            .map(|(uuid, _)| PlayerId::new(uuid))
    }

    fn online_player_ids(&self) -> Vec<PlayerId> {
        plugin_online_players(self.game)
            .into_iter()
            .map(|(uuid, _)| PlayerId::new(uuid))
            .collect()
    }

    fn offline_player(&self, id: PlayerId) -> Option<&dyn OfflinePlayer> {
        self.host.server().offline_player(id)
    }

    fn offline_player_by_name(&self, name: &str) -> Option<&dyn OfflinePlayer> {
        self.host.server().offline_player_by_name(name)
    }

    fn broadcast(&mut self, msg: &Component) {
        self.broadcasts.push(msg.clone());
        let packet = broadcast_packet(msg);
        if let Some(host) = self.game.server.lan.as_ref() {
            for guest in host.hub.online_players() {
                guest.send(&packet);
            }
        }
    }

    fn send_plugin_message(
        &mut self,
        player: PlayerId,
        channel: &str,
        data: &[u8],
    ) -> SdkResult<()> {
        let Some(guest) = self.game.server.lan.as_ref().and_then(|host| {
            host.hub
                .guests
                .iter()
                .find(|guest| guest.uuid == player.as_u128() && guest.participates_online())
        }) else {
            return Err(SdkError::PluginError(format!(
                "player {} is not online",
                player.as_u128()
            )));
        };
        guest.send(&C::CustomPayload(
            sunrise_protocol::packets::configuration::CustomPayload {
                channel: channel.to_owned(),
                data: data.to_vec(),
            },
        ));
        Ok(())
    }

    fn feedback_mut(&mut self) -> &mut dyn FeedbackSink {
        self.host.feedback_mut()
    }

    fn permissions(&self) -> &dyn PermissionProvider {
        self.host.server().permissions()
    }

    fn permissions_mut(&mut self) -> &mut dyn PermissionProvider {
        self.host.server_mut().permissions_mut()
    }

    fn config(&self) -> &dyn ConfigStore {
        self.host.server().config()
    }

    fn logger(&self) -> &dyn PluginLogger {
        self.host.server().logger()
    }

    fn data_dir(&self) -> &Path {
        self.host.server().data_dir()
    }

    fn folia_handle(&self) -> FoliaSchedulerHandle {
        self.folia_handle
            .clone()
            .unwrap_or_else(|| self.host.server().folia_handle())
    }

    fn scheduler_mut(&mut self) -> &mut dyn DynScheduler {
        self.host.scheduler_mut()
    }

    fn services(&self) -> &sunrise_plugin_sdk::plugin::ServiceRegistry {
        self.host.services()
    }

    fn services_mut(&mut self) -> &mut sunrise_plugin_sdk::plugin::ServiceRegistry {
        self.host.services_mut()
    }

    fn scoreboard(&self) -> &Scoreboard {
        self.host.scoreboard()
    }

    fn scoreboard_mut(&mut self) -> &mut Scoreboard {
        self.host.scoreboard_mut()
    }

    fn ban_list_mut(&mut self) -> &mut BanList {
        self.host.ban_list_mut()
    }

    fn whitelist_mut(&mut self) -> &mut Whitelist {
        self.host.whitelist_mut()
    }

    fn operators_mut(&mut self) -> &mut OperatorList {
        self.host.operators_mut()
    }

    fn register_command(
        &mut self,
        owner: sunrise_plugin_sdk::command::CommandOwner<'_>,
        spec: sunrise_plugin_sdk::command::CommandSpec,
        handler: sunrise_plugin_sdk::command::CommandHandler,
    ) -> SdkResult<()> {
        ServerContext::register_command(self.host, owner, spec, handler)
    }

    fn register_command_with_completer(
        &mut self,
        owner: sunrise_plugin_sdk::command::CommandOwner<'_>,
        spec: sunrise_plugin_sdk::command::CommandSpec,
        handler: sunrise_plugin_sdk::command::CommandHandler,
        completer: sunrise_plugin_sdk::command::TabCompleter,
    ) -> SdkResult<()> {
        ServerContext::register_command_with_completer(self.host, owner, spec, handler, completer)
    }

    fn recipes_mut(&mut self) -> &mut RecipeRegistry {
        self.host.recipes_mut()
    }

    fn event_bus(&self) -> &EventBus {
        self.host.event_bus()
    }

    fn event_bus_mut(&mut self) -> &mut EventBus {
        self.host.event_bus_mut()
    }

    fn global_scheduler_mut(&mut self) -> &mut dyn GlobalRegionScheduler {
        self.global_scheduler
    }

    fn region_scheduler_mut(&mut self) -> &mut dyn RegionScheduler {
        self.host.runtime_mut().folia_mut()
    }

    fn entity_scheduler_mut(&mut self) -> &mut dyn EntityScheduler {
        self.host.runtime_mut().folia_mut()
    }

    fn async_scheduler_mut(&mut self) -> &mut dyn AsyncScheduler {
        self.host.runtime_mut().folia_mut()
    }

    fn dispatch_depth(&self) -> usize {
        self.host.runtime().dispatch_depth()
    }

    fn enter_dispatch(&mut self) -> SdkResult<()> {
        self.host.runtime_mut().enter_dispatch()
    }

    fn exit_dispatch(&mut self) {
        self.host.runtime_mut().exit_dispatch();
    }
}

impl CommandHost for SunriseLiveServer<'_, '_> {
    fn commands_mut(&mut self) -> &mut sunrise_plugin_sdk::command::CommandDispatcher {
        self.host.commands_mut()
    }
}

impl FoliaHost for SunriseLiveServer<'_, '_> {
    fn cancel_plugin(&mut self, plugin: &str) -> usize {
        let scheduled = self.host.folia_mut().cancel_all_for_plugin(plugin);
        scheduled + self.global_scheduler.cancel_plugin(plugin)
    }
}

impl PluginHost for SunriseLiveServer<'_, '_> {
    fn cancel_plugin_tasks(&mut self, name: &str) -> usize {
        self.host.cancel_plugin_tasks(name)
    }
}

pub struct SunrisePluginHost {
    host: LiveServerHost,
    permissions: LivePermissionProvider,
    global_scheduler: ForwardingGlobalScheduler,
    ticks: u64,
    booted: bool,
    shutdown: bool,
}

impl Default for SunrisePluginHost {
    fn default() -> Self {
        Self::new()
    }
}

impl SunrisePluginHost {
    pub fn new() -> Self {
        let mut host = LiveServerHost::new();
        let permissions = LivePermissionProvider::new();
        host.server_mut()
            .set_permission_provider(Box::new(permissions.clone()));
        let global_scheduler = ForwardingGlobalScheduler::new(host.folia().folia_handle());
        Self {
            host,
            permissions,
            global_scheduler,
            ticks: 0,
            booted: false,
            shutdown: false,
        }
    }

    /// Test-only host with no plugins: a test sees only the plugins it registers itself.
    #[cfg(test)]
    pub fn new_empty() -> Self {
        Self::new()
    }

    /// Points plugin data at `dir`.
    ///
    /// Production leaves the SDK's default relative folder: the server's game folder is its
    /// working directory. A test points it at the fixture's own writable folder.
    pub fn set_data_dir(&mut self, dir: impl Into<std::path::PathBuf>) {
        self.host.server_mut().set_data_dir(dir);
    }

    /// Sets a host permission override ahead of the snapshotted guest op level.
    ///
    /// `set_permission_provider` on the live host stays the full-replacement escape hatch;
    /// these overrides only apply while the default [`LivePermissionProvider`] is installed.
    pub fn set_permission_override(
        &mut self,
        player: PlayerId,
        node: impl Into<String>,
        value: Tristate,
    ) {
        self.permissions.set_override(player, node, value);
    }

    /// Registers the first-party SDK plugins the dedicated server ships with.
    pub fn register_builtin_plugins(&mut self) -> SdkResult<usize> {
        let mut plugins: Vec<Box<dyn sunrise_plugin_sdk::manager::Plugin>> = vec![
            Box::new(sunrise_vault::VaultPlugin::new()),
            Box::new(sunrise_holograms::HologramsPlugin::new()),
            Box::new(sunrise_multiverse::MultiversePlugin::new()),
            Box::new(sunrise_chunky::ChunkyPlugin::new()),
            Box::new(sunrise_npcs::NpcsPlugin::new()),
            Box::new(sunrise_claims::ClaimsPlugin::new()),
            Box::new(sunrise_menus::MenusPlugin::new()),
            Box::new(sunrise_worldedit::sdk_plugin::WorldEditPlugin::new()),
        ];
        match sunrise_tab::TabPlugin::new() {
            Ok(plugin) => plugins.push(Box::new(plugin)),
            Err(error) => log::error!("sunrise-tab did not load: {error}"),
        }
        let mut registered = 0;
        for plugin in plugins {
            let name = plugin.meta().name.clone();
            self.host.plugins_mut().register(plugin)?;
            log::info!("registered plugin {name}");
            registered += 1;
        }
        Ok(registered)
    }

    pub fn boot(&mut self) -> SdkResult<Vec<String>> {
        if self.booted {
            return Ok(Vec::new());
        }
        self.booted = true;
        let mut plugins = std::mem::take(self.host.plugins_mut());
        let enabled = catch_unwind(AssertUnwindSafe(|| plugins.enable_all(&mut self.host)));
        *self.host.plugins_mut() = plugins;
        let enabled = match contain("boot", enabled) {
            Some(enabled) => enabled?,
            None => return Ok(Vec::new()),
        };
        let registered = catch_unwind(AssertUnwindSafe(|| {
            self.host
                .lifecycle_mut()
                .fire(LifecyclePhase::CommandsRegister)
        }));
        if let Some(registered) = contain("commands register", registered) {
            registered?;
        }
        Ok(enabled)
    }

    pub fn shutdown(&mut self) -> SdkResult<()> {
        if self.shutdown {
            return Ok(());
        }
        self.shutdown = true;
        let stopped = catch_unwind(AssertUnwindSafe(|| {
            self.host.lifecycle_mut().fire(LifecyclePhase::Shutdown)
        }));
        if let Some(stopped) = contain("shutdown", stopped) {
            stopped?;
        }
        let mut plugins = std::mem::take(self.host.plugins_mut());
        let disabled = catch_unwind(AssertUnwindSafe(|| plugins.disable_all(&mut self.host)));
        *self.host.plugins_mut() = plugins;
        match contain("shutdown", disabled) {
            Some(disabled) => disabled,
            None => Ok(()),
        }
    }

    pub fn is_booted(&self) -> bool {
        self.booted
    }

    /// Deny path: the first handler fault cancels the event and fails the call.
    pub fn dispatch_event<E: Cancellable + 'static>(&mut self, event: &mut E) -> SdkResult<()> {
        dispatch_event(&mut self.host, event)
    }

    /// Observe path, for host events that cannot be cancelled.
    pub fn dispatch_event_observe<E: 'static>(&mut self, event: &mut E) -> SdkResult<()> {
        dispatch_event_observe(&mut self.host, event)
    }

    pub fn tick_folia(&mut self) {
        self.host
            .runtime_mut()
            .folia_mut()
            .advance_async(Duration::from_millis(50));
        self.host.tick_folia();
    }

    pub fn plugin_context<'a>(&'a mut self, plugin_name: &'a str) -> PluginContext<'a> {
        self.host.plugin_context(plugin_name)
    }

    pub fn with_live_server<R>(
        &mut self,
        game: &mut ServerGame<'_>,
        f: impl FnOnce(&mut SunriseLiveServer<'_, '_>) -> R,
    ) -> R {
        self.permissions.replace_ops(guest_operators(game));
        let mut live = SunriseLiveServer::new(game, &mut self.host, &mut self.global_scheduler);
        f(&mut live)
    }

    pub fn plugin_boot(&mut self, game: &mut ServerGame<'_>) -> SdkResult<Vec<String>> {
        if self.booted {
            return Ok(Vec::new());
        }
        self.booted = true;
        self.load_player_index();
        self.with_live_server(game, |live| {
            let mut plugins = std::mem::take(live.runtime_mut().plugins_mut());
            let enabled = catch_unwind(AssertUnwindSafe(|| plugins.enable_all(live)));
            *live.runtime_mut().plugins_mut() = plugins;
            let enabled = match contain("boot", enabled) {
                Some(enabled) => enabled?,
                None => return Ok(Vec::new()),
            };
            let registered = catch_unwind(AssertUnwindSafe(|| {
                live.runtime_mut()
                    .lifecycle_mut()
                    .fire(LifecyclePhase::CommandsRegister)
            }));
            if let Some(registered) = contain("commands register", registered) {
                registered?;
            }
            log::info!(
                "enabled {} plugin(s): {}",
                enabled.len(),
                enabled.join(", ")
            );
            log::info!(
                "plugin commands registered: {}",
                live.runtime().commands().command_count()
            );
            Ok(enabled)
        })
    }

    /// Loads the persisted name -> UUID index into the SDK's offline player map, so a name
    /// still resolves after a restart.
    fn load_player_index(&mut self) {
        let dir = self.host.server().data_dir().to_path_buf();
        let index = player_index::PlayerIndex::load(&dir, self.host.server().logger());
        for (name, id) in index.entries() {
            self.host
                .server_mut()
                .add_offline_player(MockOfflinePlayer::new(id, Some(name.to_owned())));
        }
    }

    /// Persists the joining player's name -> UUID before the join listeners run.
    ///
    /// The index logs its own I/O failures: a join must never fail because its data dir is not
    /// writable.
    fn remember_join(&self, game: &ServerGame<'_>, player: PlayerId) {
        let Some((_, name)) = plugin_online_players(game)
            .into_iter()
            .find(|(uuid, _)| PlayerId::new(*uuid) == player)
        else {
            return;
        };
        let dir = self.host.server().data_dir().to_path_buf();
        let logger = self.host.server().logger();
        let mut index = player_index::PlayerIndex::load(&dir, logger);
        index.record(&name, player, logger);
    }

    /// Dev-reloads one plugin through the live host: snapshot, disable, re-enable, restore.
    pub fn plugin_reload(&mut self, game: &mut ServerGame<'_>, name: &str) -> SdkResult<()> {
        self.with_live_server(game, |live| {
            let mut plugins = std::mem::take(live.runtime_mut().plugins_mut());
            let reloaded = catch_unwind(AssertUnwindSafe(|| plugins.reload_plugin(name, live)));
            *live.runtime_mut().plugins_mut() = plugins;
            match contain("reload", reloaded) {
                Some(result) => result,
                None => Err(SdkError::PluginError(
                    "the plugin reload panicked".to_owned(),
                )),
            }
        })
    }

    pub fn plugin_shutdown(&mut self, game: &mut ServerGame<'_>) -> SdkResult<()> {
        if self.shutdown {
            return Ok(());
        }
        self.shutdown = true;
        self.with_live_server(game, |live| {
            let stopped = catch_unwind(AssertUnwindSafe(|| {
                live.runtime_mut()
                    .lifecycle_mut()
                    .fire(LifecyclePhase::Shutdown)
            }));
            if let Some(stopped) = contain("shutdown", stopped) {
                stopped?;
            }
            let mut plugins = std::mem::take(live.runtime_mut().plugins_mut());
            let disabled = catch_unwind(AssertUnwindSafe(|| plugins.disable_all(live)));
            *live.runtime_mut().plugins_mut() = plugins;
            match contain("shutdown", disabled) {
                Some(disabled) => disabled,
                None => Ok(()),
            }
        })
    }

    pub fn plugin_tick(&mut self, game: &mut ServerGame<'_>) {
        self.ticks = self.ticks.wrapping_add(1);
        let now = self.ticks;
        self.with_live_server(game, |live| {
            live.tick_folia();
            live.tick_scheduler(now);
        });
    }

    pub fn plugin_command(
        &mut self,
        game: &mut ServerGame<'_>,
        actor: &CommandActor,
        raw_line: &str,
        sink: &mut dyn MessageSink,
    ) -> SdkResult<CommandResult> {
        self.with_live_server(game, |live| {
            let commands = std::mem::take(live.runtime_mut().commands_mut());
            let result = catch_unwind(AssertUnwindSafe(|| {
                commands.dispatch(actor, live, raw_line, sink)
            }));
            *live.runtime_mut().commands_mut() = commands;
            match contain("command", result) {
                Some(result) => result,
                None => Err(SdkError::PluginError(
                    "the plugin command panicked".to_owned(),
                )),
            }
        })
    }

    pub fn plugin_block_break(
        &mut self,
        game: &mut ServerGame<'_>,
        event: &mut BlockBreakEvent,
    ) -> SdkResult<()> {
        let dispatched = self.with_live_server(game, |live| {
            let dispatched = catch_unwind(AssertUnwindSafe(|| live.dispatch_event(&mut *event)));
            contain("block break", dispatched).unwrap_or_else(|| {
                Err(SdkError::PluginError(
                    "the block break listener panicked".to_owned(),
                ))
            })
        });
        // Fail closed: a plugin pipeline that did not complete must never let the break through.
        if dispatched.is_err() {
            event.cancelled = true;
        }
        dispatched
    }

    pub fn plugin_player_interact(
        &mut self,
        game: &mut ServerGame<'_>,
        event: &mut PlayerInteractEvent,
    ) -> SdkResult<()> {
        let dispatched = self.with_live_server(game, |live| {
            let dispatched = catch_unwind(AssertUnwindSafe(|| live.dispatch_event(&mut *event)));
            contain("player interact", dispatched).unwrap_or_else(|| {
                Err(SdkError::PluginError(
                    "the player interact listener panicked".to_owned(),
                ))
            })
        });
        // Fail closed: a plugin pipeline that did not complete must never let the click through.
        if dispatched.is_err() {
            event.set_cancelled(true);
        }
        dispatched
    }

    pub fn plugin_player_join(
        &mut self,
        game: &mut ServerGame<'_>,
        event: &mut PlayerJoinEvent,
    ) -> SdkResult<()> {
        self.remember_join(game, event.player);
        // `PlayerJoinEvent` is not cancellable, so this is the observe path.
        self.with_live_server(game, |live| live.dispatch_event_observe(event))
    }

    /// Whether any enabled plugin listens for `E`. Hot engine paths must call this before
    /// building an event, so a server with no interested plugin pays one map lookup.
    pub fn event_listeners<E: 'static>(&self) -> bool {
        self.booted && self.host.runtime().event_bus().listener_count_for::<E>() > 0
    }

    pub fn dispatch_command(
        &mut self,
        game: &mut ServerGame<'_>,
        actor: &CommandActor,
        raw_line: &str,
        sink: &mut dyn MessageSink,
    ) -> SdkResult<CommandResult> {
        self.plugin_command(game, actor, raw_line, sink)
    }

    pub fn live_host(&self) -> &LiveServerHost {
        &self.host
    }

    pub fn live_host_mut(&mut self) -> &mut LiveServerHost {
        &mut self.host
    }

    pub fn runtime(&self) -> &PluginRuntime {
        self.host.runtime()
    }

    pub fn runtime_mut(&mut self) -> &mut PluginRuntime {
        self.host.runtime_mut()
    }

    pub fn backend(&self) -> &dyn LiveServerBackend {
        &self.host
    }

    pub fn backend_mut(&mut self) -> &mut dyn LiveServerBackend {
        &mut self.host
    }

    pub fn plugins(&self) -> &PluginManager {
        self.host.plugins()
    }

    pub fn plugins_mut(&mut self) -> &mut PluginManager {
        self.host.plugins_mut()
    }

    pub fn commands(&self) -> &sunrise_plugin_sdk::command::CommandDispatcher {
        self.host.commands()
    }

    pub fn commands_mut(&mut self) -> &mut sunrise_plugin_sdk::command::CommandDispatcher {
        self.host.commands_mut()
    }

    pub fn events(&self) -> &EventBus {
        self.host.event_bus()
    }

    pub fn events_mut(&mut self) -> &mut EventBus {
        self.host.event_bus_mut()
    }

    pub fn services(&self) -> &sunrise_plugin_sdk::plugin::ServiceRegistry {
        self.host.services()
    }

    pub fn services_mut(&mut self) -> &mut sunrise_plugin_sdk::plugin::ServiceRegistry {
        self.host.services_mut()
    }

    pub fn feedback(&self) -> &RecordingFeedbackSink {
        self.host.feedback()
    }

    pub fn feedback_mut(&mut self) -> &mut RecordingFeedbackSink {
        self.host.feedback_mut()
    }

    pub fn folia(&self) -> &TestFoliaScheduler {
        self.host.folia()
    }

    pub fn folia_mut(&mut self) -> &mut TestFoliaScheduler {
        self.host.folia_mut()
    }

    pub fn lifecycle(&self) -> &LifecycleEventManager {
        self.host.lifecycle()
    }

    pub fn lifecycle_mut(&mut self) -> &mut LifecycleEventManager {
        self.host.lifecycle_mut()
    }

    pub fn ban_list(&self) -> &BanList {
        self.host.ban_list()
    }

    pub fn ban_list_mut(&mut self) -> &mut BanList {
        self.host.ban_list_mut()
    }

    pub fn whitelist(&self) -> &Whitelist {
        self.host.whitelist()
    }

    pub fn whitelist_mut(&mut self) -> &mut Whitelist {
        self.host.whitelist_mut()
    }

    pub fn operators(&self) -> &OperatorList {
        self.host.operators()
    }

    pub fn operators_mut(&mut self) -> &mut OperatorList {
        self.host.operators_mut()
    }

    pub fn recipes(&self) -> &RecipeRegistry {
        self.host.recipes()
    }

    pub fn recipes_mut(&mut self) -> &mut RecipeRegistry {
        self.host.recipes_mut()
    }

    pub fn scoreboard(&self) -> &Scoreboard {
        self.host.scoreboard()
    }

    pub fn scoreboard_mut(&mut self) -> &mut Scoreboard {
        self.host.scoreboard_mut()
    }
}

impl<'g> ServerGame<'g> {
    /// Runs a plugin hook with the host detached, restoring it even if the plugin panics.
    fn with_plugin_host<R>(
        &mut self,
        fallback: impl FnOnce() -> R,
        hook: &str,
        f: impl FnOnce(&mut SunrisePluginHost, &mut ServerGame<'g>) -> R,
    ) -> R {
        let mut host = std::mem::take(&mut self.plugin_host);
        let result = catch_unwind(AssertUnwindSafe(|| f(&mut host, &mut *self)));
        self.plugin_host = host;
        match contain(hook, result) {
            Some(value) => value,
            None => fallback(),
        }
    }

    pub fn plugin_host(&self) -> &SunrisePluginHost {
        &self.plugin_host
    }

    pub fn plugin_host_mut(&mut self) -> &mut SunrisePluginHost {
        &mut self.plugin_host
    }

    pub fn plugin_boot(&mut self) -> SdkResult<Vec<String>> {
        self.with_plugin_host(
            || Ok(Vec::new()),
            "boot",
            |host, game| host.plugin_boot(game),
        )
    }

    pub fn plugin_shutdown(&mut self) -> SdkResult<()> {
        self.with_plugin_host(
            || Ok(()),
            "shutdown",
            |host, game| host.plugin_shutdown(game),
        )
    }

    pub fn plugin_tick(&mut self) {
        if !self.plugin_host.is_booted() {
            return;
        }
        self.with_plugin_host(|| (), "tick", |host, game| host.plugin_tick(game));
    }

    pub fn plugin_player_join(&mut self, event: &mut PlayerJoinEvent) -> SdkResult<()> {
        self.with_plugin_host(
            || Ok(()),
            "join",
            |host, game| host.plugin_player_join(game, event),
        )
    }

    /// Dispatches a cancellable engine event only when a plugin subscribed to it.
    ///
    /// Returns true when a plugin listened; the caller must then honour the event's
    /// cancelled flag. A listener fault or a broken dispatch pipeline cancels the event
    /// and returns true, so every `if plugin_dispatch(..) && event.cancelled` caller
    /// fails closed. Returns false when nobody listens.
    pub fn plugin_dispatch<E: Cancellable + 'static>(&mut self, event: &mut E) -> bool {
        if !self.plugin_host.event_listeners::<E>() {
            return false;
        }
        let dispatched = self.with_plugin_host(
            || {
                Err(SdkError::PluginError(
                    "the event listener panicked".to_owned(),
                ))
            },
            "event",
            |host, game| host.with_live_server(game, |live| live.dispatch_event(event)),
        );
        if dispatched.is_err() {
            event.set_cancelled(true);
        }
        true
    }

    /// Dispatches a notification-only engine event. A panicking listener is reported and
    /// skipped; the remaining siblings still run and the event is never cancelled.
    pub fn plugin_dispatch_notification<E: 'static>(&mut self, event: &mut E) -> bool {
        if !self.plugin_host.event_listeners::<E>() {
            return false;
        }
        self.with_plugin_host(
            || false,
            "event",
            |host, game| {
                host.with_live_server(game, |live| live.dispatch_event_observe(event).is_ok())
            },
        )
    }

    /// The SDK view of an engine block state, for plugin event payloads.
    pub fn plugin_block_state(&self, state: BlockStateId) -> BlockState {
        let name = &self.common.res.facts().get(state).name;
        BlockState::new(MaterialId::parse(name).unwrap_or(MaterialId::STONE))
    }

    /// The SDK view of the current dimension.
    pub fn plugin_world_id(&self) -> WorldId {
        WorldId::new(self.common.dim.id()).expect("a dimension id is a world key")
    }

    pub fn plugin_block_break(&mut self, event: &mut BlockBreakEvent) -> SdkResult<()> {
        let dispatched = self.with_plugin_host(
            || {
                Err(SdkError::PluginError(
                    "the block break listener panicked".to_owned(),
                ))
            },
            "block break",
            |host, game| host.plugin_block_break(game, &mut *event),
        );
        if dispatched.is_err() {
            event.cancelled = true;
        }
        dispatched
    }

    /// Dispatches a live `PlayerInteractEvent` for a guest's click; true when a plugin
    /// cancelled the block interaction, so the caller skips the vanilla use.
    pub fn plugin_player_interact(
        &mut self,
        conn: u32,
        action: InteractAction,
        hand: Hand,
        pos: [i32; 3],
        face: [i32; 3],
    ) -> bool {
        let Some(guest) = self
            .server
            .lan
            .as_ref()
            .and_then(|host| host.hub.guests.iter().find(|guest| guest.conn == conn))
        else {
            return false;
        };
        let held = match hand {
            Hand::Main => guest.inventory.get(guest.selected).and_then(Option::as_ref),
            Hand::Off => guest.offhand.as_ref(),
        };
        let item = held.and_then(|stack| {
            let amount = u8::try_from(stack.count.min(99)).ok().filter(|n| *n > 0)?;
            ItemStack::new(MaterialId::parse(&stack.item).ok()?, amount).ok()
        });
        let block_face = match face {
            [0, -1, 0] => BlockFace::Down,
            [0, 1, 0] => BlockFace::Up,
            [0, 0, -1] => BlockFace::North,
            [0, 0, 1] => BlockFace::South,
            [-1, 0, 0] => BlockFace::West,
            _ => BlockFace::East,
        };
        let mut event = PlayerInteractEvent {
            player: PlayerId::new(guest.uuid),
            world: WorldId::new(self.common.dim.id()).expect("a dimension id is a world key"),
            action,
            hand: match hand {
                Hand::Main => EquipmentSlot::Hand,
                Hand::Off => EquipmentSlot::OffHand,
            },
            clicked_block: Some(BlockPos::new(pos[0], pos[1], pos[2])),
            block_face: Some(block_face),
            item,
            use_interacted_block: EventResult::Default,
            use_item_in_hand: EventResult::Default,
        };
        let dispatched = self.with_plugin_host(
            || {
                Err(SdkError::PluginError(
                    "the player interact listener panicked".to_owned(),
                ))
            },
            "player interact",
            |host, game| host.plugin_player_interact(game, &mut event),
        );
        if dispatched.is_err() {
            event.set_cancelled(true);
        }
        event.is_cancelled()
    }

    pub fn plugin_command(
        &mut self,
        actor: &CommandActor,
        raw_line: &str,
        sink: &mut dyn MessageSink,
    ) -> SdkResult<CommandResult> {
        self.with_plugin_host(
            || {
                Err(SdkError::PluginError(
                    "the plugin command panicked".to_owned(),
                ))
            },
            "command",
            |host, game| host.plugin_command(game, actor, raw_line, sink),
        )
    }

    /// The engine command path's plugin pass: None when no plugin owns the label.
    pub fn run_plugin_command(&mut self, command: &str) -> Option<bool> {
        if !self.plugin_host.is_booted() || self.plugin_host.commands().command_count() == 0 {
            return None;
        }
        let actor = self.plugin_command_actor();
        let mut sink = VecMessageSink::new();
        let result = match self.plugin_command(&actor, command, &mut sink) {
            Ok(result) => result,
            Err(SdkError::CommandNotFound(_)) => return None,
            Err(error) => {
                self.command_failure(Text::literal(error.to_string()));
                return Some(false);
            }
        };
        // A handler that already spoke through the sink owns its reply.
        let mut replies = sink.messages().to_vec();
        if replies.is_empty() {
            let text = match &result {
                CommandResult::Ok(Some(text))
                | CommandResult::Usage(text)
                | CommandResult::Error(text)
                | CommandResult::Denied(text) => Some(text.as_str()),
                CommandResult::Ok(None) => None,
                _ => None,
            };
            if let Some(text) = text {
                replies.extend(
                    text.lines()
                        .map(str::to_owned)
                        .filter(|line| !line.is_empty()),
                );
            }
        }
        let failed = !result.is_ok();
        for line in replies {
            let line = Text::literal(line);
            if failed {
                self.command_failure(line);
            } else {
                self.feedback_unbroadcast(line);
            }
        }
        Some(!failed)
    }

    fn plugin_command_actor(&self) -> CommandActor {
        if let Some(conn) = self.server.lan_acting
            && let Some(guest) = self
                .server
                .lan
                .as_ref()
                .and_then(|host| host.hub.guest(conn))
        {
            let location = WorldId::new(guest.dimension.clone()).ok().map(|world| {
                Location::new(
                    world,
                    guest.position[0],
                    guest.position[1],
                    guest.position[2],
                    guest.yaw,
                    guest.pitch,
                )
            });
            return CommandActor::player(
                PlayerRef::new(PlayerId::new(guest.uuid), guest.name.clone()),
                location,
            );
        }
        CommandActor::console()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};

    use sunrise_level::containers::BlockEntity;
    use sunrise_plugin_sdk::command::{CommandContext, CommandHandler, CommandSpec};
    use sunrise_plugin_sdk::environment::{Difficulty, WeatherState, WorldBorder};
    use sunrise_plugin_sdk::event::EventPriority;
    use sunrise_plugin_sdk::feedback::FeedbackEvent;
    use sunrise_plugin_sdk::identity::PlayerId;
    use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
    use sunrise_plugin_sdk::manager::Plugin;
    use sunrise_plugin_sdk::pdc::{NamespacedKey, PdcValue};
    use sunrise_plugin_sdk::permission::{MapPermissionProvider, Tristate};
    use sunrise_plugin_sdk::plugin::{CommandResult, PluginMeta};
    use sunrise_plugin_sdk::spatial::{BlockPos, ChunkPos, Location};
    use sunrise_plugin_sdk::world::BlockState;
    use sunrise_plugin_sdk::world_services::{BoundingBox, GameMode};
    use sunrise_protocol::packets::configuration::ClientInformation;
    use sunrise_sim::lan::{Joined, Out, PlayerSender, guest::Guest};
    use sunrise_world::chunk::BlockState as GameBlockState;
    use sunrise_world::registry::BlockStateId;

    use super::*;
    use crate::game::ServerRunOutcome;
    use crate::game::native_guest_turn_tests::{with_guests, with_resident_guests};
    use crate::game::protection_demo::{PERIOD_TICKS, ProtectionDemoPlugin, ProtectionState};

    fn push_guest(game: &mut ServerGame<'_>, conn: u32, name: &str) -> mpsc::Receiver<Out> {
        game.server.next_entity = game.server.next_entity.max(conn);
        let (tx, rx) = mpsc::channel();
        let mut guest = Guest::new(
            Joined {
                conn,
                uuid: u128::from(conn),
                name: name.to_owned(),
                properties: Vec::new(),
                info: ClientInformation::new(8),
                brand: String::new(),
                sender: PlayerSender::new(tx, Arc::new(AtomicUsize::new(0))),
                latency: Arc::new(AtomicI32::new(0)),
                address: "127.0.0.1:1".parse().unwrap(),
                expected: false,
            },
            conn as i32,
            [3.0, 64.0, 5.0],
            10,
        );
        guest.placed = true;
        game.server
            .lan
            .as_mut()
            .expect("fixture hub")
            .hub
            .guests
            .push(guest);
        rx
    }

    fn read_player<R>(
        host: &mut SunrisePluginHost,
        game: &mut ServerGame<'_>,
        id: PlayerId,
        f: impl FnOnce(&mut dyn Player) -> R,
    ) -> R {
        host.with_live_server(game, |live| {
            let mut out = None;
            let mut f = Some(f);
            assert!(live.with_player(id, &mut |player| {
                out = f.take().map(|f| f(player));
            }));
            out.expect("player reached")
        })
    }

    #[test]
    fn with_player_reads_live_guest_state() {
        with_guests(|game| {
            game.server
                .lan
                .as_mut()
                .unwrap()
                .hub
                .guests
                .update_connection(12, |guest| {
                    guest.health = 7.5;
                    guest.food = 3;
                    guest.game_mode = 1;
                    guest.xp_level = 9;
                })
                .unwrap();
            let mut host = SunrisePluginHost::new();
            let (health, food, mode, level) =
                read_player(&mut host, game, PlayerId::new(12), |player| {
                    (
                        player.health(),
                        player.food_level(),
                        player.game_mode(),
                        player.exp_level(),
                    )
                });
            assert_eq!(health, 7.5);
            assert_eq!(food, 3);
            assert_eq!(mode, GameMode::Creative);
            assert_eq!(level, 9);
        });
    }

    #[test]
    fn with_player_writes_are_visible_after_the_call() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            read_player(&mut host, game, PlayerId::new(12), |player| {
                player.set_food_level(6);
                player.set_game_mode(GameMode::Adventure);
                let diamond = ItemStack::new(MaterialId::minecraft("diamond").unwrap(), 5).unwrap();
                let leftover = player.inventory_mut().add_item(diamond, 64);
                assert!(leftover.is_none());
            });
            let (food, mode, slot) = read_player(&mut host, game, PlayerId::new(12), |player| {
                (
                    player.food_level(),
                    player.game_mode(),
                    player
                        .inventory()
                        .get(0)
                        .unwrap()
                        .map(|stack| (stack.material.to_string(), stack.amount)),
                )
            });
            assert_eq!(food, 6);
            assert_eq!(mode, GameMode::Adventure);
            assert_eq!(slot, Some(("minecraft:diamond".to_owned(), 5)));

            let guest = game.server.lan.as_ref().unwrap().hub.guest(12).unwrap();
            assert_eq!(guest.food, 6);
            assert_eq!(guest.game_mode, 2);
            let stack = guest.inventory[0].as_ref().unwrap();
            assert_eq!(&*stack.item, "minecraft:diamond");
            assert_eq!(stack.count, 5);
        });
    }

    #[test]
    fn with_player_unknown_id_returns_false_without_calling() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            host.with_live_server(game, |live| {
                let mut called = false;
                let found = live.with_player(PlayerId::new(999), &mut |_player| called = true);
                assert!(!found);
                assert!(!called);
            });
        });
    }

    #[test]
    fn with_player_resolves_a_dead_but_online_guest() {
        with_guests(|game| {
            game.server
                .lan
                .as_mut()
                .unwrap()
                .hub
                .guests
                .update_connection(12, |guest| {
                    guest.dead = true;
                    guest.health = 0.0;
                })
                .unwrap();
            let mut host = SunrisePluginHost::new();
            let (name, health, online) =
                read_player(&mut host, game, PlayerId::new(12), |player| {
                    (
                        player.name().to_owned(),
                        player.health(),
                        player.is_online(),
                    )
                });
            assert_eq!(name, "guest12");
            assert_eq!(health, 0.0);
            assert!(online);
        });
    }

    #[test]
    fn online_players_ids_and_name_lookup_agree() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            host.with_live_server(game, |live| {
                let players = live.online_players();
                let ids = live.online_player_ids();
                assert_eq!(ids, vec![PlayerId::new(12), PlayerId::new(13)]);
                assert_eq!(
                    players,
                    vec![
                        PlayerRef::new(PlayerId::new(12), "guest12"),
                        PlayerRef::new(PlayerId::new(13), "guest13"),
                    ]
                );
                assert_eq!(live.player_by_name("GUEST13"), Some(PlayerId::new(13)));
                assert_eq!(live.player_by_name("missing"), None);
            });
        });
    }

    struct MessagePlugin {
        meta: PluginMeta,
    }

    impl Plugin for MessagePlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            ctx.server().with_player(PlayerId::new(21), &mut |player| {
                player.send_component(&Component::text("hello joiner"));
            });
            ctx.server().broadcast(&Component::text("hello everyone"));
            Ok(())
        }
    }

    #[test]
    fn plugin_join_hook_sends_to_the_live_guest() {
        with_guests(|game| {
            let rx = push_guest(game, 21, "joiner");
            let mut host = SunrisePluginHost::new();
            host.plugins_mut()
                .register(Box::new(MessagePlugin {
                    meta: PluginMeta::new("messages", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                }))
                .unwrap();
            host.plugin_boot(game).unwrap();

            let mut packets = Vec::new();
            while let Ok(bytes) = rx.try_recv() {
                packets.push(bytes);
            }
            assert!(packets.len() >= 2, "the guest received both messages");
        });
    }

    struct CommandPlugin {
        meta: PluginMeta,
        command: &'static str,
        error: Arc<Mutex<Option<String>>>,
    }

    impl CommandPlugin {
        fn new(name: &str, command: &'static str) -> Self {
            Self {
                meta: PluginMeta::new(name, "1.0.0")
                    .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                command,
                error: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl Plugin for CommandPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            fn ok(
                _ctx: &CommandContext<'_>,
                _server: &mut dyn ServerContext,
                _sink: &mut dyn MessageSink,
            ) -> CommandResult {
                CommandResult::Ok(None)
            }
            let handler: CommandHandler = Box::new(ok);
            if let Err(error) = ctx.register_command(CommandSpec::new(self.command), handler) {
                *self.error.lock().unwrap() = Some(error.to_string());
            }
            Ok(())
        }
    }

    #[test]
    fn rogue_plugin_cannot_replace_another_plugins_command() {
        with_guests(|game| {
            let economy = CommandPlugin::new("economy", "pay");
            let rogue = CommandPlugin::new("rogue", "pay");
            let economy_error = Arc::clone(&economy.error);
            let rogue_error = Arc::clone(&rogue.error);
            let mut host = SunrisePluginHost::new();
            host.plugins_mut().register(Box::new(economy)).unwrap();
            host.plugins_mut().register(Box::new(rogue)).unwrap();
            host.plugin_boot(game).unwrap();

            assert!(economy_error.lock().unwrap().is_none());
            let message = rogue_error
                .lock()
                .unwrap()
                .clone()
                .expect("the rogue was refused");
            assert!(
                message.contains("already owned by plugin 'economy'"),
                "{message}"
            );
            assert_eq!(host.commands().command_count(), 1);
        });
    }

    #[test]
    fn schedule_and_services_are_reachable_from_the_context() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            host.with_live_server(game, |live| {
                assert_eq!(live.dispatch_depth(), 0);
                live.enter_dispatch().unwrap();
                assert_eq!(live.dispatch_depth(), 1);
                live.exit_dispatch();
                assert_eq!(live.dispatch_depth(), 0);
                assert!(live.services().get::<u8>().is_none());
                assert_eq!(live.data_dir(), Path::new("plugins"));
            });
        });
    }

    struct LifecyclePlugin {
        meta: PluginMeta,
        enables: Arc<AtomicUsize>,
        disables: Arc<AtomicUsize>,
    }

    impl Plugin for LifecyclePlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, _ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            self.enables.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn on_disable(&mut self, _ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            self.disables.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn the_server_lifecycle_boots_plugins_once_and_shuts_them_down_once() {
        with_guests(|game| {
            let enables = Arc::new(AtomicUsize::new(0));
            let disables = Arc::new(AtomicUsize::new(0));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(LifecyclePlugin {
                    meta: PluginMeta::new("lifecycle", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    enables: Arc::clone(&enables),
                    disables: Arc::clone(&disables),
                }))
                .unwrap();

            game.run_server_lifecycle(false, |_| Ok(ServerRunOutcome::Orderly))
                .unwrap();
            assert_eq!(enables.load(Ordering::SeqCst), 1);
            assert_eq!(disables.load(Ordering::SeqCst), 1);

            game.plugin_boot().unwrap();
            game.plugin_shutdown().unwrap();
            assert_eq!(enables.load(Ordering::SeqCst), 1);
            assert_eq!(disables.load(Ordering::SeqCst), 1);
        });
    }

    struct JoinPlugin {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<u128>>>,
    }

    impl Plugin for JoinPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, _server| {
                seen.lock().unwrap().push(event.player.as_u128());
            });
            Ok(())
        }
    }

    #[test]
    fn the_engine_join_path_fires_a_plugin_join_listener() {
        with_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(JoinPlugin {
                    meta: PluginMeta::new("watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();

            game.lan_guest_joined(12, &[], [3.0, 64.0, 5.0], None);
            assert_eq!(*seen.lock().unwrap(), [12]);
        });
    }

    struct HealPlugin {
        meta: PluginMeta,
    }

    impl Plugin for HealPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let handler: CommandHandler = Box::new(|_ctx, server, _sink| {
                if server.with_player(PlayerId::new(12), &mut |player| {
                    player.set_food_level(20);
                }) {
                    CommandResult::Ok(None)
                } else {
                    CommandResult::Error("guest 12 is offline".to_owned())
                }
            });
            ctx.register_command(CommandSpec::new("healtest"), handler)
        }
    }

    #[test]
    fn a_plugin_command_runs_through_the_engine_and_mutates_the_player() {
        with_guests(|game| {
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(HealPlugin {
                    meta: PluginMeta::new("healer", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            game.server
                .lan
                .as_mut()
                .unwrap()
                .hub
                .guests
                .update_connection(12, |guest| guest.food = 4)
                .unwrap();

            let handled = game
                .as_guest(12, |game| game.run_command("healtest"))
                .unwrap();
            assert!(handled);
            let food = game
                .server
                .lan
                .as_ref()
                .unwrap()
                .hub
                .guest(12)
                .unwrap()
                .food;
            assert_eq!(food, 20);

            assert!(
                !game
                    .as_guest(12, |game| game.run_command("definitelynotacommand"))
                    .unwrap()
            );
        });
    }

    struct TickPlugin {
        meta: PluginMeta,
        ticks: Arc<AtomicUsize>,
    }

    impl Plugin for TickPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let ticks = Arc::clone(&self.ticks);
            let owner = ctx.folia_owner();
            ctx.server().global_scheduler_mut().run_at_fixed_rate(
                owner,
                1,
                1,
                Box::new(move |_server, _handle| {
                    ticks.fetch_add(1, Ordering::SeqCst);
                }),
            )?;
            Ok(())
        }
    }

    #[test]
    fn engine_ticks_advance_plugin_scheduler_tasks() {
        with_guests(|game| {
            let ticks = Arc::new(AtomicUsize::new(0));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(TickPlugin {
                    meta: PluginMeta::new("ticker", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    ticks: Arc::clone(&ticks),
                }))
                .unwrap();
            game.plugin_boot().unwrap();

            for _ in 0..3 {
                game.tick_server(false).unwrap();
            }
            assert_eq!(ticks.load(Ordering::SeqCst), 3);
        });
    }

    struct BombPlugin {
        meta: PluginMeta,
        armed: Arc<AtomicBool>,
    }

    impl Plugin for BombPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let armed = Arc::clone(&self.armed);
            ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |_event, _server| {
                if armed.swap(false, Ordering::SeqCst) {
                    panic!("the join listener panicked");
                }
            });
            let handler: CommandHandler = Box::new(|_ctx, server, _sink| {
                if server.with_player(PlayerId::new(12), &mut |player| {
                    player.set_food_level(7);
                }) {
                    CommandResult::Ok(None)
                } else {
                    CommandResult::Error("guest 12 is offline".to_owned())
                }
            });
            ctx.register_command(CommandSpec::new("bombtest"), handler)
        }
    }

    #[test]
    fn a_panicking_hook_leaves_the_plugin_runtime_intact() {
        with_guests(|game| {
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(BombPlugin {
                    meta: PluginMeta::new("bomb", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    armed: Arc::new(AtomicBool::new(true)),
                }))
                .unwrap();
            game.plugin_boot().unwrap();

            game.lan_guest_joined(12, &[], [3.0, 64.0, 5.0], None);

            assert!(game.plugin_host().is_booted());
            assert_eq!(game.plugin_host().plugins().enabled_plugins(), ["bomb"]);
            assert_eq!(game.plugin_host().commands().command_count(), 1);

            game.lan_guest_joined(13, &[], [3.0, 64.0, 5.0], None);
            assert!(
                game.as_guest(12, |game| game.run_command("bombtest"))
                    .unwrap()
            );
            let food = game
                .server
                .lan
                .as_ref()
                .unwrap()
                .hub
                .guest(12)
                .unwrap()
                .food;
            assert_eq!(food, 7);
            game.tick_server(false).unwrap();
        });
    }

    struct BreakBombPlugin {
        meta: PluginMeta,
        armed: Arc<AtomicBool>,
    }

    impl Plugin for BreakBombPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let armed = Arc::clone(&self.armed);
            ctx.subscribe::<BlockBreakEvent>(EventPriority::Normal, move |_event, _server| {
                if armed.swap(false, Ordering::SeqCst) {
                    panic!("the block break listener panicked");
                }
            });
            Ok(())
        }
    }

    #[test]
    fn a_panicking_block_break_listener_cancels_the_break() {
        with_guests(|game| {
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(BreakBombPlugin {
                    meta: PluginMeta::new("break-bomb", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    armed: Arc::new(AtomicBool::new(true)),
                }))
                .unwrap();
            game.plugin_boot().unwrap();

            let mut event = BlockBreakEvent {
                pos: BlockPos::new(3, 64, 5),
                world: WorldId::new("minecraft:overworld").unwrap(),
                block: BlockState::new(MaterialId::minecraft("stone").unwrap()),
                player: PlayerId::new(12),
                drop_items: true,
                exp_to_drop: 0,
                cancelled: false,
            };
            assert!(game.plugin_block_break(&mut event).is_err());
            assert!(event.cancelled, "a panicking listener fails closed");
            assert!(
                game.plugin_host().is_booted(),
                "the host survives the panic"
            );
        });
    }

    #[test]
    fn a_panicking_block_break_listener_leaves_the_block_in_place() {
        with_resident_guests(|game| {
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(BreakBombPlugin {
                    meta: PluginMeta::new("break-bomb", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    armed: Arc::new(AtomicBool::new(true)),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            set_creative(game, 12);
            let stone = place_stone(game, [3, 64, 5]);

            let broke = game
                .as_guest(12, |game| game.player_break_block([3, 64, 5], None))
                .unwrap()
                .unwrap();

            assert!(!broke, "a panicking listener blocks the break");
            assert_eq!(
                game.common.world.block(3, 64, 5),
                stone,
                "the mutation never reaches the world"
            );
            assert!(game.plugin_host().is_booted());
        });
    }

    struct JoinPanicPlugin {
        meta: PluginMeta,
        sibling_runs: Arc<AtomicUsize>,
    }

    impl Plugin for JoinPanicPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            ctx.subscribe::<PlayerJoinEvent>(EventPriority::Lowest, |_event, _server| {
                panic!("the join listener panicked");
            });
            let sibling_runs = Arc::clone(&self.sibling_runs);
            ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |_event, _server| {
                sibling_runs.fetch_add(1, Ordering::SeqCst);
            });
            Ok(())
        }
    }

    #[test]
    fn a_panicking_notification_listener_does_not_cancel() {
        with_guests(|game| {
            let sibling_runs = Arc::new(AtomicUsize::new(0));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(JoinPanicPlugin {
                    meta: PluginMeta::new("join-panic", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    sibling_runs: Arc::clone(&sibling_runs),
                }))
                .unwrap();
            game.plugin_boot().unwrap();

            let mut event = PlayerJoinEvent {
                player: PlayerId::new(12),
                join_message: None,
            };

            assert!(
                game.plugin_player_join(&mut event).is_ok(),
                "a notification fault is reported without failing the hook"
            );
            assert_eq!(
                sibling_runs.load(Ordering::SeqCst),
                1,
                "the remaining notification listeners still run"
            );
            assert!(game.plugin_host().is_booted());
        });
    }

    #[test]
    fn a_panicking_forwarded_task_releases_its_entry() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                live.global_scheduler_mut()
                    .run(
                        owner,
                        Box::new(|_server: &mut dyn ServerContext| {
                            panic!("the forwarded task panicked");
                        }),
                    )
                    .expect("the panicking task schedules");
            });

            tick_live(&mut host, game, 1);

            host.with_live_server(game, |live| {
                assert_eq!(
                    live.cancel_plugin("facade"),
                    0,
                    "the panicking job released its entry"
                );
            });
        });
    }

    #[test]
    fn with_world_runs_known_ids_and_skips_unknown() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let overworld = WorldId::new("minecraft:overworld").unwrap();
            host.with_live_server(game, |live| {
                let mut calls = 0;
                assert!(live.with_world(&overworld, &mut |world| {
                    calls += 1;
                    assert_eq!(world.id(), &overworld);
                }));
                let unknown = WorldId::new("minecraft:nowhere").unwrap();
                assert!(!live.with_world(&unknown, &mut |_world| calls += 1));
                assert_eq!(calls, 1);
            });
        });
    }

    #[test]
    fn block_writes_through_the_view_are_visible_to_the_engine() {
        with_resident_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let overworld = WorldId::new("minecraft:overworld").unwrap();
            let stone = BlockState::new(MaterialId::minecraft("stone").unwrap());
            let pos = BlockPos::new(3, 64, 5);
            host.with_live_server(game, |live| {
                live.with_world(&overworld, &mut |world| {
                    assert!(world.is_chunk_loaded(ChunkPos::new(0, 0)));
                    assert_eq!(world.get_block(pos).material, MaterialId::AIR);
                    world.set_block(pos, stone.clone()).unwrap();
                });
                live.with_world(&overworld, &mut |world| {
                    assert_eq!(world.get_block(pos), stone);
                });
            });
            let expected = game
                .common
                .pack
                .assets
                .registry
                .resolve(&GameBlockState {
                    name: "minecraft:stone".into(),
                    properties: Default::default(),
                })
                .unwrap();
            assert_eq!(game.common.world.block(3, 64, 5), expected);
        });
    }

    #[test]
    fn world_state_writes_are_reflected_by_the_game() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let overworld = WorldId::new("minecraft:overworld").unwrap();
            let border = WorldBorder::new(10.0, -20.0, 500.0, 0.5, 3.0, 7, 120).unwrap();
            host.with_live_server(game, |live| {
                live.with_world(&overworld, &mut |world| {
                    world.set_time(6000);
                    world.set_weather(WeatherState::Rain {
                        duration_ticks: 200,
                    });
                    world.set_difficulty(Difficulty::Hard);
                    world.set_world_border(border);
                });
                live.with_world(&overworld, &mut |world| {
                    assert_eq!(world.time(), 6000);
                    assert_eq!(
                        world.weather(),
                        WeatherState::Rain {
                            duration_ticks: 200
                        }
                    );
                    assert_eq!(world.difficulty(), Difficulty::Hard);
                    assert_eq!(world.world_border().size(), 500.0);
                });
            });
            assert_eq!(game.common.world.day_time, 6000);
            assert!(game.common.world.weather.raining);
            assert_eq!(game.common.world.weather.rain_time, 200);
            assert_eq!(game.common.ui.difficulty, 3);
            assert_eq!(game.common.border.center(), [10.0, -20.0]);
            assert_eq!(game.common.border.size(), 500.0);
        });
    }

    #[test]
    fn spawned_entities_are_observed_listed_and_removed() {
        with_resident_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let overworld = WorldId::new("minecraft:overworld").unwrap();
            let kind = NamespacedKey::minecraft("zombie").unwrap();
            let location = Location::new(overworld.clone(), 3.5, 64.0, 5.5, 0.0, 0.0);
            host.with_live_server(game, |live| {
                live.with_world(&overworld, &mut |world| {
                    let id = world.spawn_entity(kind.clone(), location.clone()).unwrap();
                    let mut seen = None;
                    assert!(world.with_entity(id, &mut |entity| {
                        seen = Some(entity.kind().clone());
                    }));
                    assert_eq!(seen, Some(kind.clone()));
                    assert!(world.with_living_entity(id, &mut |entity| {
                        assert!(entity.health() > 0.0);
                    }));
                    let bounds = BoundingBox::new(BlockPos::new(2, 63, 4), BlockPos::new(5, 67, 7));
                    assert!(
                        world
                            .entities_in_box(&bounds)
                            .iter()
                            .any(|snapshot| snapshot.id == id.as_u64())
                    );
                    assert!(world.remove_entity(id));
                    assert!(!world.with_entity(id, &mut |_entity| {}));
                    assert!(
                        !world
                            .entities_in_box(&bounds)
                            .iter()
                            .any(|snapshot| snapshot.id == id.as_u64())
                    );
                });
            });
        });
    }

    #[test]
    fn block_entity_data_round_trips_through_the_view() {
        with_resident_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let overworld = WorldId::new("minecraft:overworld").unwrap();
            let state = game
                .common
                .pack
                .assets
                .registry
                .resolve(&GameBlockState {
                    name: "minecraft:chest".into(),
                    properties: Default::default(),
                })
                .unwrap();
            game.common.world.set(3, 64, 5, state).unwrap();
            game.common
                .world
                .block_entities
                .insert((3, 64, 5), BlockEntity::Chest(vec![None; 27]));
            let key = NamespacedKey::parse("sunrise:flag").unwrap();
            host.with_live_server(game, |live| {
                live.with_world(&overworld, &mut |world| {
                    let mut wrote = false;
                    assert!(
                        world.with_block_entity(BlockPos::new(3, 64, 5), &mut |pdc| {
                            pdc.set(key.clone(), PdcValue::String("yes".to_owned()));
                            wrote = true;
                        })
                    );
                    assert!(wrote);
                });
                live.with_world(&overworld, &mut |world| {
                    let mut read = None;
                    assert!(
                        world.with_block_entity(BlockPos::new(3, 64, 5), &mut |pdc| {
                            read = pdc.get_string(&key).map(str::to_owned);
                        })
                    );
                    assert_eq!(read.as_deref(), Some("yes"));
                });
            });
        });
    }

    #[test]
    fn world_ids_match_the_engines_dimensions() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            host.with_live_server(game, |live| {
                let ids: Vec<String> = live
                    .world_ids()
                    .into_iter()
                    .map(|world| world.as_str().to_owned())
                    .collect();
                let expected: Vec<String> = Dim::all()
                    .into_iter()
                    .map(|dim| dim.id().to_owned())
                    .collect();
                assert_eq!(ids, expected);
            });
        });
    }

    fn register_protection(game: &mut ServerGame<'_>) -> ProtectionState {
        let plugin = ProtectionDemoPlugin::new();
        let state = plugin.state();
        game.plugin_host_mut()
            .plugins_mut()
            .register(Box::new(plugin))
            .unwrap();
        state
    }

    fn allow_protect_command(game: &mut ServerGame<'_>, players: &[u32]) {
        let mut provider = MapPermissionProvider::new();
        for player in players {
            provider.set(
                PlayerId::new(u128::from(*player)),
                "protection.toggle",
                Tristate::True,
            );
        }
        game.plugin_host_mut()
            .live_host_mut()
            .server_mut()
            .set_permission_provider(Box::new(provider));
    }

    fn set_creative(game: &mut ServerGame<'_>, conn: u32) {
        game.server
            .lan
            .as_mut()
            .unwrap()
            .hub
            .guests
            .update_connection(conn, |guest| guest.game_mode = 1)
            .unwrap();
    }

    fn place_stone(game: &mut ServerGame<'_>, pos: [i32; 3]) -> BlockStateId {
        let stone = game
            .common
            .pack
            .assets
            .registry
            .resolve(&GameBlockState {
                name: "minecraft:stone".into(),
                properties: Default::default(),
            })
            .unwrap();
        game.common
            .world
            .set(pos[0], pos[1], pos[2], stone)
            .unwrap();
        stone
    }

    #[test]
    fn protection_demo_join_listener_greets_the_live_guest() {
        with_guests(|game| {
            let state = register_protection(game);
            game.plugin_boot().unwrap();
            let rx = push_guest(game, 21, "joiner");

            game.lan_guest_joined(21, &[], [3.0, 64.0, 5.0], None);

            assert_eq!(state.joins(), [PlayerId::new(21)]);
            assert!(
                rx.try_iter().count() >= 1,
                "the guest received the join message"
            );
        });
    }

    #[test]
    fn protection_demo_toggles_for_permitted_players_and_denies_others() {
        with_guests(|game| {
            let state = register_protection(game);
            allow_protect_command(game, &[12]);
            game.plugin_boot().unwrap();
            let op = PlayerId::new(12);

            assert!(
                game.as_guest(12, |game| game.run_command("protect"))
                    .unwrap()
            );
            assert!(state.is_protected(op));
            assert!(
                matches!(
                    game.plugin_host().feedback().events().last(),
                    Some(FeedbackEvent::ActionBar { player, text })
                        if *player == op && text.to_plain_text() == "Protection enabled"
                ),
                "the toggle reached the action bar"
            );

            assert!(
                !game
                    .as_guest(12, |game| game.run_command("protect maybe"))
                    .unwrap()
            );
            assert!(state.is_protected(op), "a bad argument does not toggle");

            assert!(
                game.as_guest(12, |game| game.run_command("protect"))
                    .unwrap()
            );
            assert!(!state.is_protected(op));

            assert!(
                !game
                    .as_guest(13, |game| game.run_command("protect"))
                    .unwrap()
            );
            assert!(!state.is_protected(PlayerId::new(13)));

            let actor = CommandActor::player(PlayerRef::new(PlayerId::new(13), "guest13"), None);
            let mut sink = VecMessageSink::new();
            let error = game
                .plugin_command(&actor, "protect", &mut sink)
                .unwrap_err();
            assert_eq!(
                error,
                SdkError::PermissionDenied {
                    node: "protection.toggle".to_owned()
                }
            );
            assert!(
                sink.messages()
                    .iter()
                    .any(|message| message.contains("protection.toggle"))
            );
        });
    }

    #[test]
    fn protection_demo_block_break_is_cancelled_only_while_protected() {
        with_resident_guests(|game| {
            let state = register_protection(game);
            allow_protect_command(game, &[12]);
            game.plugin_boot().unwrap();
            set_creative(game, 12);
            let stone = place_stone(game, [3, 64, 5]);

            assert!(
                game.as_guest(12, |game| game.run_command("protect"))
                    .unwrap()
            );
            assert!(state.is_protected(PlayerId::new(12)));
            let blocked = game
                .as_guest(12, |game| game.player_break_block([3, 64, 5], None))
                .unwrap()
                .unwrap();
            assert!(!blocked, "a protected player cannot break blocks");
            assert_eq!(game.common.world.block(3, 64, 5), stone);

            assert!(
                game.as_guest(12, |game| game.run_command("protect"))
                    .unwrap()
            );
            assert!(!state.is_protected(PlayerId::new(12)));
            let broke = game
                .as_guest(12, |game| game.player_break_block([3, 64, 5], None))
                .unwrap()
                .unwrap();
            assert!(broke, "an unprotected player breaks the same block");
            assert_ne!(game.common.world.block(3, 64, 5), stone);
        });
    }

    #[test]
    fn protection_demo_periodic_task_ticks_on_the_server_clock() {
        with_guests(|game| {
            let state = register_protection(game);
            game.plugin_boot().unwrap();
            assert_eq!(state.periodic_ticks(), 0);

            for _ in 0..(PERIOD_TICKS - 1) {
                game.tick_server(false).unwrap();
            }
            assert_eq!(state.periodic_ticks(), 0);
            assert_eq!(state.boot_probes(), 1, "the handle submission ran once");

            game.tick_server(false).unwrap();
            assert_eq!(state.periodic_ticks(), 1);

            for _ in 0..PERIOD_TICKS {
                game.tick_server(false).unwrap();
            }
            assert_eq!(state.periodic_ticks(), 2);
        });
    }

    #[test]
    fn protection_demo_shutdown_unregisters_the_command_and_stops_tasks() {
        with_guests(|game| {
            let state = register_protection(game);
            game.plugin_boot().unwrap();
            state.set_protected(PlayerId::new(12), true);
            let task = state.task_id().expect("the repeating task was scheduled");
            assert_eq!(game.plugin_host().commands().command_count(), 1);

            game.plugin_shutdown().unwrap();

            assert_eq!(state.disables(), 1);
            assert_eq!(game.plugin_host().commands().command_count(), 0);
            assert!(game.plugin_host().folia().task_state(task).is_none());

            let before = state.periodic_ticks();
            for _ in 0..PERIOD_TICKS {
                game.plugin_host_mut().tick_folia();
            }
            assert_eq!(state.periodic_ticks(), before);
            assert_eq!(game.run_plugin_command("protect"), None);

            let mut event = BlockBreakEvent {
                pos: BlockPos::new(3, 64, 5),
                world: WorldId::new("minecraft:overworld").unwrap(),
                block: BlockState::new(MaterialId::minecraft("stone").unwrap()),
                player: PlayerId::new(12),
                drop_items: true,
                exp_to_drop: 0,
                cancelled: false,
            };
            game.plugin_block_break(&mut event).unwrap();
            assert!(!event.cancelled, "the listener was unsubscribed");
        });
    }

    #[test]
    fn protection_demo_runs_through_the_server_lifecycle() {
        with_resident_guests(|game| {
            let state = register_protection(game);
            allow_protect_command(game, &[12]);
            let stone = place_stone(game, [3, 64, 5]);
            let mut command_ran = false;
            let mut protected = false;
            let mut broke_while_protected = None;
            let mut block_after = stone;

            game.run_server_lifecycle(false, |game| {
                assert!(game.plugin_host().is_booted());
                game.lan_guest_joined(12, &[], [3.0, 64.0, 5.0], None);
                set_creative(game, 12);
                game.tick_server(false)?;
                command_ran = game
                    .as_guest(12, |game| game.run_command("protect"))
                    .unwrap_or(false);
                protected = state.is_protected(PlayerId::new(12));
                broke_while_protected = game
                    .as_guest(12, |game| game.player_break_block([3, 64, 5], None))
                    .and_then(Result::ok);
                block_after = game.common.world.block(3, 64, 5);
                Ok(ServerRunOutcome::Orderly)
            })
            .unwrap();

            assert!(command_ran);
            assert!(protected);
            assert_eq!(broke_while_protected, Some(false));
            assert_eq!(block_after, stone);
            assert_eq!(state.enables(), 1);
            assert_eq!(state.disables(), 1);
            assert_eq!(game.plugin_host().commands().command_count(), 0);
            assert_eq!(state.periodic_ticks(), 0);
        });
    }

    fn set_guest_permission(game: &mut ServerGame<'_>, conn: u32, permission: u8) {
        game.server
            .lan
            .as_mut()
            .expect("fixture hub")
            .hub
            .guests
            .update_connection(conn, |guest| guest.permission = permission)
            .expect("guest is online");
    }

    fn tick_live(host: &mut SunrisePluginHost, game: &mut ServerGame<'_>, ticks: usize) {
        host.with_live_server(game, |live| {
            for _ in 0..ticks {
                live.tick_folia();
            }
        });
    }

    #[test]
    fn live_permissions_default_to_the_guest_op_level() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let guest = PlayerId::new(12);

            // Non-op, no override: default-deny without injecting a MapPermissionProvider.
            host.with_live_server(game, |live| {
                assert!(!live.permissions().has_permission(guest, "sunrise.fly"));
            });

            set_guest_permission(game, 12, 4);
            host.with_live_server(game, |live| {
                assert!(live.permissions().has_permission(guest, "sunrise.fly"));
            });
        });
    }

    #[test]
    fn live_permission_overrides_beat_the_guest_op_level() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let guest = PlayerId::new(12);

            // Non-op plus an explicit allow.
            host.set_permission_override(guest, "sunrise.fly", Tristate::True);
            host.with_live_server(game, |live| {
                assert!(live.permissions().has_permission(guest, "sunrise.fly"));
                assert!(!live.permissions().has_permission(guest, "sunrise.other"));
            });

            // Op plus an explicit deny.
            set_guest_permission(game, 12, 4);
            host.set_permission_override(guest, "sunrise.fly", Tristate::False);
            host.with_live_server(game, |live| {
                assert!(!live.permissions().has_permission(guest, "sunrise.fly"));
                assert!(live.permissions().has_permission(guest, "sunrise.other"));
            });
        });
    }

    struct AsyncPlugin {
        meta: PluginMeta,
        hops: Arc<AtomicUsize>,
    }

    impl Plugin for AsyncPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let hops = Arc::clone(&self.hops);
            let owner = ctx.folia_owner();
            ctx.server().async_scheduler_mut().run_now(
                owner,
                Box::new(move |handle| {
                    let hops = Arc::clone(&hops);
                    handle
                        .submit(
                            FoliaTaskTarget::Global,
                            Box::new(move |_server| {
                                hops.fetch_add(1, Ordering::SeqCst);
                            }),
                        )
                        .expect("the hop schedules");
                }),
            )?;
            Ok(())
        }
    }

    #[test]
    fn async_tasks_run_and_hop_back_to_the_global_scheduler_within_one_tick() {
        with_guests(|game| {
            let hops = Arc::new(AtomicUsize::new(0));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(AsyncPlugin {
                    meta: PluginMeta::new("async", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    hops: Arc::clone(&hops),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            assert_eq!(hops.load(Ordering::SeqCst), 0);

            game.tick_server(false).unwrap();
            assert_eq!(
                hops.load(Ordering::SeqCst),
                1,
                "the async task ran and its submission drained in the same tick"
            );
        });
    }

    #[test]
    fn a_task_can_cancel_the_task_it_scheduled_through_the_global_facade() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let runs = Arc::new(AtomicUsize::new(0));
            let inner_id = Arc::new(Mutex::new(None));
            let runs_task = Arc::clone(&runs);
            let slot = Arc::clone(&inner_id);

            let outer = host
                .with_live_server(game, |live| {
                    let owner = live.host().folia_owner("facade");
                    live.global_scheduler_mut().run(
                        owner,
                        Box::new(move |server| {
                            let runs = Arc::clone(&runs_task);
                            let id = server
                                .global_scheduler_mut()
                                .run(
                                    owner,
                                    Box::new(move |_server| {
                                        runs.fetch_add(1, Ordering::SeqCst);
                                    }),
                                )
                                .expect("the inner task schedules");
                            *slot.lock().unwrap() = Some(id);
                        }),
                    )
                })
                .expect("the outer task schedules");

            tick_live(&mut host, game, 1);
            let inner = inner_id.lock().unwrap().expect("the outer task ran");

            host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                live.global_scheduler_mut()
                    .cancel(owner, inner)
                    .expect("the inner task is still pending");
            });
            tick_live(&mut host, game, 2);
            assert_eq!(
                runs.load(Ordering::SeqCst),
                0,
                "the cancelled task never ran"
            );

            host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                assert_eq!(
                    live.global_scheduler_mut().cancel(owner, inner),
                    Err(SdkError::TaskNotFound(inner.as_u64()))
                );
                assert_eq!(
                    live.global_scheduler_mut().cancel(owner, outer),
                    Err(SdkError::TaskNotFound(outer.as_u64()))
                );
            });
        });
    }

    #[test]
    fn a_delayed_task_can_be_cancelled_by_its_facade_id() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let runs = Arc::new(AtomicUsize::new(0));
            let delayed_id = Arc::new(Mutex::new(None));
            let runs_task = Arc::clone(&runs);
            let slot = Arc::clone(&delayed_id);

            host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                live.global_scheduler_mut().run(
                    owner,
                    Box::new(move |server| {
                        let runs = Arc::clone(&runs_task);
                        let id = server
                            .global_scheduler_mut()
                            .run_delayed(
                                owner,
                                3,
                                Box::new(move |_server| {
                                    runs.fetch_add(1, Ordering::SeqCst);
                                }),
                            )
                            .expect("the delayed task schedules");
                        *slot.lock().unwrap() = Some(id);
                    }),
                )
            })
            .expect("the outer task schedules");

            tick_live(&mut host, game, 1);
            let delayed = delayed_id.lock().unwrap().expect("the outer task ran");
            host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                live.global_scheduler_mut()
                    .cancel(owner, delayed)
                    .expect("the delayed task is still pending");
            });
            tick_live(&mut host, game, 4);
            assert_eq!(runs.load(Ordering::SeqCst), 0, "the delayed task never ran");
        });
    }

    #[test]
    fn a_fixed_rate_task_streamed_through_the_facade_stops_when_cancelled() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let runs = Arc::new(AtomicUsize::new(0));
            let rate_id = Arc::new(Mutex::new(None));
            let runs_task = Arc::clone(&runs);
            let slot = Arc::clone(&rate_id);

            host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                live.global_scheduler_mut().run(
                    owner,
                    Box::new(move |server| {
                        let runs = Arc::clone(&runs_task);
                        let id = server
                            .global_scheduler_mut()
                            .run_at_fixed_rate(
                                owner,
                                1,
                                1,
                                Box::new(move |_server, _handle| {
                                    runs.fetch_add(1, Ordering::SeqCst);
                                }),
                            )
                            .expect("the repeating task schedules");
                        *slot.lock().unwrap() = Some(id);
                    }),
                )
            })
            .expect("the outer task schedules");

            tick_live(&mut host, game, 3);
            assert_eq!(
                runs.load(Ordering::SeqCst),
                2,
                "two executions before the cancel"
            );

            let rate = rate_id.lock().unwrap().expect("the outer task ran");
            host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                live.global_scheduler_mut()
                    .cancel(owner, rate)
                    .expect("the repeating task is still pending");
            });
            tick_live(&mut host, game, 3);
            assert_eq!(runs.load(Ordering::SeqCst), 2, "the repeating task stopped");
        });
    }

    #[test]
    fn facade_ids_never_collide_with_handle_ids() {
        with_guests(|game| {
            let mut host = SunrisePluginHost::new();
            let facade_runs = Arc::new(AtomicUsize::new(0));
            let handle_runs = Arc::new(AtomicUsize::new(0));

            let (facade_id, real_id) = host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                let facade_runs = Arc::clone(&facade_runs);
                let facade = live
                    .global_scheduler_mut()
                    .run(
                        owner,
                        Box::new(move |_server| {
                            facade_runs.fetch_add(1, Ordering::SeqCst);
                        }),
                    )
                    .expect("the façade task schedules");
                let handle_runs = Arc::clone(&handle_runs);
                let real = live
                    .folia_handle()
                    .submit(
                        FoliaTaskTarget::Global,
                        Box::new(move |_server| {
                            handle_runs.fetch_add(1, Ordering::SeqCst);
                        }),
                    )
                    .expect("the handle task schedules");
                (facade, real)
            });

            assert!(facade_id.as_u64() >= FORWARDED_ID_BIT);
            assert!(real_id.as_u64() < FORWARDED_ID_BIT);
            assert_ne!(facade_id, real_id);

            host.with_live_server(game, |live| {
                let owner = live.host().folia_owner("facade");
                assert_eq!(
                    live.global_scheduler_mut().cancel(owner, real_id),
                    Err(SdkError::TaskNotFound(real_id.as_u64()))
                );
                let real: &mut dyn GlobalRegionScheduler = live.host_mut().folia_mut();
                assert_eq!(
                    real.cancel(owner, facade_id),
                    Err(SdkError::TaskNotFound(facade_id.as_u64()))
                );
            });

            tick_live(&mut host, game, 1);
            assert_eq!(facade_runs.load(Ordering::SeqCst), 1);
            assert_eq!(handle_runs.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn with_world_restores_the_dimension_when_the_callback_panics() {
        with_guests(|game| {
            let before = game.common.dim;
            let entered = Dim::all()
                .into_iter()
                .find(|&dim| dim != before && game.enter_command_level(dim).is_some());
            let Some(other) = entered else {
                panic!("the fixture opens no second dimension");
            };
            assert!(game.enter_command_level(before).is_some());

            let mut host = SunrisePluginHost::new();
            let world = WorldId::new(other.id()).expect("valid world id");
            let panicked = catch_unwind(AssertUnwindSafe(|| {
                host.with_live_server(game, |live| {
                    live.with_world(&world, &mut |_world| {
                        panic!("the plugin panicked inside with_world");
                    });
                });
            }));
            assert!(panicked.is_err());
            assert_eq!(game.common.dim, before, "the original dimension is back");
        });
    }

    #[test]
    fn broadcast_emits_minecraft_wire_json() {
        let component = Component::text("hello");
        let content = match broadcast_packet(&component) {
            C::SystemChat(chat) => chat.content,
            _ => panic!("the broadcast is a system chat"),
        };
        let wire: serde_json::Value =
            serde_json::from_str(&to_mc_json(&component)).expect("to_mc_json emits valid JSON");
        assert_eq!(wire.get("text"), Some(&serde_json::Value::from("hello")));
        assert_eq!(content, component_nbt(&wire));
    }

    struct PlaceRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(i32, i32, i32, u128, String, String)>>>,
    }

    impl Plugin for PlaceRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::block::BlockPlaceEvent>(
                EventPriority::Monitor,
                move |event, _server| {
                    seen.lock().unwrap().push((
                        event.pos.x,
                        event.pos.y,
                        event.pos.z,
                        event.player.as_u128(),
                        event.block.material.to_string(),
                        event.replaced_state.material.to_string(),
                    ));
                },
            );
            Ok(())
        }
    }

    #[test]
    fn engine_block_place_fires_a_plugin_listener_with_the_replaced_state() {
        with_resident_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(PlaceRecorder {
                    meta: PluginMeta::new("place-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            place_stone(game, [5, 63, 5]);
            let stack = sunrise_items::items::ItemStack::new("minecraft:stone", 1);
            let ctx = sunrise_world::level::PlaceContext {
                clicked_pos: sunrise_core::position::BlockPos::new(5, 63, 5),
                face: sunrise_core::geometry::Direction::Up,
                hit: sunrise_core::geometry::Vec3::new(5.5, 64.0, 5.5),
                inside: false,
                source: sunrise_world::level::PlacementSource::Player {
                    yaw: 0.0,
                    pitch: 0.0,
                    sneaking: false,
                    rotation: None,
                },
                item: "minecraft:stone".to_owned(),
                can_use_game_master_blocks: false,
            };
            let placed = game
                .as_guest(12, |game| game.place_item_block(&ctx, true, &stack))
                .unwrap();
            assert!(placed.unwrap().is_some(), "the stone was placed");
            assert_eq!(
                *seen.lock().unwrap(),
                vec![(
                    5,
                    64,
                    5,
                    12,
                    "minecraft:stone".to_owned(),
                    "minecraft:air".to_owned()
                )]
            );
        });
    }

    struct ExplodeRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(i32, i32, i32, usize)>>>,
    }

    impl Plugin for ExplodeRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::block::BlockExplodeEvent>(
                EventPriority::Monitor,
                move |event, _server| {
                    seen.lock().unwrap().push((
                        event.pos.x,
                        event.pos.y,
                        event.pos.z,
                        event.affected_blocks.len(),
                    ));
                },
            );
            Ok(())
        }
    }

    #[test]
    fn engine_explosion_fires_a_block_explode_listener_with_the_affected_blocks() {
        with_resident_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(ExplodeRecorder {
                    meta: PluginMeta::new("explode-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            place_stone(game, [3, 64, 5]);
            game.server_explode(
                [3.5, 64.5, 5.5],
                2.0,
                crate::game::explosion::BlockInteraction::Destroy,
                false,
            )
            .unwrap();
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "one blast, one event");
            assert_eq!((seen[0].0, seen[0].1, seen[0].2), (3, 64, 5));
            assert!(seen[0].3 > 0, "the blast lists the blocks it breaks");
        });
    }

    struct CommandRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(u128, String)>>>,
    }

    impl Plugin for CommandRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::player::PlayerCommandPreprocessEvent>(
                EventPriority::Monitor,
                move |event, _server| {
                    seen.lock()
                        .unwrap()
                        .push((event.player.as_u128(), event.message.clone()));
                },
            );
            Ok(())
        }
    }

    #[test]
    fn engine_command_fires_a_preprocess_listener() {
        with_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(CommandRecorder {
                    meta: PluginMeta::new("command-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            game.guest_command(12, "list", None);
            assert_eq!(*seen.lock().unwrap(), vec![(12, "list".to_owned())]);
        });
    }

    struct DropRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(u128, String, u8)>>>,
    }

    impl Plugin for DropRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::player::PlayerDropItemEvent>(
                EventPriority::Monitor,
                move |event, _server| {
                    seen.lock().unwrap().push((
                        event.player.as_u128(),
                        event.item.material.to_string(),
                        event.item.amount,
                    ));
                },
            );
            Ok(())
        }
    }

    #[test]
    fn engine_drop_fires_a_player_drop_item_listener() {
        with_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(DropRecorder {
                    meta: PluginMeta::new("drop-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            game.server
                .lan
                .as_mut()
                .unwrap()
                .hub
                .guests
                .update_connection(12, |guest| {
                    guest.inventory[0] =
                        Some(sunrise_items::items::ItemStack::new("minecraft:dirt", 2));
                    guest.selected = 0;
                })
                .unwrap();
            let gi = game.guest_index(12).unwrap();
            game.guest_drop_held(gi, 12, false);
            assert_eq!(
                *seen.lock().unwrap(),
                vec![(12, "minecraft:dirt".to_owned(), 1)]
            );
        });
    }

    struct ItemBreakRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(u128, String)>>>,
    }

    impl Plugin for ItemBreakRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::player::PlayerItemBreakEvent>(
                EventPriority::Monitor,
                move |event, _server| {
                    seen.lock()
                        .unwrap()
                        .push((event.player.as_u128(), event.item.material.to_string()));
                },
            );
            Ok(())
        }
    }

    #[test]
    fn engine_item_break_fires_a_player_item_break_listener() {
        with_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(ItemBreakRecorder {
                    meta: PluginMeta::new("break-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            let tool = sunrise_items::items::ItemStack::new("minecraft:diamond_pickaxe", 1);
            let (_left, broken) = game
                .as_guest(12, |game| game.damage_stack(&tool, 10_000, true))
                .unwrap();
            assert!(broken.is_some(), "the pickaxe broke");
            assert_eq!(
                *seen.lock().unwrap(),
                vec![(12, "minecraft:diamond_pickaxe".to_owned())]
            );
        });
    }

    struct SignRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Plugin for SignRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::block::SignChangeEvent>(
                EventPriority::Monitor,
                move |event, _server| {
                    seen.lock().unwrap().push(
                        event
                            .lines
                            .iter()
                            .map(|line| line.to_plain_text())
                            .collect::<Vec<_>>()
                            .join("|"),
                    );
                },
            );
            Ok(())
        }
    }

    #[test]
    fn engine_sign_update_fires_a_sign_change_listener() {
        with_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(SignRecorder {
                    meta: PluginMeta::new("sign-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            game.common.world.block_entities.insert(
                (3, 64, 5),
                BlockEntity::Sign(sunrise_level::signs_data::SignData {
                    allowed_editor: Some(12),
                    ..Default::default()
                }),
            );
            game.lan_sign_update(
                12,
                sunrise_protocol::packets::play::SignUpdate {
                    pos: [3, 64, 5],
                    lines: [
                        "a".to_owned(),
                        "b".to_owned(),
                        "c".to_owned(),
                        "d".to_owned(),
                    ],
                    front: true,
                },
            );
            assert_eq!(*seen.lock().unwrap(), vec!["a|b|c|d".to_owned()]);
        });
    }

    struct ChatRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(u128, String, String)>>>,
    }

    impl Plugin for ChatRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::player::AsyncChatEvent>(
                EventPriority::Normal,
                move |event, _server| {
                    seen.lock().unwrap().push((
                        event.player.as_u128(),
                        event.message.to_plain_text(),
                        event.original_message.to_plain_text(),
                    ));
                    match event.message.to_plain_text().as_str() {
                        "rewrite me" => event.message = Component::text("rewritten"),
                        "cancel me" => event.cancelled = true,
                        _ => {}
                    }
                },
            );
            Ok(())
        }
    }

    fn player_chats(rx: &mpsc::Receiver<Out>) -> Vec<play::PlayerChat> {
        let mut chats = Vec::new();
        while let Ok(out) = rx.try_recv() {
            let bodies = match out {
                Out::Packet(body) => vec![body],
                Out::Packets(bodies) => bodies,
                Out::Disconnect(_) => Vec::new(),
            };
            for body in bodies {
                let mut reader = sunrise_protocol::buf::Reader::new(&body);
                let id = reader.varint().unwrap();
                if let Ok(play::Clientbound::PlayerChat(chat)) =
                    play::Clientbound::decode(id, reader.rest())
                {
                    chats.push(chat);
                }
            }
        }
        chats
    }

    /// `AsyncChatEvent` reaches the listener from the real `ChatSubmitted` path. The engine
    /// applies a rewrite as plain text only (it rebuilds the line from `to_plain_text`), and a
    /// cancellation stops the broadcast.
    #[test]
    fn engine_async_chat_fires_a_plugin_listener_and_rewrites_plain_text_only() {
        use sunrise_sim::lan::hub::{HostEvent, chat::ChatMessage};
        with_guests(|game| {
            let rx = push_guest(game, 21, "chatter");
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(ChatRecorder {
                    meta: PluginMeta::new("chat-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            let submit = |game: &mut ServerGame<'_>, content: &str| {
                let message = ChatMessage {
                    sender: 21,
                    index: 0,
                    signature: None,
                    content: content.to_owned(),
                    timestamp: 0,
                    salt: 0,
                    last_seen: Vec::new(),
                    unsigned_content: None,
                };
                let bound = play::ChatTypeBound {
                    chat_type: 0,
                    name: component_nbt(&Text::literal("chatter").component()),
                    target: None,
                };
                let event = HostEvent::ChatSubmitted {
                    message: Box::new(message),
                    bound: Box::new(bound),
                    name: "chatter".into(),
                };
                let host = game.server.lan.take().unwrap();
                game.server.lan = game.lan_process_events(host, [event], &[], [3.0, 64.0, 5.0]);
            };

            submit(game, "rewrite me");
            assert_eq!(
                *seen.lock().unwrap(),
                vec![(21, "rewrite me".to_owned(), "rewrite me".to_owned())]
            );
            let chats = player_chats(&rx);
            assert_eq!(chats.len(), 1, "the rewritten line is broadcast once");
            assert_eq!(chats[0].content, "rewrite me");
            assert_eq!(
                chats[0]
                    .unsigned_content
                    .as_ref()
                    .map(|tag| sunrise_game_data::component::name_text(tag).plain()),
                Some("rewritten".to_owned()),
                "the engine applies only the plain-text rewrite"
            );

            submit(game, "cancel me");
            assert_eq!(
                *seen.lock().unwrap(),
                vec![
                    (21, "rewrite me".to_owned(), "rewrite me".to_owned()),
                    (21, "cancel me".to_owned(), "cancel me".to_owned()),
                ]
            );
            assert!(
                player_chats(&rx).is_empty(),
                "a cancelled chat never reaches the broadcast"
            );
        });
    }

    struct PickupRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(u128, u64, String, u8)>>>,
    }

    impl Plugin for PickupRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::player::PlayerPickupArrowEvent>(
                EventPriority::Normal,
                move |event, _server| {
                    seen.lock().unwrap().push((
                        event.player.as_u128(),
                        event.arrow.as_u64(),
                        event.item.material.to_string(),
                        event.item.amount,
                    ));
                    event.cancelled = true;
                },
            );
            Ok(())
        }
    }

    /// The real `guest_arrows` pickup path reaches the listener with the player and the arrow.
    /// Cancelling does not return the arrow to the world: the take already removed it, and the
    /// engine skips only the native hook and the client take animation.
    #[test]
    fn engine_arrow_pickup_fires_a_plugin_listener_and_cancellation_discards_the_arrow() {
        use sunrise_core::geometry::Vec3;
        use sunrise_sim::entities::arrows::Pickup;
        use sunrise_sim::projectiles::{Projectile, ProjectileKind};
        with_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(PickupRecorder {
                    meta: PluginMeta::new("pickup-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            let at = [3.0, 64.0, 5.0];
            let mut shot = Projectile::new(
                ProjectileKind::Arrow {
                    base_damage: 2.0,
                    critical: false,
                    effect: None,
                },
                Vec3::new(at[0], at[1], at[2]),
                None,
            );
            shot.core.id = 71;
            let arrow = shot.arrow.as_mut().expect("an arrow projectile");
            arrow.in_ground = true;
            arrow.pickup = Pickup::Allowed;
            game.common.entities.projectiles.push(shot);
            let gi = game.guest_index(12).unwrap();
            game.guest_arrows(gi);
            assert_eq!(
                *seen.lock().unwrap(),
                vec![(12, 71, "minecraft:arrow".to_owned(), 1)]
            );
            assert!(
                game.common.entities.projectiles.is_empty(),
                "a cancelled pickup still discards the arrow"
            );
        });
    }

    struct DeathRecorder {
        meta: PluginMeta,
        seen: Arc<Mutex<Vec<(u64, String, Vec<(String, u8)>, u32)>>>,
    }

    impl Plugin for DeathRecorder {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            let seen = Arc::clone(&self.seen);
            ctx.subscribe::<sunrise_plugin_sdk::events::entity::EntityDeathEvent>(
                EventPriority::Normal,
                move |event, _server| {
                    seen.lock().unwrap().push((
                        event.entity_id.as_u64(),
                        event.entity_type.to_string(),
                        event
                            .drops
                            .iter()
                            .map(|stack| (stack.material.to_string(), stack.amount))
                            .collect(),
                        event.dropped_exp,
                    ));
                },
            );
            Ok(())
        }
    }

    /// The real `mob_die` tail reaches the listener with the dying mob's id and type. The engine
    /// still passes an empty drop list and zero experience, so the test records exactly that.
    #[test]
    fn engine_mob_death_fires_a_plugin_listener_with_the_mob_id_and_empty_drops() {
        use sunrise_core::geometry::Vec3;
        use sunrise_sim::mobs::Mob;
        with_guests(|game| {
            let seen = Arc::new(Mutex::new(Vec::new()));
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(DeathRecorder {
                    meta: PluginMeta::new("death-watcher", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                    seen: Arc::clone(&seen),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            game.load_server_loot();
            let kind = game
                .res
                .mob_types()
                .get("minecraft:pig")
                .expect("the fixture knows the pig")
                .clone();
            let id = game.server.next_entity.max(70) + 1;
            game.server.next_entity = id;
            let mut pig = Mob::new(id, kind, Vec3::new(0.5, 64.0, 0.5), 0.0);
            pig.health = 0.0;
            game.common.entities.mobs.push(pig.clone());
            game.mob_die(&pig);
            assert_eq!(
                *seen.lock().unwrap(),
                vec![(u64::from(id), "minecraft:pig".to_owned(), Vec::new(), 0)]
            );
        });
    }

    struct PluginMessagePlugin {
        meta: PluginMeta,
    }

    impl Plugin for PluginMessagePlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
            ctx.server()
                .send_plugin_message(PlayerId::new(21), "coreprotect:test", &[1, 2, 3])
        }
    }

    #[test]
    fn send_plugin_message_reaches_the_live_guest() {
        with_guests(|game| {
            let rx = push_guest(game, 21, "channel-guest");
            game.plugin_host_mut()
                .plugins_mut()
                .register(Box::new(PluginMessagePlugin {
                    meta: PluginMeta::new("channel-sender", "1.0.0")
                        .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
                }))
                .unwrap();
            game.plugin_boot().unwrap();
            let channel = b"coreprotect:test";
            let found = rx.try_iter().any(|out| {
                let bodies = match out {
                    Out::Packet(body) => vec![body],
                    Out::Packets(bodies) => bodies,
                    Out::Disconnect(_) => Vec::new(),
                };
                bodies
                    .iter()
                    .any(|body| body.windows(channel.len()).any(|window| window == channel))
            });
            assert!(found, "the guest received the plugin-channel payload");
        });
    }
}
