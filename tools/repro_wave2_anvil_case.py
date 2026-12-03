#!/usr/bin/env python3
"""One Anvil case on both engines: setup, save, snapshot, reopen, typed assertions.

Shared by the Wave-2 minimal repros; the case id is a key in `CASES` in
`tools/anvil_roundtrip_mega.py` (`be:<block entity>` or `ent:<entity>`).

Exit status: 0 = the engines differ (the finding is reproduced), 1 = they
agree, 2 = the run failed (setup refused, server error).

Run: python3 tools/repro_wave2_anvil_<name>.py [--binary PATH] [--keep]
"""
import argparse
import shutil
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import anvil_roundtrip_mega as mega, lab  # noqa: E402


def differs(java, sunrise, case_id):
    return any(java[stage].get(case_id) != sunrise[stage].get(case_id) for stage in ('before', 'after'))


def main(case_id: str, argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, help='a built sunrise-client (default: cargo build --profile fast)')
    parser.add_argument('--keep', action='store_true', help='keep the run directory')
    args = parser.parse_args(argv)
    if case_id not in mega.CASE_INDEX:
        print(f'unknown case: {case_id}', file=sys.stderr)
        return 2
    case = mega.CASES[mega.CASE_INDEX[case_id]]
    binary = mega.resolve_binary(args.binary)
    (lab.LOCAL / 'wave2' / 'anvil').mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix='anvil-repro-', dir=str(lab.LOCAL / 'wave2' / 'anvil')))
    try:
        try:
            java = mega.run_roundtrip(work, 'java', None, [case], 'java', keep=args.keep)
            sunrise = mega.run_roundtrip(work, 'sunrise', binary, [case], 'sunrise', keep=args.keep)
        except (RuntimeError, AssertionError) as error:
            print(f'run failed: {error}', file=sys.stderr)
            return 2
        print('case:', case_id)
        for engine, result in (('java', java), ('sunrise', sunrise)):
            print(engine, 'before:', result['before'][case_id])
            print(engine, 'after :', result['after'][case_id])
            if case_id in mega.GENERATED:
                print(engine, 'saved id:', result['region'].get(case_id))
        return 0 if differs(java, sunrise, case_id) else 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == '__main__':
    argv = sys.argv[1:]
    case_id = argv.pop(0) if argv and not argv[0].startswith('-') else ''
    sys.exit(main(case_id, argv))
