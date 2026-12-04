#!/usr/bin/env python3
"""Portable path resolution for the parity-turbo tooling: one checkout owns its sources, resources and binary."""
from __future__ import annotations

import hashlib
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))
from tools import lab  # noqa: E402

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
    """Explicit root, then ``SUNRISE_ROOT``, then the git top-level, then the working directory."""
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
    return resolve_root(root) / lab.RESOURCES.relative_to(lab.ROOT)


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


def cargo_target(root=None) -> Path:
    """The Cargo target directory bound to ``root``; never a sibling's by guess."""
    env = os.environ.get("CARGO_TARGET_DIR")
    if env:
        return Path(env).expanduser().resolve()
    return resolve_root(root) / "target"


def _env_binary():
    env = os.environ.get("TURBO_BINARY")
    return Path(env).expanduser().resolve() if env else None


def binary(root=None) -> Path:
    env = _env_binary()
    if env:
        return env
    return _default_binary(root)


def _default_binary(root=None) -> Path:
    return lab.binary(cargo_target(root) / "fast", "sunrise-client").resolve()


def git_head(root=None):
    try:
        proc = subprocess.run(["git", "-C", str(resolve_root(root)), "rev-parse", "HEAD"],
                              capture_output=True, text=True, timeout=5)
    except (OSError, subprocess.SubprocessError):
        return None
    return proc.stdout.strip() if proc.returncode == 0 and proc.stdout.strip() else None


def digest(path) -> str:
    hasher = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


_DIGESTS = {}


def cached_digest(path) -> str:
    candidate = Path(path)
    key = (str(candidate), candidate.stat().st_mtime_ns, candidate.stat().st_size)
    if key not in _DIGESTS:
        _DIGESTS[key] = digest(candidate)
    return _DIGESTS[key]


def provenance(root=None, binary=None) -> dict:
    """Bind source checkout, prepared resources and binary to one root."""
    base = resolve_root(root)
    default = _default_binary(base)
    explicit = Path(binary).expanduser().resolve() if binary is not None else _env_binary()
    candidate = explicit or default
    return {
        "root": str(base),
        "git_head": git_head(base),
        "prepared": str(prepared(base)),
        "cargo_target": str(cargo_target(base)),
        "binary": str(candidate),
        "binary_present": candidate.is_file(),
        "binary_sha256": cached_digest(candidate) if candidate.is_file() else None,
        "binary_override": candidate != default,
    }
