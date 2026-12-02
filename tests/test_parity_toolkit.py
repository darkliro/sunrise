"""Unit tests for the parity-turbo toolkit upgrades (no game/JVM needed)."""
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from tools import mega_harness_driver as driver  # noqa: E402
from tools import parity_paths  # noqa: E402


def record(text, result=True):
    return {'cmd': '/data get entity @e[...] Foo',
            'messages': [[[text, [None, False, False, False, False, False]]]],
            'results': [[result, 1 if result else 0]]}


class CanonicalDiffTests(unittest.TestCase):
    def test_chat_style_and_typed_scalars_are_normalised(self):
        vanilla = {'messages': [[['Health: ', [None, False, False, False, False, False]],
                                 ['1', [16755200, False, False, False, False, False]]]],
                   'results': [[True, 1]]}
        rust = {'messages': [[['Health: ', [None, True, False, False, False, False]],
                              [' 1b ', [16733525, False, False, False, False, False]]]],
                'results': [[True, 1]]}
        self.assertEqual(driver.canonical(vanilla), driver.canonical(rust))

    def test_diff_is_one_line_per_field(self):
        vanilla = {'results': [[True, 1]], 'messages': []}
        rust = {'results': [[False, 0]], 'messages': []}
        lines = driver.diff_fields(vanilla, rust)
        self.assertEqual(len(lines), 2)  # results[0][0] and results[0][1]
        self.assertTrue(all(': vanilla=' in line and ' rust=' in line for line in lines))


class DdminTests(unittest.TestCase):
    def test_ddmin_returns_a_1_minimal_failing_subset(self):
        calls = []

        def fails(subset):
            calls.append(list(subset))
            return 'a' in subset and 'c' in subset

        self.assertEqual(driver.ddmin(list('abcdef'), fails), ['a', 'c'])
        self.assertGreater(len(calls), 1)

    def test_minimize_cluster_keeps_unrecorded_prerequisites(self):
        cluster = {'id': 'entity:Test', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/summon test', 'label': 'summon', 'record': False},
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'},
            {'op': 'cmd', 'cmd': '/data get B', 'label': 'b'},
            {'op': 'cmd', 'cmd': '/data get C', 'label': 'c'},
        ]}
        seen = []

        def runner(probe):
            seen.append([op['label'] for op in probe['ops']])
            return any(op['label'] == 'b' for op in probe['ops'])

        minimized, runs = driver.minimize_cluster(cluster, runner, max_runs=12)
        self.assertEqual([op['label'] for op in minimized], ['summon', 'b'])
        self.assertGreater(runs, 0)
        self.assertTrue(all(labels[0] == 'summon' for labels in seen))


class NonNoopTests(unittest.TestCase):
    def random_tick_cluster(self):
        return {'id': 'random_tick:wheat', 'kind': 'random_tick', 'ops': [
            {'op': 'random_tick'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 wheat[age=0]', 'label': 'wheat-outcome-0'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 wheat[age=1]', 'label': 'wheat-outcome-1'},
        ]}

    def test_initial_age_only_is_a_noop_suspect(self):
        cluster = self.random_tick_cluster()
        labels = ['#random_tick', 'wheat-outcome-0', 'wheat-outcome-1']
        records = [record('ok'), record('Test passed', True), record('Test failed', False)]
        verdict = driver.verify_non_noop(cluster, labels, records)
        self.assertTrue(verdict['suspect'])

    def test_grown_age_is_observable_state_change(self):
        cluster = self.random_tick_cluster()
        labels = ['#random_tick', 'wheat-outcome-0', 'wheat-outcome-1']
        records = [record('ok'), record('Test failed', False), record('Test passed', True)]
        self.assertFalse(driver.verify_non_noop(cluster, labels, records)['suspect'])

    def test_ai_tick_equal_before_after_is_flagged(self):
        cluster = {'id': 'ai_tick:Bee', 'kind': 'ai_tick', 'ops': [{'op': 'tick'}]}
        labels = ['health-before', 'health-after-20']
        verdict = driver.verify_non_noop(cluster, labels, [record('20'), record('20')])
        self.assertTrue(verdict['suspect'])


class QuarantineTests(unittest.TestCase):
    def test_legacy_string_ids_are_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            path.write_text(json.dumps(['entity:A', 'entity:B']))
            with mock.patch.object(driver, 'QUARANTINE', path):
                self.assertEqual(driver.quarantine_ids(), ['entity:A', 'entity:B'])

    def test_structured_ids_and_reasons_are_preserved(self):
        entries = [{'id': 'entity:Fixed', 'reason': 'r1', 'repro': 'tools/r1.py'},
                   {'id': 'entity:Broken', 'reason': 'r2', 'repro': 'tools/r2.py'}]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            report_path = Path(tmp) / 'quarantine-recheck.json'
            path.write_text(json.dumps(entries))
            matrix_data = {'domain': 'test', 'clusters': [
                {'id': 'entity:Fixed', 'plot': 0, 'ops': []},
                {'id': 'entity:Broken', 'plot': 1, 'ops': []},
            ]}
            fake = {'failed_clusters': ['entity:Broken'], 'results': [], 'work_dir': tmp}
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', report_path), \
                    mock.patch.object(driver, 'run_matrix', return_value=fake):
                report = driver.recheck_quarantine(matrix_data, auto_unquarantine=True, quiet=True)
                self.assertEqual(report['fixed'], ['entity:Fixed'])
                self.assertEqual(report['still_failing'], ['entity:Broken'])
                remaining = json.loads(path.read_text())
                self.assertEqual([e['id'] for e in remaining], ['entity:Broken'])
                self.assertEqual(remaining[0]['reason'], 'r2')
                self.assertEqual(json.loads(report_path.read_text())['still_failing'], ['entity:Broken'])
                # the real tools/ directory was never touched
                self.assertFalse((ROOT / 'tools' / 'quarantine-recheck.json').exists())


class PortabilityTests(unittest.TestCase):
    def test_explicit_root_is_honoured(self):
        root = parity_paths.resolve_root(ROOT)
        self.assertEqual(parity_paths.resolve_root(root), root)

    def test_no_absolute_build_paths_in_the_driver(self):
        for name in ('mega_harness_driver.py',):
            text = (ROOT / 'tools' / name).read_text(encoding='utf-8')
            self.assertNotIn('/srv/build/', text, name)

    def test_cli_documents_the_new_flags(self):
        import contextlib
        import io
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            driver.main(['--help'])
        for flag in ('--recheck-quarantine', '--auto-unquarantine', '--verify-non-noop',
                     '--no-ddmin', '--root'):
            self.assertIn(flag, out.getvalue())


if __name__ == '__main__':
    unittest.main()
