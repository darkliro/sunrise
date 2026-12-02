#!/usr/bin/env python3
"""Portable path resolution for the parity-turbo tooling.

The data root is a Sunrise checkout carrying ``.local/port-ledger/ledger.json``
(the same convention as parity-gap-finder).  Resolution order: ``--root``,
``SUNRISE_ROOT``, git toplevel, cwd/parents, then a prepared sibling directory.
No absolute build-machine path is compiled in.
"""
from __future__ import annotations

import os
import subprocess
from pathlib import Path

LEDGER_REL = Path(".local/port-ledger/ledger.json")


def is_root(path) -> bool:
    return (Path(path) / LEDGER_REL).is_file()


def _git_toplevel(start: Path):
    try:
        proc = subprocess.run(["git", "-C", str(start), "rev-parse", "--show-toplevel"],
                              capture_output=True, text=True, timeout=5)
    except (OSError, subprocess.SubprocessError):
        return None
    if proc.returncode == 0 and proc.stdout.strip():
        return Path(proc.stdout.strip()).resolve()
    return None


def resolve_root(explicit=None, start=None) -> Path:
    if explicit:
        return Path(explicit).expanduser().resolve()
    env = os.environ.get("SUNRISE_ROOT")
    if env:
        return Path(env).expanduser().resolve()
    here = Path(start or Path.cwd()).resolve()
    git_root = _git_toplevel(here)
    candidates = ([git_root] if git_root else []) + [here, *here.parents]
    seen = set()
    for candidate in candidates:
        if candidate in seen:
            continue
        seen.add(candidate)
        if is_root(candidate):
            return candidate
    try:
        siblings = sorted(p for p in here.parent.iterdir() if p.is_dir() and is_root(p))
    except OSError:
        siblings = []
    if siblings:
        return siblings[0].resolve()
    return (git_root or here).resolve()


def prepared(root=None) -> Path:
    return resolve_root(root) / ".local" / "sunrise-client" / "26.3"


def ledger(root=None) -> Path:
    return resolve_root(root) / LEDGER_REL


def gap_dir(root=None) -> Path:
    env = os.environ.get("PARITY_GAP_DIR")
    if env:
        return Path(env).expanduser().resolve()
    base = resolve_root(root)
    for candidate in (base.parent / "parity-gap-finder", base / "parity-gap-finder"):
        if (candidate / "action-plan.json").is_file():
            return candidate.resolve()
    return (base.parent / "parity-gap-finder").resolve()


def binary(root=None) -> Path:
    env = os.environ.get("TURBO_BINARY")
    if env:
        return Path(env).expanduser().resolve()
    base = resolve_root(root)
    for candidate in (base.parent / "target" / "fast" / "sunrise-client",
                      base / "target" / "fast" / "sunrise-client"):
        if candidate.is_file():
            return candidate
    return (base.parent / "target" / "fast" / "sunrise-client").resolve()


def cargo_target(root=None) -> Path:
    return binary(root).parents[1] if binary(root).parent.name == "fast" else resolve_root(root).parent / "target"
