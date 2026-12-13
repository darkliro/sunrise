#!/usr/bin/env python3
"""Fail when a cancellable engine event is dispatched through the open path.

Mutation events must reach the plugin bus through
`ServerGame::plugin_dispatch`, whose `E: Cancellable` bound and
`dispatch_event_deny_on_panic` body cancel the event and return an error when a
listener panics. Notification-only events use `plugin_dispatch_notification`,
which keeps dispatching siblings and never cancels.

    python3 tools/ci/cancellable_dispatch_audit.py             # check this tree
    python3 tools/ci/cancellable_dispatch_audit.py --list      # allowed open sites
    python3 tools/ci/cancellable_dispatch_audit.py --root DIR  # check a copy

`dispatch_event_deny_on_panic` is the SDK 3.8.1 deny dispatcher; `dispatch_event`
is its notification sibling. The scanner reads every `.rs` file under `crates/`
and `src/`, resolves the event type of each dispatch call from the local
`let mut event`/parameter, and fails when:

* a known cancellable event uses `dispatch_event` or
  `plugin_dispatch_notification`;
* a notification event uses `dispatch_event_deny_on_panic` or
  `plugin_dispatch` (the latter would not compile, but names the mistake);
* an unclassifiable event (a generic wrapper or a test-local type) uses
  `dispatch_event` outside an explicitly allowed site below.

It also pins the central routes so a later edit cannot quietly reopen them.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PLUGIN_HOST = Path("crates/sunrise-gameplay/src/game/plugin_host.rs")

# SDK event types that implement `Cancellable` (`impl Cancellable for` and the
# `impl_cancellable!` lists). Keep this in sync with the SDK checkout.
SDK_CANCELLABLE = frozenset(
    """
    AsyncChatEvent BlockBreakEvent BlockBurnEvent BlockDamageEvent BlockDispenseEvent
    BlockExplodeEvent BlockFadeEvent BlockFertilizeEvent BlockFormEvent BlockFromToEvent
    BlockGrowEvent BlockIgniteEvent BlockPhysicsEvent BlockPistonExtendEvent
    BlockPistonRetractEvent BlockPlaceEvent BlockSpreadEvent BroadcastMessageEvent
    CampfireStartEvent CraftItemEvent CreatureSpawnEvent EnchantItemEvent
    EntityChangeBlockEvent EntityCombustEvent EntityDamageByBlockEvent
    EntityDamageByEntityEvent EntityDamageEvent EntityDeathEvent EntityExplodeEvent
    EntityPickupItemEvent EntityPotionEffectEvent EntityRegainHealthEvent EntitySpawnEvent
    EntityTargetEvent EntityTeleportEvent FoodLevelChangeEvent FurnaceSmeltEvent
    HangingBreakEvent HangingPlaceEvent InventoryClickEvent InventoryDragEvent
    InventoryMoveItemEvent InventoryOpenEvent LeavesDecayEvent LightningStrikeEvent
    PlayerArmorStandManipulateEvent PlayerBucketEmptyEvent PlayerBucketFillEvent
    PlayerCommandPreprocessEvent PlayerDeathEvent PlayerDropItemEvent
    PlayerGameModeChangeEvent PlayerInteractEntityEvent PlayerInteractEvent
    PlayerItemConsumeEvent PlayerItemHeldEvent PlayerKickEvent PlayerMoveEvent
    PlayerPickupArrowEvent PlayerSwapHandItemsEvent PlayerTakeLecternBookEvent
    PlayerTeleportEvent PlayerToggleFlightEvent PlayerToggleSneakEvent
    PlayerToggleSprintEvent PortalCreateEvent PrepareItemEnchantEvent ProjectileHitEvent
    ProjectileLaunchEvent RaidTriggerEvent ServerCommandEvent SignChangeEvent
    TabCompleteEvent ThunderChangeEvent VehicleDestroyEvent VehicleEnterEvent
    VehicleExitEvent WeatherChangeEvent WorldUnloadEvent
    """.split()
)

# Open dispatches whose event type the scanner cannot name from the local code.
# Every entry needs a reason; anything else using `dispatch_event` fails.
ALLOWED_OPEN_DISPATCH = {
    (
        "crates/sunrise-gameplay/src/game/plugin_host.rs",
        "dispatch_event",
    ): "event-agnostic SDK notification wrapper (two host impls and ServerGame::dispatch_event)",
    (
        "crates/sunrise-gameplay/src/game/plugin_host.rs",
        "plugin_player_join",
    ): "PlayerJoinEvent is notification-only",
    (
        "crates/sunrise-gameplay/src/game/plugin_host.rs",
        "plugin_dispatch_notification",
    ): "the explicit notification funnel",
    (
        "crates/sunrise-pentest/src/attacks/dos.rs",
        "infinite_event_dispatch",
    ): "pentest dispatches its own notification events to exercise the depth guard",
    (
        "crates/sunrise-pentest/src/attacks/isolation.rs",
        "event_bus_unsubscribe_hijack",
    ): "ProbeEvent is a test-local notification event",
    (
        "crates/sunrise-pentest/src/attacks/isolation.rs",
        "spoofed_listener_attribution",
    ): "ProbeEvent is a test-local notification event",
}

CALL_RE = re.compile(
    r"\b(dispatch_event_deny_on_panic|dispatch_event|plugin_dispatch_notification|plugin_dispatch)\s*\("
)
FN_RE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?fn\s+(\w+)", re.MULTILINE
)
LET_RE = re.compile(r"\blet\s+(?:mut\s+)?(\w+)\s*(?::\s*([^=;]+))?=\s*([^;]+);")
TYPE_RE = re.compile(r"([A-Z]\w*)\s*(?:::\w+)?\s*(?:\(|\{)")
IMPL_CANCELLABLE_RE = re.compile(r"\bimpl Cancellable for (\w+)")


def rust_files(root: Path) -> list[Path]:
    files: list[Path] = []
    for base in (root / "crates", root / "src"):
        if base.is_dir():
            files.extend(sorted(base.rglob("*.rs")))
    return [
        path
        for path in files
        if "target" not in path.parts and "third_party" not in path.parts
    ]


def enclosing_fn(text: str, offset: int) -> str:
    matches = list(FN_RE.finditer(text, 0, offset))
    return matches[-1].group(1) if matches else "<top-level>"


def call_arguments(text: str, open_paren: int) -> str | None:
    depth = 0
    for index in range(open_paren, len(text)):
        char = text[index]
        if char == "(":
            depth += 1
        elif char == ")":
            depth -= 1
            if depth == 0:
                return text[open_paren + 1 : index]
    return None


def argument_name(arguments: str) -> str | None:
    last = arguments.rsplit(",", 1)[-1].strip()
    last = last.removeprefix("&mut ").removeprefix("&").strip()
    last = last.lstrip("*").strip()
    return last if re.fullmatch(r"[a-z_]\w*", last) else None


def event_type(text: str, offset: int, name: str | None, fn: str) -> str | None:
    if name is None:
        return None
    prefix = text[:offset]
    declarations = [
        match for match in LET_RE.finditer(prefix) if match.group(1) == name
    ]
    if declarations:
        declaration = declarations[-1]
        annotation = declaration.group(2)
        if annotation:
            return annotation.split("::")[-1].split("<")[0].strip()
        rhs = declaration.group(3)
        match = TYPE_RE.search(rhs)
        if match:
            return match.group(1)
    signature = list(FN_RE.finditer(text, 0, offset))
    if signature:
        start = signature[-1].start()
        param = re.search(
            rf"\b{re.escape(name)}\s*:\s*(?:&\s*(?:mut\s+)?)?(?:dyn\s+)?([\w:<>]+)",
            text[start:offset],
        )
        if param:
            return param.group(1).split("::")[-1].split("<")[0]
    return None


def fn_body(text: str, signature: str) -> str | None:
    start = text.find(signature)
    if start < 0:
        return None
    brace = text.find("{", start)
    if brace < 0:
        return None
    depth = 0
    for index in range(brace, len(text)):
        if text[index] == "{":
            depth += 1
        elif text[index] == "}":
            depth -= 1
            if depth == 0:
                return text[brace + 1 : index]
    return None


def check_structure(root: Path) -> list[str]:
    path = root / PLUGIN_HOST
    if not path.is_file():
        return [f"{PLUGIN_HOST}: the plugin host is missing"]
    text = path.read_text(encoding="utf-8")
    problems: list[str] = []
    if "dispatch_event_deny_on_panic" not in text:
        problems.append(f"{PLUGIN_HOST}: the deny-on-panic dispatcher is not imported")
    expected = {
        "pub fn plugin_dispatch<E: Cancellable + 'static>": "dispatch_event_cancellable",
        "pub fn dispatch_event_cancellable<E: Cancellable + 'static>": "dispatch_event_deny_on_panic",
        "pub fn plugin_block_break": "dispatch_event_cancellable",
        "pub fn plugin_player_interact": "dispatch_event_cancellable",
        "pub fn plugin_dispatch_notification": "live.dispatch_event(event)",
    }
    for signature, needle in expected.items():
        body = fn_body(text, signature)
        if body is None:
            problems.append(f"{PLUGIN_HOST}: `{signature}` is missing")
        elif needle not in body:
            problems.append(
                f"{PLUGIN_HOST}: `{signature}` no longer routes through `{needle}`"
            )
    return problems


def audit(root: Path) -> list[str]:
    problems = check_structure(root)
    cancellable = set(SDK_CANCELLABLE)
    files = rust_files(root)
    for path in files:
        cancellable.update(IMPL_CANCELLABLE_RE.findall(path.read_text(encoding="utf-8")))

    checked = 0
    for path in files:
        text = path.read_text(encoding="utf-8")
        rel = path.relative_to(root).as_posix()
        for match in CALL_RE.finditer(text):
            call = match.group(1)
            arguments = call_arguments(text, match.end() - 1)
            if arguments is None:
                continue
            checked += 1
            fn = enclosing_fn(text, match.start())
            line = text.count("\n", 0, match.start()) + 1
            event = event_type(text, match.start(), argument_name(arguments), fn)
            where = f"{rel}:{line} ({fn})"

            if event in cancellable:
                if call in ("dispatch_event", "plugin_dispatch_notification"):
                    problems.append(
                        f"{where}: cancellable {event} uses the open `{call}`; "
                        "use `plugin_dispatch`/`dispatch_event_deny_on_panic`"
                    )
            elif event is not None and event.endswith("Event"):
                if call in ("dispatch_event_deny_on_panic", "plugin_dispatch"):
                    problems.append(
                        f"{where}: notification {event} uses `{call}`; "
                        "use `plugin_dispatch_notification`/`dispatch_event`"
                    )
            elif call == "dispatch_event" and (rel, fn) not in ALLOWED_OPEN_DISPATCH:
                problems.append(
                    f"{where}: cannot prove {event or 'this event'} is notification-only; "
                    "add an ALLOWED_OPEN_DISPATCH entry with a reason"
                )

    if problems:
        return problems
    print(f"Cancellable dispatch audit: {checked} dispatch calls checked in {len(files)} files.")
    print("Allowed open dispatch sites:")
    for (rel, fn), reason in sorted(ALLOWED_OPEN_DISPATCH.items()):
        print(f"  {rel}::{fn} — {reason}")
    return []


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=ROOT, help="tree to scan")
    parser.add_argument("--list", action="store_true", help="print allowed open sites and exit")
    args = parser.parse_args()
    if args.list:
        for (rel, fn), reason in sorted(ALLOWED_OPEN_DISPATCH.items()):
            print(f"{rel}::{fn} — {reason}")
        return 0
    problems = audit(args.root.resolve())
    if problems:
        print("Cancellable dispatch audit failed:")
        for problem in problems:
            print(f"  {problem}")
        print("Run `python3 tools/ci/cancellable_dispatch_audit.py --list` for the allowed sites.")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
