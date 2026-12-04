#!/usr/bin/env python3
"""Generate and run every parity matrix under one root, failing on any diverging, gated or no-op case."""
import argparse
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import gen_parity_matrix as gen, lab, mega_harness_driver as driver, parity_paths  # noqa: E402

PARITY_RUST_SCOPE = ['crates/sunrise-gameplay/src/game/administration/']


def ensure_binary(root, explicit=None):
    """The prebuilt client, building the command the parity prewarm also greps for."""
    if explicit is not None:
        return Path(explicit)
    binary = parity_paths.binary(root)
    if binary.is_file():
        return binary
    command = ['cargo', 'build', '--profile', 'fast', '-p',
               'sunrise-game', '--bin', 'sunrise-client', *lab.VANILLA_GAME]
    print(f'parity matrix: building {binary} with {" ".join(command)}', file=sys.stderr)
    try:
        result = subprocess.run(command, cwd=root)
    except OSError as error:
        print(f'parity matrix: could not run cargo: {error}', file=sys.stderr)
        return None
    if result.returncode:
        print(f'parity matrix: cargo build failed ({result.returncode})', file=sys.stderr)
        return None
    return parity_paths.binary(root)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--root', help='Sunrise checkout root (default: SUNRISE_ROOT, git root, or cwd)')
    parser.add_argument('--domain', action='append', dest='domains', help='only this domain (repeatable)')
    parser.add_argument('--binary', type=Path,
                        help='prebuilt sunrise-client (default: the root target, built when absent)')
    parser.add_argument('--only', help='run only these cluster ids (comma separated)')
    parser.add_argument('--keep-work', action='store_true')
    args = parser.parse_args(argv)
    root = parity_paths.resolve_root(args.root or ROOT)
    prepared = parity_paths.prepared(root)
    missing = [name for name in ('facts.json', 'block-behaviours.json', 'entity-types.json')
               if not (prepared / name).is_file()]
    if missing:
        print(f'parity matrix: missing prepared inputs {", ".join(missing)} at {prepared}; '
              'run the exporter first', file=sys.stderr)
        return 1
    binary = ensure_binary(root, args.binary)
    if binary is None or not binary.is_file():
        print(f'parity matrix: missing Sunrise binary at {binary or parity_paths.binary(root)}; '
              'pass --binary or set TURBO_BINARY', file=sys.stderr)
        return 1
    runnable, gated = gen.runnable_domains(root, args.domains)
    for domain in args.domains or ():
        if domain in gated:
            print(f'parity matrix: {domain} cannot run here: {gated[domain]}', file=sys.stderr)
            return 2
    for domain, reason in sorted(gated.items()):
        print(f'parity matrix: skipping {domain}: {reason}', file=sys.stderr)
    try:
        written, noop_failed = gen.generate(root, runnable, verify_non_noop=True)
    except SystemExit as error:
        print(error, file=sys.stderr)
        return 2
    only = [name for name in (args.only or '').split(',') if name]
    matrices = [(path, json.loads(path.read_text(encoding='utf-8'))) for path in written]
    if only:
        matrices = [(path, data) for path, data in matrices
                    if any(cluster.get('id') in only for cluster in data.get('clusters') or ())]
        known = {cluster.get('id') for _path, data in matrices for cluster in data.get('clusters') or ()}
        unknown = sorted(set(only) - known)
        if unknown:
            print(f'parity matrix: --only names unknown case(s): {", ".join(unknown)}',
                  file=sys.stderr)
            return 2
    failed = []
    for path, matrix in matrices:
        ids = {cluster.get('id') for cluster in matrix.get('clusters') or ()}
        selected = [cid for cid in only if cid in ids]
        result = driver.run_matrix(matrix, binary=binary, only=selected or None,
                                   include_quarantined=False, keep_work=args.keep_work,
                                   verify_noop=True, root=root)
        print(f'{path.name}: {result["passed"]}/{result["records"]} records, '
              f'{result["wall_seconds"]}s, {len(result["failed_clusters"])} failing clusters')
        if driver.run_failed(result):
            failed.append((path.name, result))
        for cid in result['failed_clusters']:
            print(f'  FAIL {path.name}:{cid}')
        for mismatch in result['preamble']['mismatches']:
            print(f'  PREAMBLE FAIL {path.name}:{mismatch["label"]}')
        for row in result['unattributed']:
            print(f'  UNATTRIBUTED {path.name}: {row}')
        for cid in result['noop_suspects']:
            print(f'  NOOP_SUSPECT {path.name}:{cid}')
        for row in result['repro_unverified']:
            print(f'  REPRO NOT VERIFIED {path.name}:{row["cluster"]}')
    return 1 if failed or noop_failed else 0


if __name__ == '__main__':
    sys.exit(main())
