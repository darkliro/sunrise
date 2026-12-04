"""Unit tests for the parity-turbo toolkit upgrades (no game/JVM needed)."""
import ast
import json
import os
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from tools import mega_harness_driver as driver  # noqa: E402
from tools import parity_paths  # noqa: E402


def record(text, result=True, style=None):
    return {'cmd': '/data get entity @e[...] Foo',
            'messages': [[[text, [style, False, False, False, False, False]]]],
            'results': [[result, 1 if result else 0]]}


def typed(text, results=[[True, 1]]):
    row = record(text)
    row['results'] = results
    return row


class StrictVerdictTests(unittest.TestCase):
    """The exit verdict is the strict contract; canonical() is diagnostics only."""

    def assert_strict_but_canonical_equal(self, vanilla, rust):
        self.assertEqual(driver.canonical(vanilla), driver.canonical(rust),
                         'the canonical view must still look equal (diagnostics only)')
        self.assertTrue(driver.strict_mismatches([vanilla], [rust], [{}]),
                        'strict verdict must fail on a typed/bit-exact difference')

    def test_nbt_suffixes_are_typed(self):
        for left, right in (('1b', '1L'), ('1b', '1'), ('1L', '1')):
            with self.subTest(left=left, right=right):
                self.assert_strict_but_canonical_equal(record(left), record(right))

    def test_longs_above_2_53_keep_every_bit(self):
        self.assert_strict_but_canonical_equal(record('9007199254740993'),
                                               record('9007199254740992'))

    def test_signed_zero_float_and_double(self):
        self.assert_strict_but_canonical_equal(record('-0.0f'), record('0.0f'))
        self.assert_strict_but_canonical_equal(record('-0.0d'), record('0.0d'))

    def test_leading_zero_integer_is_not_a_number(self):
        self.assert_strict_but_canonical_equal(record('"001"'), record('1'))

    def test_boolean_and_integer_results_are_distinct(self):
        vanilla = {'cmd': '/x', 'messages': [], 'results': [[False, 0]]}
        rust = {'cmd': '/x', 'messages': [], 'results': [[0, 0]]}
        self.assert_strict_but_canonical_equal(vanilla, rust)

    def test_int_and_float_results_are_distinct(self):
        vanilla = {'cmd': '/x', 'messages': [], 'results': [[True, 1]]}
        rust = {'cmd': '/x', 'messages': [], 'results': [[True, 1.0]]}
        self.assert_strict_but_canonical_equal(vanilla, rust)

    def test_chat_styles_are_strict(self):
        self.assert_strict_but_canonical_equal(record('Health: 1', style=None),
                                               record('Health: 1', style=16755200))

    def test_equal_records_pass(self):
        left = record('1b')
        right = json.loads(json.dumps(left))
        self.assertEqual(driver.strict_mismatches([left], [right], [{}]), [])

    def test_presence_only_comparison_exempts_raw_counts(self):
        op = [{'comparison': 'positive_result'}]
        vanilla = typed('/x', [[True, 1]])
        rust = typed('/x', [[True, 7]])
        self.assertEqual(driver.strict_mismatches([vanilla], [rust], op), [])
        absent = typed('/x', [[False, 0]])
        rows = driver.strict_mismatches([vanilla], [absent], op)
        self.assertEqual([row['kind'] for row in rows], ['positive_result'])

    def test_debug_stop_exempts_only_result_counts(self):
        vanilla = typed('/debug stop', [[True, 123]])
        rust = typed('/debug stop', [[True, 456]])
        for row in (vanilla, rust):
            row['cmd'] = '/debug stop'
        self.assertEqual(driver.strict_mismatches([vanilla], [rust], [{}]), [])
        styled = record('done', style=16755200)
        plain = record('done')
        rows = driver.strict_mismatches([plain], [styled], [{}])
        self.assertEqual([row['kind'] for row in rows], ['messages'])
        different = dict(vanilla)
        different['state'] = {'x': 0.0}
        vanilla_state = dict(vanilla)
        vanilla_state['state'] = {'x': -0.0}
        rows = driver.strict_mismatches([vanilla_state], [different], [{}])
        self.assertEqual([row['kind'] for row in rows], ['state'])

    def test_diff_is_one_line_per_field(self):
        vanilla = {'results': [[True, 1]], 'messages': []}
        rust = {'results': [[False, 0]], 'messages': []}
        lines = driver.diff_fields(vanilla, rust)
        self.assertEqual(len(lines), 2)  # results[0][0] and results[0][1]
        self.assertTrue(all(': vanilla=' in line and ' rust=' in line for line in lines))

    def test_recorded_kinds_mirror_the_command_runner(self):
        runner = driver.runner_module()
        source = Path(runner.__file__).read_text(encoding='utf-8')
        match = re.search(r"recorded_ops = \[op for op in script if op\['op'\] in \((.*?)\)",
                          source, re.S)
        self.assertIsNotNone(match, 'the command runner recorded-op set moved')
        kinds = frozenset(re.findall(r"'([a-z_]+)'", match.group(1)))
        self.assertEqual(driver.RECORDED_KINDS, kinds)

    def test_random_tick_records_only_when_flagged(self):
        cluster = {'id': 'c', 'plot': 0, 'ops': [
            {'op': 'random_tick'},
            {'op': 'random_tick', 'record': False},
            {'op': 'random_tick', 'record': True},
            {'op': 'tick', 'record': True},
        ]}
        self.assertEqual(driver._recorded_ops(cluster),
                         [cluster['ops'][2], cluster['ops'][3]])
        self.assertEqual(driver._label_map(cluster), ['#random_tick', '#tick'])

    def test_every_recorded_kind_gets_a_label_and_position(self):
        cluster = {'id': 'c', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/x', 'label': 'unrecorded', 'record': False},
            {'op': 'chunk_ready', 'label': 'ready'},
            {'op': 'tick', 'n': 1, 'record': True},
        ]}
        self.assertEqual([op['op'] for op in driver._recorded_ops(cluster)],
                         ['chunk_ready', 'tick'])
        self.assertEqual(driver._label_map(cluster), ['ready', '#tick'])


class RunVerdictTests(unittest.TestCase):
    def test_a_typed_mismatch_fails_the_run_and_emits_a_verified_repro(self):
        cluster = {'id': 'entity:Typed', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get a', 'label': 'typed-a'},
            {'op': 'cmd', 'cmd': '/data get b', 'label': 'typed-b'},
        ]}
        preamble_ops = [op for op in driver.preamble([0]) if driver._recorded(op)]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            work = tmp / 'work'
            binary = tmp / 'sunrise-client'
            binary.write_text('binary')
            report = {'schema': 1, 'commands': len(preamble_ops) + 2, 'mismatches': 1,
                      'groups': [{'group': 'setup', 'commands': 0},
                                 {'group': driver.PREAMBLE_GROUP, 'commands': len(preamble_ops)},
                                 {'group': cluster['id'], 'commands': 2}]}
            preamble_records = [record('ok') for _ in preamble_ops]
            vanilla_records = preamble_records + [record('1b'), record('2')]
            rust_records = preamble_records + [record('1L'), record('2')]

            def fake_runner(base, groups_path, binary_path, run_dir, timeout, limit=500):
                run_dir.mkdir(parents=True, exist_ok=True)
                (run_dir / 'report.json').write_text(json.dumps(report))
                (run_dir / 'vanilla.jsonl').write_text(
                    ''.join(json.dumps(row) + '\n' for row in vanilla_records))
                (run_dir / 'rust.jsonl').write_text(
                    ''.join(json.dumps(row) + '\n' for row in rust_records))
                return mock.Mock(returncode=1), 'mismatch'

            with mock.patch.object(driver, '_run_runner', side_effect=fake_runner), \
                    mock.patch.object(driver, '_verify_repro', return_value=(1, 'fails', True)):
                result = driver.run_matrix({'domain': 'test', 'clusters': [cluster]},
                                           binary=binary, work_dir=work, isolate=True,
                                           minimize=False, root=Path(driver.ROOT),
                                           write_last=False, quiet=True)
            self.assertTrue(driver.run_failed(result))
            self.assertEqual(result['failed_clusters'], ['entity:Typed'])
            self.assertEqual(result['results'][0]['mismatches'][0]['label'], 'typed-a')
            self.assertEqual(result['preamble']['mismatches'], [])
            self.assertTrue(result['results'][0]['repro_verified'])
            self.assertTrue(result['results'][0]['repro_signature_matches'])
            self.assertTrue((work / result['results'][0]['repro']).is_file())

    def test_a_wrapper_with_another_failure_is_not_verified(self):
        cluster = {'id': 'entity:Typed', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get a', 'label': 'typed-a'},
            {'op': 'cmd', 'cmd': '/data get b', 'label': 'typed-b'},
        ]}
        preamble_ops = [op for op in driver.preamble([0]) if driver._recorded(op)]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            work = tmp / 'work'
            binary = tmp / 'sunrise-client'
            binary.write_text('binary')
            report = {'schema': 1, 'commands': len(preamble_ops) + 2, 'mismatches': 1,
                      'groups': [{'group': 'setup', 'commands': 0},
                                 {'group': driver.PREAMBLE_GROUP, 'commands': len(preamble_ops)},
                                 {'group': cluster['id'], 'commands': 2}]}
            preamble_records = [record('ok') for _ in preamble_ops]
            vanilla_records = preamble_records + [record('1b'), record('2')]
            rust_records = preamble_records + [record('1L'), record('2')]

            def fake_runner(base, groups_path, binary_path, run_dir, timeout, limit=500):
                run_dir.mkdir(parents=True, exist_ok=True)
                (run_dir / 'report.json').write_text(json.dumps(report))
                (run_dir / 'vanilla.jsonl').write_text(
                    ''.join(json.dumps(row) + '\n' for row in vanilla_records))
                (run_dir / 'rust.jsonl').write_text(
                    ''.join(json.dumps(row) + '\n' for row in rust_records))
                return mock.Mock(returncode=1), 'mismatch'

            with mock.patch.object(driver, '_run_runner', side_effect=fake_runner), \
                    mock.patch.object(driver, '_verify_repro', return_value=(1, 'fails', False)):
                result = driver.run_matrix({'domain': 'test', 'clusters': [cluster]},
                                           binary=binary, work_dir=work, isolate=True,
                                           minimize=False, root=Path(driver.ROOT),
                                           write_last=False, quiet=True)
            self.assertFalse(result['results'][0]['repro_verified'])
            self.assertIsNone(result['results'][0]['repro'])
            self.assertTrue(result['repro_unverified'])
            self.assertFalse((work / result['repro_unverified'][0]['repro']).exists())
            self.assertTrue(driver.run_failed(result))


class ReproSignatureTests(unittest.TestCase):
    def run_wrapper(self, produced, preamble=None, extra=None):
        def fake_run(command, cwd, env, timeout):
            run_dir = Path(command[command.index('--work-dir') + 1])
            run_dir.mkdir(parents=True, exist_ok=True)
            rows = [{'signatures': produced}]
            if extra is not None:
                rows.append(extra)
            report = {'results': rows, 'preamble': preamble or {'mismatches': []},
                      'unattributed': []}
            (run_dir / 'turbo-report.json').write_text(json.dumps(report))
            return mock.Mock(returncode=1, stdout='', stderr='', timed_out=False)
        return fake_run

    def test_wrapper_must_reproduce_the_same_signature(self):
        target = [['messages', '/x', '[[["1b"]]]', '[[["1"]]]', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            with mock.patch.object(driver, '_run_process',
                                   side_effect=self.run_wrapper(target)):
                code, _, same = driver._verify_repro(
                    tmp / 'repro.py', tmp / 'binary', Path(driver.ROOT), tmp, 5, target)
            self.assertEqual((code, same), (1, True))
            with mock.patch.object(driver, '_run_process',
                                   side_effect=self.run_wrapper([['results', '/y']])):
                code, _, same = driver._verify_repro(
                    tmp / 'repro.py', tmp / 'binary', Path(driver.ROOT), tmp, 5, target)
            self.assertEqual((code, same), (1, False))

    def test_wrapper_must_not_add_or_borrow_signatures(self):
        target = [['messages', '/x', 'a', 'b', '[]', '[]']]
        borrowed = ['messages', '/other', 'a', 'b', '[]', '[]']
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            with mock.patch.object(driver, '_run_process',
                                   side_effect=self.run_wrapper(target, extra={'signatures': [borrowed]})):
                code, _, same = driver._verify_repro(
                    tmp / 'repro.py', tmp / 'binary', Path(driver.ROOT), tmp, 5, target)
            self.assertEqual((code, same), (1, False))

    def test_wrapper_with_a_failing_preamble_is_not_verified(self):
        target = [['messages', '/x', 'a', 'b', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            preamble = {'mismatches': [{'label': 'preamble[0]', 'kind': 'messages'}]}
            with mock.patch.object(driver, '_run_process',
                                   side_effect=self.run_wrapper(target, preamble=preamble)):
                code, _, same = driver._verify_repro(
                    tmp / 'repro.py', tmp / 'binary', Path(driver.ROOT), tmp, 5, target)
            self.assertEqual((code, same), (1, False))

    def test_a_timeout_is_a_distinct_failed_verification(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            proc = mock.Mock(returncode=None, stdout='partial', stderr='', timed_out=True)
            with mock.patch.object(driver, '_run_process', return_value=proc):
                code, log, same = driver._verify_repro(
                    tmp / 'repro.py', tmp / 'binary', Path(driver.ROOT), tmp, 5, [])
            self.assertEqual((code, same), (124, False))
            self.assertIn('timeout after 5s', log)


class DdminTests(unittest.TestCase):
    def cluster(self):
        return {'id': 'entity:Test', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/summon test', 'label': 'summon', 'record': False},
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'},
            {'op': 'cmd', 'cmd': '/data get B', 'label': 'b'},
            {'op': 'cmd', 'cmd': '/data get C', 'label': 'c'},
            {'op': 'cmd', 'cmd': '/data get D', 'label': 'd'},
        ]}

    def test_ddmin_returns_a_1_minimal_failing_subset(self):
        calls = []

        def fails(subset):
            calls.append(list(subset))
            return 'a' in subset and 'c' in subset

        self.assertEqual(driver.ddmin(list('abcdef'), fails), ['a', 'c'])
        self.assertGreater(len(calls), 1)

    def test_probes_keep_original_order_and_prerequisites(self):
        cluster = self.cluster()
        original = [op['label'] for op in cluster['ops']]
        signature = driver.failure_signature('messages', record('1'), record('2'))
        probes = []

        def runner(probe):
            labels = [op['label'] for op in probe['ops']]
            probes.append(labels)
            self.assertEqual(labels, [op for op in original if op in labels])
            self.assertEqual(labels[0], 'summon')
            return frozenset({tuple(signature)}) if {'a', 'd'} <= set(labels) else frozenset()

        minimized, runs, minimal, verified = driver.minimize_cluster(
            cluster, runner, [signature], max_runs=24)
        self.assertEqual([op['label'] for op in minimized], ['summon', 'a', 'd'])
        self.assertTrue(minimal)
        self.assertTrue(verified)
        self.assertGreater(runs, 0)

    def test_a_different_failure_signature_is_not_accepted(self):
        cluster = self.cluster()
        target = driver.failure_signature('messages', record('1'), record('2'))
        other = driver.failure_signature('results', record('3'), record('4'))

        def runner(probe):
            labels = [op['label'] for op in probe['ops']]
            return frozenset({tuple(other)}) if {'a', 'd'} <= set(labels) else frozenset()

        minimized, runs, minimal, verified = driver.minimize_cluster(
            cluster, runner, [target], max_runs=24)
        self.assertEqual([op['label'] for op in minimized],
                         ['summon', 'a', 'b', 'c', 'd'])
        self.assertFalse(minimal)
        self.assertFalse(verified)

    def test_a_budget_hit_is_not_called_minimal(self):
        cluster = self.cluster()
        target = driver.failure_signature('messages', record('1'), record('2'))

        def runner(probe):
            return frozenset({tuple(target)})

        minimized, runs, minimal, verified = driver.minimize_cluster(
            cluster, runner, [target], max_runs=1)
        self.assertEqual([op['label'] for op in minimized],
                         ['summon', 'a', 'b', 'c', 'd'])
        self.assertFalse(minimal)
        self.assertFalse(verified)
        self.assertEqual(runs, 1)

    def test_exact_budget_boundary_returns_the_original_script(self):
        cluster = self.cluster()
        signature = driver.failure_signature('messages', record('1'), record('2'))

        def runner(probe):
            return frozenset({tuple(signature)})

        _, calls, minimal, verified = driver.minimize_cluster(
            cluster, runner, [signature], max_runs=99)
        self.assertTrue(minimal)
        self.assertTrue(verified)
        ddmin_calls = calls - 2  # the standalone baseline and the final verification
        minimized, boundary_calls, minimal, verified = driver.minimize_cluster(
            cluster, runner, [signature], max_runs=ddmin_calls)
        self.assertEqual(boundary_calls, ddmin_calls)
        self.assertEqual([op['label'] for op in minimized],
                         ['summon', 'a', 'b', 'c', 'd'])
        self.assertFalse(minimal)
        self.assertFalse(verified)

    def test_a_case_that_does_not_reproduce_standalone_is_not_reduced(self):
        cluster = self.cluster()
        signature = driver.failure_signature('messages', record('1'), record('2'))

        def runner(probe):
            return frozenset()

        minimized, runs, minimal, verified = driver.minimize_cluster(
            cluster, runner, [signature], max_runs=24)
        self.assertEqual([op['label'] for op in minimized],
                         ['summon', 'a', 'b', 'c', 'd'])
        self.assertEqual(runs, 1)
        self.assertFalse(minimal)
        self.assertFalse(verified)

    def test_a_broken_probe_does_not_abort_minimization(self):
        cluster = self.cluster()
        signature = driver.failure_signature('messages', record('1'), record('2'))

        def runner(probe):
            labels = [op['label'] for op in probe['ops']]
            if 'a' not in labels:
                raise SystemExit('broken probe')
            return frozenset({tuple(signature)}) if {'a', 'd'} <= set(labels) else frozenset()

        minimized, runs, minimal, verified = driver.minimize_cluster(
            cluster, runner, [signature], max_runs=24)
        self.assertEqual([op['label'] for op in minimized], ['summon', 'a', 'd'])
        self.assertTrue(minimal)
        self.assertTrue(verified)

    def test_repro_wrapper_carries_the_run_flags_and_lives_under_output(self):
        cluster = self.cluster()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'repro' / 'repro_turbo_entity_Test.py'
            driver.write_repro(cluster, path, args=['--no-isolate', '--no-ddmin',
                                                    '--include-quarantined'])
            text = path.read_text(encoding='utf-8')
            for flag in ('--no-isolate', '--no-ddmin', '--include-quarantined'):
                self.assertIn(flag, text)
            self.assertIn('m.main(ARGS + sys.argv[1:])', text)
            self.assertTrue(os.access(path, os.X_OK))
            self.assertEqual(path.parent.name, 'repro')

    def test_wrapper_header_is_constant_and_the_id_is_serialized(self):
        cluster = self.cluster()
        cluster['id'] = 'entity:"""\nimport os\nos.system("boom") #'
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'repro.py'
            driver.write_repro(cluster, path)
            text = path.read_text(encoding='utf-8')
            tree = ast.parse(text)
            self.assertEqual(ast.get_docstring(tree),
                             'Auto-isolated minimal repro generated by mega_harness_driver.py.')
            assignment = next(node for node in tree.body
                              if isinstance(node, ast.Assign) and node.targets[0].id == 'ARGS')
            argv = ast.literal_eval(assignment.value)
            payload = json.loads(argv[argv.index('--inline') + 1])
            self.assertEqual(payload['clusters'][0]['id'], cluster['id'])


class PreambleTests(unittest.TestCase):
    def force_commands(self, count):
        return [(op.get('label'), op.get('cmd')) for op in driver.preamble(count)
                if str(op.get('label', '')).endswith('-force')]

    def test_each_forceload_request_stays_under_the_chunk_limit(self):
        for plots in ([0], list(range(84)), list(range(97)), list(range(104))):
            with self.subTest(plots=(plots[0], len(plots))):
                requests = self.force_commands(plots)
                self.assertEqual(len(requests), len(plots) + 1)  # + control
                for _, command in requests:
                    match = re.fullmatch(r'/forceload add (-?\d+) (-?\d+)', command)
                    self.assertIsNotNone(match, command)
                self.assertEqual(driver.plot_chunk_count(), 1)
                self.assertLessEqual(driver.plot_chunk_count(), driver.MAX_FORCELOAD_CHUNKS)
                for op in driver.preamble(plots):
                    if str(op.get('label', '')).endswith('-force'):
                        self.assertTrue(driver._recorded(op))
                        self.assertEqual(op.get('expect_result'), 1)

    def test_tickets_are_requested_before_any_fill(self):
        ops = driver.preamble([0, 1, 2])
        labels = [op.get('label') for op in ops]
        last_force = max(i for i, label in enumerate(labels) if str(label).endswith('-force'))
        first_fill = min(i for i, label in enumerate(labels) if str(label).endswith('-floor'))
        self.assertLess(last_force, first_fill)

    def test_settle_waits_for_every_plot_and_control_chunk(self):
        ops = driver.preamble([0, 2, 5])
        settle = next(op for op in ops if op['op'] == 'settle')
        self.assertEqual(sorted(settle['required_chunks']), [[-1, 0], [0, 0], [2, 0], [5, 0]])

    def test_fire_spread_radius_replaces_obsolete_do_fire_tick(self):
        commands = [op.get('cmd', '') for op in driver.preamble([0])]
        self.assertTrue(any('fire_spread_radius_around_player 0' in c for c in commands))
        self.assertFalse(any('doFireTick' in c for c in commands))

    def test_control_plot_does_not_follow_the_highest_selected_plot(self):
        controls = []
        for count in (1, 4, 9):
            ops = driver.preamble(list(range(count)))
            controls.append([op.get('cmd') for op in ops
                             if op.get('label') in ('control-force', 'control-floor', 'owner-position')])
        self.assertEqual(controls[0], controls[1])
        self.assertEqual(controls[1], controls[2])

    def test_preamble_state_is_verified_on_both_engines(self):
        ops = driver.preamble([0])
        recorded = [op['label'] for op in ops if driver._recorded(op)]
        for label in ('check-spawn_mobs', 'check-mob_drops', 'check-entity_drops',
                      'check-advance-time', 'check-advance-weather',
                      'check-spawn_wandering_traders', 'check-spawn-patrols',
                      'check-spawn-phantoms', 'check-spawn-wardens',
                      'check-show-advancement-messages', 'check-fire-spread-radius',
                      'check-difficulty', 'check-time', 'check-weather'):
            self.assertIn(label, recorded)
        for op in ops:
            if str(op.get('label', '')).startswith('check-') and op.get('label') != 'check-time':
                self.assertIn(op.get('expect_result'), (0, 2, 1), op['label'])
        self.assertEqual(next(op for op in ops if op.get('label') == 'check-difficulty')
                         ['expect_result'], 2)
        self.assertEqual(next(op for op in ops if op.get('label') == 'check-spawn_mobs')
                         ['expect_result'], 0)
        for label in ('control-floor', 'control-air', 'plot-0-floor', 'plot-0-air',
                      'plot-0-wall-s', 'plot-0-wall-n', 'plot-0-wall-w', 'plot-0-wall-e'):
            op = next(op for op in ops if op.get('label') == label)
            self.assertTrue(driver._recorded(op), label)
        for label in ('control-floor-check', 'control-air-check',
                      'plot-0-floor-check', 'plot-0-air-check',
                      'plot-0-wall-s-check', 'plot-0-wall-n-check',
                      'plot-0-wall-w-check', 'plot-0-wall-e-check'):
            op = next(op for op in ops if op.get('label') == label)
            self.assertTrue(driver._recorded(op), label)
            self.assertEqual(op['expect_result'], 1, label)
        time_probe = next(op for op in ops if op.get('label') == 'check-time')
        self.assertEqual(time_probe['cmd'], '/time query time')
        self.assertEqual(time_probe['expect_result'], 1000)
        self.assertFalse(any('daytime' in op.get('cmd', '') for op in ops))

    def test_reset_ops_cover_the_isolation_contract_fields(self):
        ops = driver.reset_ops()
        labels = [op.get('label') for op in ops]
        for label in ('reset-time', 'reset-weather', 'reset-difficulty', 'reset-entities',
                      'reset-gamemode', 'reset-owner-position', 'reset-tick-state',
                      'reset-worldborder-center', 'reset-worldborder-size',
                      'reset-scoreboard-players'):
            self.assertIn(label, labels)
        self.assertTrue(any(str(label).startswith('reset-advance_time') for label in labels))
        self.assertTrue(any(str(label).startswith('reset-random_tick_speed') for label in labels))
        self.assertFalse(any(op.get('record', True) for op in ops))
        position = next(op['cmd'] for op in ops if op.get('label') == 'reset-owner-position')
        self.assertTrue(position.startswith('/tp @s -8.5 201 8.5 '), position)

    def test_scoreboard_objectives_are_removed_before_every_cluster(self):
        clusters = [
            {'id': 'a', 'plot': 0, 'ops': [
                {'op': 'cmd', 'cmd': '/scoreboard objectives add alpha dummy', 'label': 'a'},
                {'op': 'cmd', 'cmd': '/scoreboard objectives add beta health', 'label': 'b'}]},
            {'id': 'b', 'plot': 1, 'ops': [
                {'op': 'cmd', 'cmd': '/scoreboard objectives add alpha dummy', 'label': 'a'}]},
        ]
        self.assertEqual(driver._scoreboard_objectives(clusters), ['alpha', 'beta'])
        ops = driver.reset_ops(['alpha'])
        op = next(op for op in ops if op.get('label') == 'reset-scoreboard-alpha')
        self.assertEqual(op['cmd'], '/scoreboard objectives remove alpha')
        self.assertFalse(op.get('record', True))

    def test_isolation_contract_matches_reset_ops(self):
        contract = driver.ISOLATION_CONTRACT
        self.assertIn('owner_gamemode', contract['reset_before_each_cluster'])
        self.assertIn('owner_position', contract['reset_before_each_cluster'])
        self.assertIn('scoreboard', contract['reset_before_each_cluster'])
        self.assertNotIn('owner_position', contract['per_plot'])
        labels = [op.get('label') for op in driver.reset_ops()]
        self.assertIn('reset-gamemode', labels)
        self.assertIn('reset-owner-position', labels)

    def test_random_tick_is_not_admitted_until_the_runner_executes_it(self):
        cluster = {'id': 'random_tick:wheat', 'plot': 0, 'kind': 'random_tick',
                   'ops': [{'op': 'sync_randoms', 'keys': {}},
                           {'op': 'tick', 'n': 1, 'record': True}]}
        with self.assertRaises(SystemExit):
            driver.check_isolation(cluster)
        cluster['kind'] = 'tick'
        cluster['ops'] = [{'op': 'tick'}, {'op': 'sync_randoms', 'keys': {}}]
        with self.assertRaises(SystemExit):
            driver.check_isolation(cluster)
        cluster['ops'] = [{'op': 'sync_randoms', 'keys': {}}, {'op': 'tick'}]
        driver.check_isolation(cluster)


class QuarantineTests(unittest.TestCase):
    def test_legacy_string_ids_are_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            path.write_text(json.dumps(['entity:A', 'entity:B']))
            with mock.patch.object(driver, 'QUARANTINE', path):
                self.assertEqual(driver.quarantine_ids(), ['entity:A', 'entity:B'])

    def fake_case(self, matrix, **_):
        cid = matrix['clusters'][0]['id']
        preamble = []
        if cid == 'entity:Fixed':
            row = {'cluster': cid, 'mismatches': [],
                   'noop': {'advances': True, 'changed': ['health'], 'suspect': False}}
        elif cid == 'entity:Noop':
            row = {'cluster': cid, 'mismatches': [],
                   'noop': {'advances': True, 'changed': [], 'suspect': True}}
        elif cid == 'entity:TickOnly':
            row = {'cluster': cid, 'mismatches': [],
                   'noop': {'advances': True, 'changed': [], 'suspect': False}}
        elif cid == 'entity:Preamble':
            row = {'cluster': cid, 'mismatches': [],
                   'noop': {'advances': True, 'changed': ['health'], 'suspect': False}}
            preamble = [{'label': 'preamble[0]', 'kind': 'messages'}]
        else:
            row = {'cluster': cid, 'mismatches': [{'label': 'after'}],
                   'noop': {'advances': True, 'changed': ['health'], 'suspect': False}}
        failed = [cid] if row['mismatches'] else []
        return {'failed_clusters': failed, 'results': [row], 'preamble': {'mismatches': preamble},
                'unattributed': [], 'repro_unverified': [], 'work_dir': ''}

    def test_recheck_promotes_only_verified_cases_and_keeps_metadata(self):
        entries = [
            {'id': 'entity:Fixed', 'reason': 'r1', 'issue': 7115},
            {'id': 'entity:Noop', 'reason': 'r2', 'issue': 6984},
            {'id': 'entity:Broken', 'reason': 'r3', 'issue': 5456},
        ]
        matrix_data = {'domain': 'test', 'clusters': [
            {'id': e['id'], 'plot': i, 'ops': []} for i, e in enumerate(entries)]}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            report_path = Path(tmp) / 'quarantine-recheck.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', report_path), \
                    mock.patch.object(driver, 'run_matrix', side_effect=self.fake_case):
                report = driver.recheck_quarantine(matrix_data, auto_unquarantine=True,
                                                   work_dir=Path(tmp) / 'work', quiet=True)
                self.assertEqual(report['fixed'], ['entity:Fixed'])
                self.assertEqual(report['still_failing'], ['entity:Broken'])
                self.assertEqual(report['noop_suspects'], ['entity:Noop'])
                self.assertFalse(report['ok'])
                remaining = json.loads(path.read_text())
                self.assertEqual([e['id'] for e in remaining], ['entity:Noop', 'entity:Broken'])
                self.assertEqual([e['issue'] for e in remaining], [6984, 5456])
                self.assertEqual(remaining[1]['reason'], 'r3')
                self.assertEqual(json.loads(report_path.read_text())['still_failing'],
                                 ['entity:Broken'])
                self.assertFalse((ROOT / 'tools' / 'quarantine-recheck.json').exists())

    def test_tick_only_case_is_a_noop_suspect(self):
        cluster = {'id': 'tick', 'kind': 'tick', 'ops': [{'op': 'tick', 'record': True}]}
        observation = driver.verify_non_noop(cluster, ['#tick'], [record('1')])
        self.assertTrue(observation['suspect'])
        self.assertTrue(observation['advances'])
        self.assertEqual(observation['changed'], [])

    def test_a_typed_change_counts_as_state_movement(self):
        cluster = {'id': 'tick', 'kind': 'tick', 'ops': [{'op': 'tick', 'record': True}]}
        before = record('1')
        after = record('1')
        before['results'] = [[True, 1]]
        after['results'] = [[True, 1.0]]
        observation = driver.verify_non_noop(
            cluster, ['before-health', 'after-health'], [before, after])
        self.assertFalse(observation['suspect'])
        self.assertEqual(observation['changed'], ['health'])

    def test_signed_zero_counts_as_state_movement(self):
        cluster = {'id': 'tick', 'kind': 'tick', 'ops': [{'op': 'tick', 'record': True}]}
        before = record('1')
        after = record('1')
        before['state'] = {'value': -0.0}
        after['state'] = {'value': 0.0}
        observation = driver.verify_non_noop(
            cluster, ['before-value', 'after-value'], [before, after])
        self.assertFalse(observation['suspect'])
        self.assertEqual(observation['changed'], ['value'])

    def test_a_tick_only_case_is_not_promoted(self):
        entries = [{'id': 'entity:TickOnly', 'reason': 'r'}]
        matrix_data = {'domain': 'test', 'clusters': [
            {'id': 'entity:TickOnly', 'plot': 0, 'ops': []}]}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', Path(tmp) / 'r.json'), \
                    mock.patch.object(driver, 'run_matrix', side_effect=self.fake_case):
                report = driver.recheck_quarantine(matrix_data, work_dir=Path(tmp) / 'work',
                                                   quiet=True)
                self.assertEqual(report['fixed'], [])
                self.assertEqual(report['noop_suspects'], ['entity:TickOnly'])
                self.assertFalse(report['ok'])

    def test_a_failed_whole_case_run_is_not_promoted(self):
        entries = [{'id': 'entity:Preamble', 'reason': 'r', 'issue': 1}]
        matrix_data = {'domain': 'test', 'clusters': [
            {'id': 'entity:Preamble', 'plot': 0, 'ops': []}]}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', Path(tmp) / 'r.json'), \
                    mock.patch.object(driver, 'run_matrix', side_effect=self.fake_case):
                report = driver.recheck_quarantine(matrix_data, auto_unquarantine=True,
                                                   work_dir=Path(tmp) / 'work', quiet=True)
                self.assertEqual(report['fixed'], [])
                self.assertEqual(report['still_failing'], ['entity:Preamble'])
                self.assertFalse(report['ok'])
                self.assertEqual([e['id'] for e in json.loads(path.read_text())],
                                 ['entity:Preamble'])

    def test_malformed_quarantine_json_is_an_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            path.write_text('{not json')
            with mock.patch.object(driver, 'QUARANTINE', path):
                with self.assertRaises(SystemExit) as raised:
                    driver.quarantine_entries()
            self.assertIn('malformed quarantine', str(raised.exception))
            path.write_text('{"id": "x"}')
            with mock.patch.object(driver, 'QUARANTINE', path):
                with self.assertRaises(SystemExit) as raised:
                    driver.quarantine_entries()
            self.assertIn('expected a list', str(raised.exception))

    def test_recheck_cli_exits_non_zero_when_checks_are_incomplete(self):
        with mock.patch.object(driver, 'recheck_quarantine', return_value={'ok': False}):
            with self.assertRaises(SystemExit) as raised:
                driver.main(['--recheck-quarantine', '--inline', '{"clusters": []}'])
        self.assertEqual(raised.exception.code, 1)

    def test_missing_entries_make_the_recheck_fail(self):
        entries = [{'id': 'entity:Missing'}]
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', Path(tmp) / 'r.json'), \
                    mock.patch.object(driver, 'run_matrix', side_effect=self.fake_case):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   work_dir=Path(tmp) / 'work', quiet=True)
                self.assertEqual(report['missing_from_matrices'], ['entity:Missing'])
                self.assertFalse(report['ok'])


class ReproRecheckTests(unittest.TestCase):
    def write_repro(self, path, code, signature, failed_clusters=()):
        path.write_text(
            'import json, sys\n'
            'from pathlib import Path\n'
            'work = Path(sys.argv[sys.argv.index("--work-dir") + 1])\n'
            'work.mkdir(parents=True, exist_ok=True)\n'
            '(work / "turbo-report.json").write_text(json.dumps('
            '{"results": [{"signatures": ' + repr(signature) + '}], '
            '"failed_clusters": ' + repr(list(failed_clusters)) + '}))\n'
            f'raise SystemExit({code})\n')
        path.chmod(0o755)

    def binary(self, tmp):
        binary = Path(tmp) / 'sunrise-client'
        binary.write_text('stand-in')
        return binary

    def test_named_repro_is_preferred_and_its_typed_witness_used(self):
        signature = [['messages', '/x', '[[["1b"]]]', '[[["1"]]]', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            repro = tmp / 'repro.py'
            self.write_repro(repro, 1, signature)
            entries = [{'id': 'entity:Named', 'reason': 'r', 'issue': 7,
                        'repro': str(repro), 'signature': signature}]
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'), \
                    mock.patch.object(driver, 'run_matrix',
                                      side_effect=AssertionError('matrix path used')):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   binary=self.binary(tmp),
                                                   work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['checked'], 1)
            self.assertEqual(report['still_failing'], ['entity:Named'])
            self.assertEqual(report['missing_from_matrices'], [])
            self.assertTrue(report['results'][0]['witness_matched'])
            self.assertFalse(report['ok'])

    def test_a_still_failing_repro_lands_in_still_failing(self):
        signature = [['messages', '/x', '[[["1b"]]]', '[[["1"]]]', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            repro = tmp / 'repro.py'
            self.write_repro(repro, 1, signature, ['entity:Still'])
            entries = [{'id': 'entity:Still', 'repro': str(repro), 'signature': signature}]
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   binary=self.binary(tmp),
                                                   work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['still_failing'], ['entity:Still'])
            self.assertEqual(report['incomplete_reports'], [])
            self.assertEqual(report['fixed'], [])
            self.assertTrue(report['results'][0]['report_valid'])
            self.assertTrue(report['results'][0]['failed'])
            self.assertFalse(report['ok'])

    def test_a_clean_exit_with_failed_clusters_is_not_promoted(self):
        signature = [['messages', '/x', '[[["1b"]]]', '[[["1"]]]', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            repro = tmp / 'repro.py'
            self.write_repro(repro, 0, [], ['entity:Still'])
            entries = [{'id': 'entity:Still', 'repro': str(repro), 'signature': signature}]
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   binary=self.binary(tmp),
                                                   auto_unquarantine=True,
                                                   work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['fixed'], [])
            self.assertEqual(report['still_failing'], ['entity:Still'])
            self.assertEqual(report['incomplete_reports'], [])
            self.assertFalse(report['ok'])
            self.assertEqual(len(json.loads(path.read_text())), 1)

    def test_named_repro_that_now_passes_is_promoted(self):
        signature = [['messages', '/x', '[[["1b"]]]', '[[["1"]]]', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            repro = tmp / 'repro.py'
            self.write_repro(repro, 0, [])
            entries = [{'id': 'entity:Named', 'repro': str(repro), 'signature': signature}]
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'), \
                    mock.patch.object(driver, 'run_matrix',
                                      side_effect=AssertionError('matrix path used')):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   binary=self.binary(tmp),
                                                   auto_unquarantine=True,
                                                   work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['fixed'], ['entity:Named'])
            self.assertTrue(report['ok'])
            self.assertEqual(json.loads(path.read_text()), [])

    def test_exit_zero_without_a_witness_is_not_promoted(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            repro = tmp / 'repro.py'
            self.write_repro(repro, 0, [])
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps([{'id': 'entity:NoWitness', 'repro': str(repro)}]))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   binary=self.binary(tmp),
                                                   auto_unquarantine=True,
                                                   work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['fixed'], [])
            self.assertEqual(report['missing_witness'], ['entity:NoWitness'])
            self.assertFalse(report['ok'])
            self.assertEqual(len(json.loads(path.read_text())), 1)

    def test_exit_zero_without_a_report_is_not_promoted(self):
        signature = [['messages', '/x', '[[["1b"]]]', '[[["1"]]]', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            repro = tmp / 'repro.py'
            repro.write_text('raise SystemExit(0)\n')
            entries = [{'id': 'entity:NoReport', 'repro': str(repro), 'signature': signature}]
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   binary=self.binary(tmp),
                                                   auto_unquarantine=True,
                                                   work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['fixed'], [])
            self.assertEqual(report['incomplete_reports'], ['entity:NoReport'])
            self.assertFalse(report['ok'])
            self.assertEqual(len(json.loads(path.read_text())), 1)

    def test_a_witness_that_still_reproduces_is_not_promoted_even_on_exit_zero(self):
        signature = [['messages', '/x', '[[["1b"]]]', '[[["1"]]]', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            repro = tmp / 'repro.py'
            self.write_repro(repro, 0, signature)
            entries = [{'id': 'entity:Still', 'repro': str(repro), 'signature': signature}]
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   binary=self.binary(tmp),
                                                   auto_unquarantine=True,
                                                   work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['fixed'], [])
            self.assertEqual(report['still_failing'], ['entity:Still'])
            self.assertFalse(report['ok'])
            self.assertEqual(len(json.loads(path.read_text())), 1)

    def test_recheck_resolves_the_binary_without_the_flag(self):
        signature = [['messages', '/x', '[[["1b"]]]', '[[["1"]]]', '[]', '[]']]
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            binary = self.binary(tmp)
            repro = tmp / 'argv.py'
            repro.write_text(
                'import json, sys\n'
                'from pathlib import Path\n'
                'work = Path(sys.argv[sys.argv.index("--work-dir") + 1])\n'
                'work.mkdir(parents=True, exist_ok=True)\n'
                '(work / "argv.json").write_text(json.dumps(sys.argv))\n'
                '(work / "turbo-report.json").write_text(json.dumps({"results": [{"signatures": []}]}))\n')
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps([{'id': 'entity:Named', 'repro': str(repro),
                                         'signature': signature}]))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'), \
                    mock.patch.dict(os.environ, {'TURBO_BINARY': str(binary)}):
                report = driver.recheck_quarantine(
                    {'domain': 'test', 'clusters': []}, binary=None,
                    work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['fixed'], ['entity:Named'])
            argv = json.loads(next((tmp / 'work').rglob('argv.json')).read_text())
            self.assertNotIn('None', argv)
            self.assertEqual(argv[argv.index('--binary') + 1], str(binary.resolve()))

    def test_a_missing_named_repro_is_incomplete(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            entries = [{'id': 'entity:Lost', 'repro': str(tmp / 'gone.py')}]
            path = tmp / 'quarantine.json'
            path.write_text(json.dumps(entries))
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', tmp / 'r.json'):
                report = driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                                   work_dir=tmp / 'work', quiet=True)
            self.assertEqual(report['missing_repros'], ['entity:Lost'])
            self.assertFalse(report['ok'])


class ValidateMatrixTests(unittest.TestCase):
    def cluster(self, cid='a', plot=0, ops=None):
        return {'id': cid, 'plot': plot,
                'ops': ops if ops is not None else [{'op': 'cmd', 'cmd': '/x', 'label': 'x'}]}

    def test_a_case_without_a_recorded_witness_is_refused(self):
        with self.assertRaises(SystemExit) as raised:
            driver.validate_matrix([self.cluster(ops=[{'op': 'cmd', 'cmd': '/x', 'record': False}])])
        self.assertIn('no recorded op', str(raised.exception))

    def test_duplicate_and_reserved_group_ids_are_refused(self):
        with self.assertRaises(SystemExit) as raised:
            driver.validate_matrix([self.cluster('a', 0), self.cluster('a', 1)])
        self.assertIn('duplicate group id', str(raised.exception))
        with self.assertRaises(SystemExit) as raised:
            driver.validate_matrix([self.cluster(driver.PREAMBLE_GROUP, 0)])
        self.assertIn('reserved', str(raised.exception))

    def test_unknown_only_ids_are_refused(self):
        matrix = {'domain': 'test', 'clusters': [self.cluster()]}
        with self.assertRaises(SystemExit) as raised:
            driver.run_matrix(matrix, only=['missing'], root=Path(driver.ROOT))
        self.assertIn('unknown case', str(raised.exception))


class OrderIndependenceTests(unittest.TestCase):
    def result(self, ids, failed=(), preamble=(), records=True):
        return {'results': [{'cluster': cid, 'raw': {'labels': ['#tick'] if records else []}}
                            for cid in ids],
                'failed_clusters': list(failed),
                'preamble': {'mismatches': list(preamble)},
                'unattributed': [], 'repro_unverified': [], 'records': len(ids)}

    def check(self, forwards, backwards):
        matrix = {'domain': 'test', 'clusters': [
            {'id': 'a', 'plot': 0, 'ops': []}, {'id': 'b', 'plot': 1, 'ops': []}]}
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.object(driver, 'run_matrix', side_effect=[forwards, backwards]), \
                    mock.patch.object(driver, 'order_differences', return_value=[]):
                return driver.check_order_independence(matrix, work_dir=Path(tmp) / 'order',
                                                       quiet=True)

    def test_both_runs_must_pass_and_the_permutation_must_change(self):
        report = self.check(self.result(['a', 'b']), self.result(['b', 'a']))
        self.assertTrue(report['ok'])
        self.assertTrue(report['forward_ok'] and report['reverse_ok'])
        self.assertTrue(report['permutation_changed'])

    def test_a_failing_forward_run_is_not_order_independent(self):
        report = self.check(self.result(['a', 'b'], failed=['a']), self.result(['b', 'a']))
        self.assertFalse(report['ok'])
        self.assertFalse(report['forward_ok'])

    def test_a_failing_reverse_run_is_not_order_independent(self):
        report = self.check(self.result(['a', 'b']), self.result(['b', 'a'], preamble=[{'label': 'x'}]))
        self.assertFalse(report['ok'])
        self.assertFalse(report['reverse_ok'])

    def test_a_case_without_records_is_not_order_independent(self):
        report = self.check(self.result(['a', 'b']), self.result(['b', 'a'], records=False))
        self.assertIn('b', report['missing_records'])
        self.assertFalse(report['ok'])


class AtomicWriteTests(unittest.TestCase):
    def test_a_failed_replace_keeps_the_old_file_and_leaves_no_temp(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'quarantine.json'
            path.write_text('old')
            with mock.patch.object(driver.os, 'replace', side_effect=OSError('busy')):
                with self.assertRaises(OSError):
                    driver._atomic_write(path, 'new')
            self.assertEqual(path.read_text(), 'old')
            self.assertEqual([entry.name for entry in Path(tmp).iterdir()], ['quarantine.json'])
            driver._atomic_write(path, 'new')
            self.assertEqual(path.read_text(), 'new')


class PathProvenanceTests(unittest.TestCase):
    def test_binary_comes_from_the_requested_checkout_not_a_sibling(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp) / 'checkout'
            sibling = Path(tmp) / 'target' / 'fast' / 'sunrise-client'
            sibling.parent.mkdir(parents=True)
            sibling.write_text('sibling')
            own = base / 'target' / 'fast' / 'sunrise-client'
            own.parent.mkdir(parents=True)
            own.write_text('own')
            env = {k: v for k, v in os.environ.items()
                   if k not in ('TURBO_BINARY', 'CARGO_TARGET_DIR', 'SUNRISE_ROOT')}
            with mock.patch.dict(os.environ, env, clear=True):
                self.assertEqual(parity_paths.binary(base), own.resolve())

    def test_cargo_target_dir_binds_the_binary(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp) / 'shared-target'
            binary = target / 'fast' / 'sunrise-client'
            binary.parent.mkdir(parents=True)
            binary.write_text('x')
            env = {k: v for k, v in os.environ.items() if k not in ('TURBO_BINARY', 'SUNRISE_ROOT')}
            env['CARGO_TARGET_DIR'] = str(target)
            with mock.patch.dict(os.environ, env, clear=True):
                self.assertEqual(parity_paths.cargo_target(Path(tmp) / 'checkout'), target.resolve())
                self.assertEqual(parity_paths.binary(Path(tmp) / 'checkout'), binary.resolve())

    def test_provenance_records_root_head_binary_and_override(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / 'target' / 'fast' / 'sunrise-client'
            binary.parent.mkdir(parents=True)
            binary.write_text('binary')
            env = {k: v for k, v in os.environ.items()
                   if k not in ('TURBO_BINARY', 'CARGO_TARGET_DIR', 'SUNRISE_ROOT')}
            with mock.patch.dict(os.environ, env, clear=True):
                info = parity_paths.provenance(root)
            self.assertEqual(Path(info['root']), root.resolve())
            self.assertEqual(Path(info['binary']), binary.resolve())
            self.assertEqual(Path(info['cargo_target']), (root / 'target').resolve())
            self.assertFalse(info['binary_override'])
            self.assertTrue(info['binary_present'])

    def test_unique_work_directories_are_absolute_and_distinct(self):
        with tempfile.TemporaryDirectory() as tmp:
            first = driver._unique_dir(Path(tmp), 'run-')
            second = driver._unique_dir(Path(tmp), 'run-')
            self.assertNotEqual(first, second)
            self.assertTrue(first.is_absolute() and second.is_absolute())
            self.assertTrue(first.is_dir() and second.is_dir())

    def test_child_exit_1_without_a_report_surfaces_its_own_failure(self):
        proc = mock.Mock(returncode=1, stdout='child out', stderr='child failed: java missing',
                         timed_out=False)
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            (base / 'tools').mkdir()
            (base / 'tools' / 'test_command_exec_parity.py').write_text('')
            with mock.patch.object(driver, '_run_process', return_value=proc):
                with self.assertRaises(SystemExit) as raised:
                    driver._run_runner(base, base / 'groups.json', base / 'binary',
                                       base / 'run', timeout=5)
            message = str(raised.exception)
            self.assertIn('java missing', message)
            self.assertIn('exited 1', message)

    def test_a_runner_timeout_is_reported_distinctly_and_keeps_its_log(self):
        proc = mock.Mock(returncode=None, stdout='partial', stderr='', timed_out=True)
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            run_dir = base / 'run'
            with mock.patch.object(driver, '_run_process', return_value=proc):
                with self.assertRaises(SystemExit) as raised:
                    driver._run_runner(base, base / 'groups.json', base / 'binary',
                                       run_dir, timeout=5)
            self.assertIn('timed out after 5s', str(raised.exception))
            self.assertIn('partial', (run_dir / 'driver.log').read_text())

    def test_supervision_kills_the_whole_child_group_on_timeout(self):
        process = mock.Mock(returncode=None)
        process.wait.side_effect = lambda: setattr(process, 'returncode', -9)
        with mock.patch.object(driver.process_tree, 'popen', return_value=process), \
                mock.patch.object(driver.process_tree, 'ended', return_value=False), \
                mock.patch.object(driver.process_tree, 'kill') as kill, \
                mock.patch.object(driver.time, 'monotonic', side_effect=[0.0, 0.0, 10.0]), \
                mock.patch.object(driver.time, 'sleep'):
            result = driver._run_process(['child'], '.', {}, 5)
        self.assertTrue(result.timed_out)
        kill.assert_called_once_with(process)

    def test_root_binds_the_invoked_oracle_script(self):
        proc = mock.Mock(returncode=0, stdout='', stderr='', timed_out=False)
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            (base / 'tools').mkdir()
            (base / 'tools' / 'test_command_exec_parity.py').write_text('')
            run_dir = base / 'run'
            run_dir.mkdir()
            (run_dir / 'report.json').write_text('{}')
            with mock.patch.object(driver, '_run_process', return_value=proc) as run:
                driver._run_runner(base, base / 'groups.json', base / 'binary', run_dir, timeout=5)
            command, cwd = run.call_args.args[:2]
            self.assertEqual(command[1], str(base / 'tools' / 'test_command_exec_parity.py'))
            self.assertEqual(cwd, str(base))

    def test_comparator_is_loaded_from_the_requested_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'tools').mkdir()
            (root / 'tools' / 'test_command_exec_parity.py').write_text(
                'def masked(value):\n    return repr(value)\n\n'
                'def compare(v, r, comparison=None):\n    return "from-root"\n')
            module = driver.runner_module(root)
            self.assertEqual(module.compare({}, {}), 'from-root')
            self.assertEqual(driver.runner_module(), driver.runner_module(driver.ROOT))
            self.assertIsNot(module, driver.runner_module())

    def test_no_absolute_build_paths_in_committed_files(self):
        for name in ('mega_harness_driver.py', 'parity_paths.py'):
            text = (ROOT / 'tools' / name).read_text(encoding='utf-8')
            self.assertNotIn('/srv/build/', text, name)

    def test_cli_documents_the_new_flags(self):
        import contextlib
        import io
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            driver.main(['--help'])
        for flag in ('--recheck-quarantine', '--auto-unquarantine', '--verify-non-noop',
                     '--no-ddmin', '--root', '--check-order-independence'):
            self.assertIn(flag, out.getvalue())


if __name__ == '__main__':
    unittest.main()
