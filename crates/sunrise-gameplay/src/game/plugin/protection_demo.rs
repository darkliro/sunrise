//! Test-only plugin that behaves like a small server protection plugin.
//!
//! It uses nothing but the public SDK surface, so it doubles as proof that the
//! live host can carry a realistic plugin through the engine lifecycle.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandHandler, CommandSpec, TabCompleter};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::event::{Cancellable, EventPriority};
use sunrise_plugin_sdk::events::block::BlockBreakEvent;
use sunrise_plugin_sdk::events::player::PlayerJoinEvent;
use sunrise_plugin_sdk::folia::{FoliaTaskId, FoliaTaskTarget};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::manager::{Plugin, PluginContext};
use sunrise_plugin_sdk::plugin::{CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::SdkResult;

const COMMAND: &str = "protect";
const PERMISSION: &str = "protection.toggle";

/// How often the protection plugin refreshes its state, in server ticks.
pub(crate) const PERIOD_TICKS: u64 = 20;

const JOIN_MESSAGE: &str = "Protection is available: run /protect to toggle block protection";

/// Observable state the engine-driven tests read back after a plugin run.
#[derive(Clone, Default)]
pub(crate) struct ProtectionState {
    protected: Arc<Mutex<HashSet<PlayerId>>>,
    joins: Arc<Mutex<Vec<PlayerId>>>,
    enables: Arc<AtomicUsize>,
    disables: Arc<AtomicUsize>,
    periodic_ticks: Arc<AtomicUsize>,
    boot_probes: Arc<AtomicUsize>,
    task: Arc<Mutex<Option<FoliaTaskId>>>,
}

impl ProtectionState {
    pub(crate) fn is_protected(&self, player: PlayerId) -> bool {
        self.protected.lock().unwrap().contains(&player)
    }

    pub(crate) fn set_protected(&self, player: PlayerId, protected: bool) {
        let mut players = self.protected.lock().unwrap();
        if protected {
            players.insert(player);
        } else {
            players.remove(&player);
        }
    }

    pub(crate) fn joins(&self) -> Vec<PlayerId> {
        self.joins.lock().unwrap().clone()
    }

    pub(crate) fn enables(&self) -> usize {
        self.enables.load(Ordering::SeqCst)
    }

    pub(crate) fn disables(&self) -> usize {
        self.disables.load(Ordering::SeqCst)
    }

    pub(crate) fn periodic_ticks(&self) -> usize {
        self.periodic_ticks.load(Ordering::SeqCst)
    }

    pub(crate) fn boot_probes(&self) -> usize {
        self.boot_probes.load(Ordering::SeqCst)
    }

    pub(crate) fn task_id(&self) -> Option<FoliaTaskId> {
        *self.task.lock().unwrap()
    }

    fn remember_task(&self, id: FoliaTaskId) {
        *self.task.lock().unwrap() = Some(id);
    }
}

pub(crate) struct ProtectionDemoPlugin {
    meta: PluginMeta,
    state: ProtectionState,
}

impl ProtectionDemoPlugin {
    pub(crate) fn new() -> Self {
        Self {
            meta: PluginMeta::new("protection_demo", "1.0.0")
                .with_api_version(sunrise_plugin_sdk::plugin::ApiVersion::new(5, 0)),
            state: ProtectionState::default(),
        }
    }

    pub(crate) fn state(&self) -> ProtectionState {
        self.state.clone()
    }
}

impl Plugin for ProtectionDemoPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        self.state.enables.fetch_add(1, Ordering::SeqCst);

        let spec = CommandSpec::new(COMMAND)
            .permission(PERMISSION)
            .description("Toggle block-break protection for yourself")
            .usage("/protect [enabled]")
            .arg(ArgSpec::optional("enabled").with_type(ArgumentType::Bool));
        let protected = Arc::clone(&self.state.protected);
        let handler: CommandHandler = Box::new(move |ctx, server, _sink| {
            let Some(player) = ctx.actor.player_id() else {
                return CommandResult::Error("only a player can toggle protection".to_owned());
            };
            let enabled = match ctx.args.first() {
                Some(raw) => raw.eq_ignore_ascii_case("true"),
                None => !protected.lock().unwrap().contains(&player),
            };
            {
                let mut players = protected.lock().unwrap();
                if enabled {
                    players.insert(player);
                } else {
                    players.remove(&player);
                }
            }
            let text = Component::text(if enabled {
                "Protection enabled"
            } else {
                "Protection disabled"
            });
            server.feedback_mut().send_action_bar(player, &text);
            CommandResult::Ok(Some(text.to_plain_text()))
        });
        let completer: TabCompleter =
            Box::new(|_ctx, _server, _index, _partial| vec!["true".to_owned(), "false".to_owned()]);
        ctx.register_command_with_completer(spec, handler, completer)?;

        let blocked = Arc::clone(&self.state.protected);
        ctx.subscribe_cancellable::<BlockBreakEvent>(
            EventPriority::High,
            false,
            move |event, _server| {
                if blocked.lock().unwrap().contains(&event.player) {
                    event.set_cancelled(true);
                }
            },
        );

        let joins = Arc::clone(&self.state.joins);
        ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, server| {
            joins.lock().unwrap().push(event.player);
            server.with_player(event.player, &mut |player| {
                player.send_component(&Component::text(JOIN_MESSAGE));
            });
        });

        // The handle is the only way a plugin may queue Folia work itself; the manager
        // withdraws it on disable like every other submission owned by this plugin.
        let probes = Arc::clone(&self.state.boot_probes);
        ctx.folia_handle().submit(
            FoliaTaskTarget::Global,
            Box::new(move |_server| {
                probes.fetch_add(1, Ordering::SeqCst);
            }),
        )?;

        let periodic = Arc::clone(&self.state.periodic_ticks);
        let owner = ctx.folia_owner();
        let task = ctx.server().global_scheduler_mut().run_at_fixed_rate(
            owner,
            PERIOD_TICKS,
            PERIOD_TICKS,
            Box::new(move |_server, _handle| {
                periodic.fetch_add(1, Ordering::SeqCst);
            }),
        )?;
        self.state.remember_task(task);
        Ok(())
    }

    fn on_disable(&mut self, _ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        self.state.disables.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}
