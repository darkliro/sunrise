#!/usr/bin/env python3
"""Anvil restart parity: a bounded Anvil case set on vanilla and Sunrise.

Runs `tools/anvil_roundtrip_mega.py` on the bounded cases below, which saves,
snapshots and reopens the same world on each engine and compares typed console
probes and persisted region-NBT ids. The pinned server JAR is authenticated
against the lock before the run; the report records the binary's SHA-256.
`tools/test_save_roundtrip_parity.py` remains the cross-engine Anvil proof.

Run: python3 tools/test_anvil_restart_parity.py [--binary PATH] [--keep]
"""
import argparse
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import anvil_roundtrip_mega as mega, entity_save_reload as esr  # noqa: E402
from tools import lab, test_rust_parity as base  # noqa: E402

CASES = ['stairs', 'chest', 'zombie', 'ent:lightning_bolt']


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, help='a built sunrise-client (default: cargo build --profile fast)')
    parser.add_argument('--keep', action='store_true', help='keep the run directory')
    args = parser.parse_args()
    base.verify_artifacts()  # the pinned server JAR and libraries, not a generated report
    binary = esr.sunrise_binary(args)
    argv = ['--only', ','.join(CASES), '--binary', str(binary), '--work-dir', str(lab.LOCAL / 'wave2' / 'anvil')]
    return mega.main(argv + (['--keep'] if args.keep else []))


if __name__ == '__main__':
    sys.exit(main())
