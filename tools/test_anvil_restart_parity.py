#!/usr/bin/env python3
"""Anvil restart parity on a bounded Anvil case set (pilots plus generated payload cases) on vanilla and Sunrise."""
import argparse
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import anvil_roundtrip_mega as mega  # noqa: E402

CASES = ['stairs', 'chest', 'zombie', 'ent:lightning_bolt',
         'ent:firework_rocket', 'ent:item', 'ent:ominous_item_spawner']


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, help='a built sunrise-client (default: cargo build --profile fast)')
    parser.add_argument('--keep', action='store_true', help='keep the run directory')
    args = parser.parse_args()
    argv = ['--only', ','.join(CASES)]
    if args.binary:
        argv += ['--binary', str(args.binary)]
    return mega.main(argv + (['--keep'] if args.keep else []))


if __name__ == '__main__':
    sys.exit(main())
