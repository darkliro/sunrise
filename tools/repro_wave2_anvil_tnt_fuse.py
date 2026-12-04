#!/usr/bin/env python3
"""Minimal repro check: a primed TNT's fuse drops by exactly one across a Sunrise save/reload (exit 0 only then)."""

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
    keep = args.keep
    mega.load_cases()
    mega.verify_artifacts()
    case = mega.CASES[mega.CASE_INDEX['tnt']]
    binary = mega.resolve_binary(args.binary)
    (lab.LOCAL / 'wave2' / 'anvil').mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix='anvil-tnt-', dir=str(lab.LOCAL / 'wave2' / 'anvil')))
    try:
        try:
            result = mega.run_roundtrip(work, 'sunrise', binary, [case], 'tnt', keep=True)
        except (RuntimeError, AssertionError) as error:
            keep = True
            print(f'run failed: {error}; report kept at {work}', file=sys.stderr)
            return 2
        before, after = result['before']['tnt'], result['after']['tnt']
        print('before:', before)
        print('after :', after)
        if result['problems']['before'] or result['problems']['after']:
            keep = True
            print('unexpected problems:', result['problems'], f'; report kept at {work}')
            return 1
        differences = sorted(key for key in set(before) | set(after) if before.get(key) != after.get(key))
        print('differences:', differences)
        before_fuse, after_fuse = before.get('fuse/$'), after.get('fuse/$')
        exact = (isinstance(before_fuse, tuple) and len(before_fuse) == 2 and before_fuse[0] == 's'
                 and isinstance(before_fuse[1], int) and after_fuse == ('s', before_fuse[1] - 1))
        print('exact one-tick loss:', exact)
        if differences != ['fuse/$'] or not exact:
            keep = True
            print(f'no exact one-tick loss; report kept at {work}')
            return 1
        return 0
    finally:
        if not keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
