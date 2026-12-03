#!/usr/bin/env python3
"""Run the generated parity matrices in one JVM + Sunrise boot per domain.

This is the tracked, discoverable entry point (tools/parity.py runs
tools/test_*_parity.py): it generates every matrix under <root>/.local/turbo
from the prepared 26.3 registries, validates the cached ones, and then runs
each through tools/mega_harness_driver.py. A missing prepared root or binary
exits 1; a diverging cluster, a failed prerequisite witness or a no-op tick
plot also fails the harness. The random-tick domains need the command-harness op from
#7963, and say so when the checkout predates it.

    python3 tools/test_parity_matrix_parity.py [--domain D] [--binary PATH]
                                               [--root DIR] [--only ID,...]
"""
import argparse
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import gen_parity_matrix as gen, mega_harness_driver as driver, parity_paths  # noqa: E402

PARITY_RUST_SCOPE = ['crates/sunrise-gameplay/src/game/administration/']


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--root', help='Sunrise checkout root (default: SUNRISE_ROOT, git root, or cwd)')
    parser.add_argument('--domain', action='append', dest='domains', help='only this domain (repeatable)')
    parser.add_argument('--binary', type=Path, help='prebuilt sunrise-client (default: the root target)')
    parser.add_argument('--only', help='run only these cluster ids (comma separated)')
    parser.add_argument('--keep-work', action='store_true')
    args = parser.parse_args(argv)
    root = parity_paths.resolve_root(args.root or ROOT)
    prepared = parity_paths.prepared(root)
    if not (prepared / 'facts.json').is_file():
        print(f'parity matrix: missing prepared inputs at {prepared}; run the exporter first',
              file=sys.stderr)
        return 1
    binary = args.binary or parity_paths.binary(root)
    if not Path(binary).is_file():
        print(f'parity matrix: missing Sunrise binary at {binary}; pass --binary or set TURBO_BINARY',
              file=sys.stderr)
        return 1
    domains = args.domains or gen.DOMAINS
    try:
        written, _ = gen.generate(root, domains, verify_non_noop=True)
    except SystemExit as error:
        print(error)
        return 2
    only = [name for name in (args.only or '').split(',') if name]
    failed, suspects = [], []
    for path in written:
        matrix = json.loads(path.read_text(encoding='utf-8'))
        result = driver.run_matrix(matrix, binary=binary, only=only, include_quarantined=False,
                                   keep_work=args.keep_work, verify_noop=True, root=root)
        print(f'{path.name}: {result["passed"]}/{result["records"]} records, '
              f'{result["wall_seconds"]}s, {len(result["failed_clusters"])} failing clusters')
        failed += [(path.name, cid) for cid in result['failed_clusters']]
        suspects += [(path.name, cid) for cid in result['noop_suspects']]
    for path_name, cid in failed:
        print(f'  FAIL {path_name}:{cid}')
    for path_name, cid in suspects:
        print(f'  NOOP_SUSPECT {path_name}:{cid}')
    return 1 if failed or suspects else 0


if __name__ == '__main__':
    sys.exit(main())
