#!/usr/bin/env python3
"""Minimal repro check: a primed TNT's fuse across a Sunrise save/reload.

Wave 2 Anvil finding. With the world frozen before the summon, Sunrise was
reported to save fuse=N, then reopen the world and report N-1. The harness now
freezes the tick loop before the world's first tick; this script re-runs the
case through that path and reports whether the loss still reproduces.

Exit status: 0 = the fuse is the only field that changed (loss reproduced),
1 = it is not or another field changed, 2 = the run failed.

Run: python3 tools/repro_wave2_anvil_tnt_fuse.py [--binary PATH] [--keep]
"""
import argparse
import shutil
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import anvil_roundtrip_mega as mega, lab  # noqa: E402


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, help='a built sunrise-client (default: cargo build --profile fast)')
    parser.add_argument('--keep', action='store_true', help='keep the run directory')
    args = parser.parse_args(argv)
    case = mega.CASES[mega.CASE_INDEX['tnt']]
    binary = mega.resolve_binary(args.binary)
    (lab.LOCAL / 'wave2' / 'anvil').mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix='anvil-tnt-', dir=str(lab.LOCAL / 'wave2' / 'anvil')))
    try:
        try:
            result = mega.run_roundtrip(work, 'sunrise', binary, [case], 'tnt', keep=args.keep)
        except (RuntimeError, AssertionError) as error:
            print(f'run failed: {error}', file=sys.stderr)
            return 2
        before, after = result['before']['tnt'], result['after']['tnt']
        print('before:', before)
        print('after :', after)
        if result['problems']['before'] or result['problems']['after']:
            print('unexpected problems:', result['problems'])
            return 1
        differences = sorted(key for key in set(before) | set(after) if before.get(key) != after.get(key))
        print('differences:', differences)
        return 0 if differences == ['fuse/$'] else 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
