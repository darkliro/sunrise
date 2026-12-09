use std::path::Path;

use sunrise_plugin_sdk::admin::{BanList, OperatorList, Whitelist};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::event::{EventBus, dispatch_event};
use sunrise_plugin_sdk::events::block::BlockBreakEvent;
use sunrise_plugin_sdk::events::player::PlayerJoinEvent;
use sunrise_plugin_sdk::feedback::{FeedbackSink, RecordingFeedbackSink};
use sunrise_plugin_sdk::folia::{
    AsyncScheduler, EntityScheduler, FoliaSchedulerHandle, GlobalRegionScheduler, RegionScheduler,
    TestFoliaScheduler,
};
use sunrise_plugin_sdk::identity::{PlayerId, PlayerRef, WorldId};
use sunrise_plugin_sdk::lifecycle::{LifecycleEventManager, LifecyclePhase, PluginLogger};
use sunrise_plugin_sdk::live_host::{LiveServerBackend, LiveServerHost, PluginRuntime};
use sunrise_plugin_sdk::manager::PluginContext;
use sunrise_plugin_sdk::permission::PermissionProvider;
use sunrise_plugin_sdk::player::{OfflinePlayer, Player};
use sunrise_plugin_sdk::prelude::{
    CommandActor, CommandResult, MessageSink, PluginManager, SdkResult,
};
use sunrise_plugin_sdk::recipe::RecipeRegistry;
use sunrise_plugin_sdk::scoreboard::Scoreboard;
use sunrise_plugin_sdk::server::{CommandHost, DynScheduler, ServerContext};
use sunrise_plugin_sdk::world::World;
use sunrise_protocol::packets::play::{self, Clientbound as C};
use sunrise_sim::lan::data::component_nbt;

use crate::game::ServerGame;

#[path = "plugin/live_player.rs"]
mod live_player;

pub use live_player::LivePlayer;

pub struct SunriseLiveServer<'a, 'g> {
    game: &'a mut ServerGame<'g>,
    host: &'a mut LiveServerHost,
    broadcasts: Vec<Component>,
}

impl<'a, 'g> SunriseLiveServer<'a, 'g> {
    pub fn new(game: &'a mut ServerGame<'g>, host: &'a mut LiveServerHost) -> Self {
        Self {
            game,
            host,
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

    pub fn dispatch_event<E: 'static>(&mut self, event: &mut E) -> SdkResult<()> {
        dispatch_event(self, event)
    }

    pub fn tick_folia(&mut self) {
        let mut folia = std::mem::take(self.host.runtime_mut().folia_mut());
        folia.tick_with(self);
        *self.host.runtime_mut().folia_mut() = folia;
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

fn broadcast_packet(msg: &Component) -> C {
    let content = serde_json::to_value(msg)
        .map(|value| component_nbt(&value))
        .unwrap_or_else(|_| component_nbt(&serde_json::Value::String(msg.to_plain_text())));
    C::SystemChat(play::SystemChat {
        content,
        overlay: false,
    })
}

impl ServerContext for SunriseLiveServer<'_, '_> {
    // Wave 4C: the live `World` adapter over `ServerGame` is not written yet.
    fn world(&self, _id: &WorldId) -> Option<&dyn World> {
        None
    }

    fn world_mut(&mut self, _id: &WorldId) -> Option<&mut dyn World> {
        None
    }

    fn world_ids(&self) -> Vec<WorldId> {
        Vec::new()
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
        self.host.server().folia_handle()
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
        self.host.runtime_mut().folia_mut()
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

pub struct SunrisePluginHost {
    host: LiveServerHost,
    ticks: u64,
}

impl Default for SunrisePluginHost {
    fn default() -> Self {
        Self::new()
    }
}

impl SunrisePluginHost {
    pub fn new() -> Self {
        Self {
            host: LiveServerHost::new(),
            ticks: 0,
        }
    }

    pub fn boot(&mut self) -> SdkResult<Vec<String>> {
        let mut plugins = std::mem::take(self.host.plugins_mut());
        let res = plugins.enable_all(&mut self.host);
        *self.host.plugins_mut() = plugins;
        let enabled = res?;
        self.host
            .lifecycle_mut()
            .fire(LifecyclePhase::CommandsRegister)?;
        Ok(enabled)
    }

    pub fn shutdown(&mut self) -> SdkResult<()> {
        self.host.lifecycle_mut().fire(LifecyclePhase::Shutdown)?;
        let mut plugins = std::mem::take(self.host.plugins_mut());
        let res = plugins.disable_all(&mut self.host);
        *self.host.plugins_mut() = plugins;
        res
    }

    pub fn dispatch_event<E: 'static>(&mut self, event: &mut E) -> SdkResult<()> {
        dispatch_event(&mut self.host, event)
    }

    pub fn tick_folia(&mut self) {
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
        let mut live = SunriseLiveServer::new(game, &mut self.host);
        f(&mut live)
    }

    pub fn plugin_boot(&mut self, game: &mut ServerGame<'_>) -> SdkResult<Vec<String>> {
        self.with_live_server(game, |live| {
            let mut plugins = std::mem::take(live.runtime_mut().plugins_mut());
            let res = plugins.enable_all(live);
            *live.runtime_mut().plugins_mut() = plugins;
            let enabled = res?;
            live.runtime_mut()
                .lifecycle_mut()
                .fire(LifecyclePhase::CommandsRegister)?;
            Ok(enabled)
        })
    }

    pub fn plugin_shutdown(&mut self, game: &mut ServerGame<'_>) -> SdkResult<()> {
        self.with_live_server(game, |live| {
            live.runtime_mut()
                .lifecycle_mut()
                .fire(LifecyclePhase::Shutdown)?;
            let mut plugins = std::mem::take(live.runtime_mut().plugins_mut());
            let res = plugins.disable_all(live);
            *live.runtime_mut().plugins_mut() = plugins;
            res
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
            let result = commands.dispatch(actor, live, raw_line, sink);
            *live.runtime_mut().commands_mut() = commands;
            result
        })
    }

    pub fn plugin_block_break(
        &mut self,
        game: &mut ServerGame<'_>,
        event: &mut BlockBreakEvent,
    ) -> SdkResult<()> {
        self.with_live_server(game, |live| live.dispatch_event(event))
    }

    pub fn plugin_player_join(
        &mut self,
        game: &mut ServerGame<'_>,
        event: &mut PlayerJoinEvent,
    ) -> SdkResult<()> {
        self.with_live_server(game, |live| live.dispatch_event(event))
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI32, AtomicUsize};
    use std::sync::{Arc, Mutex, mpsc};

    use sunrise_plugin_sdk::command::{CommandContext, CommandHandler, CommandSpec};
    use sunrise_plugin_sdk::identity::PlayerId;
    use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
    use sunrise_plugin_sdk::manager::Plugin;
    use sunrise_plugin_sdk::plugin::{CommandResult, PluginMeta};
    use sunrise_plugin_sdk::world_services::GameMode;
    use sunrise_protocol::packets::configuration::ClientInformation;
    use sunrise_sim::lan::{Joined, Out, PlayerSender, guest::Guest};

    use super::*;
    use crate::game::native_guest_turn_tests::with_guests;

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
                    meta: PluginMeta::new("messages", "1.0.0"),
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
                meta: PluginMeta::new(name, "1.0.0"),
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
}
