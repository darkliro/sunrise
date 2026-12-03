#!/usr/bin/env python3
"""Portable path resolution for the parity-turbo tooling.

One checkout owns everything a run uses: the data root carries
``.local/port-ledger/ledger.json`` (the same convention as parity-gap-finder),
``.local/sunrise-client/<version>`` holds the prepared resources, ``tools/``
holds the oracle scripts and the Cargo target directory holds the binary.
Resolution order for the root: ``--root``, ``SUNRISE_ROOT``, git toplevel,
cwd/parents, then a prepared sibling directory.  No absolute build-machine
path is compiled in.

The binary is never taken from a sibling checkout's build: it comes from this
root's Cargo target (``CARGO_TARGET_DIR`` when set, ``<root>/target``
otherwise) unless ``TURBO_BINARY`` names one explicitly.  ``provenance``
records the root, its git head and the binary's digest, so a report can name
the exact source/binary pair it ran.
"""
from __future__ import annotations

import hashlib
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


def cargo_target(root=None) -> Path:
    """The Cargo target directory bound to ``root``; never a sibling's by guess."""
    env = os.environ.get("CARGO_TARGET_DIR")
    if env:
        return Path(env).expanduser().resolve()
    return resolve_root(root) / "target"


def binary(root=None) -> Path:
    env = os.environ.get("TURBO_BINARY")
    if env:
        return Path(env).expanduser().resolve()
    target = cargo_target(root)
    for name in ("sunrise-client", "sunrise-client.exe"):
        candidate = target / "fast" / name
        if candidate.is_file():
            return candidate
    return (target / "fast" / "sunrise-client").resolve()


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


def provenance(root=None) -> dict:
    """Bind source checkout, prepared resources and binary to one root."""
    base = resolve_root(root)
    candidate = binary(base)
    return {
        "root": str(base),
        "git_head": git_head(base),
        "prepared": str(prepared(base)),
        "cargo_target": str(cargo_target(base)),
        "binary": str(candidate),
        "binary_present": candidate.is_file(),
        "binary_sha256": cached_digest(candidate) if candidate.is_file() else None,
        "binary_override": bool(os.environ.get("TURBO_BINARY")),
    }
