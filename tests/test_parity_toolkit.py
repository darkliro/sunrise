"""Unit tests for the parity-turbo toolkit: typed results, one executor, isolation and quarantine."""
import ast
import json
import os
import re
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

from tools import gen_parity_matrix as matrix  # noqa: E402
from tools import mega_harness_driver as driver  # noqa: E402
from tools import parity_case_executor  # noqa: E402
from tools import parity_paths  # noqa: E402


def record(text, result=True, style=None):
    return {'cmd': '/data get entity @e[...] Foo',
            'messages': [[[text, [style, False, False, False, False, False]]]],
            'results': [[result, 1 if result else 0]]}


def base_record(op, text=None, results=None):
    return {'cmd': op.get('cmd') or f'#{op["op"]}',
            'messages': [[[text if text is not None else str(op.get('label') or 'ok'),
                           [None, False, False, False, False, False]]]],
            'results': results if results is not None else [[True, 1]]}


def fake_process(render=None, exit_code=None):
    """Stand in for the executor: project the data document into a report and two transcripts."""
    def run(command, cwd, env, timeout):
        data_path = Path(command[2])
        run_dir = Path(command[command.index('--work-dir') + 1])
        run_dir.mkdir(parents=True, exist_ok=True)
        data = json.loads(data_path.read_text(encoding='utf-8'))
        groups = data['groups']
        spans = [{'group': 'setup', 'commands': 0}]
        vanilla, rust = [], []
        for name, ops in groups:
            count = 0
            for op in ops:
                if not driver._recorded(op):
                    continue
                if render is None:
                    left = right = base_record(op)
                else:
                    left, right = render(op, name)
                vanilla.append(left)
                rust.append(right)
                count += 1
            spans.append({'group': name, 'commands': count})
        report = {'schema': 1, 'commands': len(vanilla), 'mismatches': 0, 'groups': spans}
        (run_dir / 'report.json').write_text(json.dumps(report))
        (run_dir / 'vanilla.jsonl').write_text(''.join(json.dumps(row) + '\n' for row in vanilla))
        (run_dir / 'rust.jsonl').write_text(''.join(json.dumps(row) + '\n' for row in rust))
        differing = any(left != right for left, right in zip(vanilla, rust))
        code = (1 if differing else 0) if exit_code is None else exit_code
        return SimpleNamespace(returncode=code, stdout='', stderr='', timed_out=False)
    return run


def make_result(case, mismatch_ids=(), changed=(), setup=(), setup_clean=True, error=None):
    rows, observations = [], []
    for op in driver._recorded_ops(case):
        left, right = base_record(op), base_record(op)
        if op['__id'] in mismatch_ids:
            left, right = base_record(op, '1b'), base_record(op, '1L')
            rows.append({'op_id': op['__id'], 'kind': 'messages',
                         'signature': driver.failure_signature('messages', left, right,
                                                               op_id=op['__id']),
                         'vanilla': left, 'rust': right})
        observations.append(driver.Observation(op['__id'], left, right,
                                               'messages' if op['__id'] in mismatch_ids else None))
    return driver.CaseResult(
        case=case['id'], isolation=case['isolation'], op_ids=tuple(case['op_ids']),
        observations=tuple(observations), mismatches=tuple(rows),
        setup_mismatches=tuple(setup), setup_clean=setup_clean,
        witness={'suspect': False, 'changed': list(changed), 'advances': bool(changed)},
        exit_code=1 if rows else 0, error=error)


class StableIdTests(unittest.TestCase):
    def case(self):
        return {'id': 'entity:Test', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/summon test', 'label': 'summon', 'record': False},
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'},
            {'op': 'cmd', 'cmd': '/data get B', 'label': 'b'},
            {'op': 'cmd', 'cmd': '/data get C', 'label': 'a'},
            {'op': 'cmd', 'cmd': '/data get D', 'label': 'd'},
        ]}

    def test_ids_are_case_scoped_and_unique_for_repeated_labels(self):
        case = driver.prepare_case(self.case())
        self.assertEqual(case['op_ids'], ['entity:Test/a', 'entity:Test/b',
                                          'entity:Test/a#2', 'entity:Test/d'])
        self.assertEqual([op['__id'] for op in driver._recorded_ops(case)], case['op_ids'])

    def test_ids_survive_serialization_and_reduction(self):
        case = driver.prepare_case(self.case())
        self.assertEqual(driver.prepare_case(driver.public_case(case))['op_ids'],
                         case['op_ids'])
        reduced = driver.subgroup(case, [case['ops'][1], case['ops'][4]])
        self.assertEqual(reduced['op_ids'], ['entity:Test/a', 'entity:Test/d'])
        self.assertEqual(driver.prepare_case(driver.public_case(reduced))['op_ids'],
                         reduced['op_ids'])

    def test_minimized_case_keeps_the_original_op_ids(self):
        case = driver.prepare_case(self.case())
        target = make_result(case, {'entity:Test/a'}).signatures

        def run_subset(probe):
            ids = {op['__id'] for op in driver._recorded_ops(probe)}
            return make_result(probe, {'entity:Test/a'} if {'entity:Test/a',
                                                            'entity:Test/d'} <= ids else ())
        reduced, stats = driver.minimize_case(case, run_subset, target, max_runs=24)
        self.assertEqual([op['__id'] for op in driver._recorded_ops(reduced)],
                         ['entity:Test/a', 'entity:Test/d'])
        self.assertTrue(stats['verified'])
        self.assertNotIn('entity:Test/b', reduced['op_ids'])


class ComparatorTests(unittest.TestCase):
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
        vanilla = record('/x', result=True)
        vanilla['results'] = [[True, 1]]
        rust = record('/x', result=True)
        rust['results'] = [[True, 7]]
        self.assertEqual(driver.strict_mismatches([vanilla], [rust], op), [])
        absent = dict(vanilla)
        absent['results'] = [[False, 0]]
        rows = driver.strict_mismatches([vanilla], [absent], op)
        self.assertEqual([row['kind'] for row in rows], ['positive_result'])

    def test_debug_stop_exempts_only_result_counts(self):
        vanilla = {'cmd': '/debug stop', 'messages': [], 'results': [[True, 123]]}
        rust = {'cmd': '/debug stop', 'messages': [], 'results': [[True, 456]]}
        self.assertEqual(driver.strict_mismatches([vanilla], [rust], [{}]), [])
        styled = record('done', style=16755200)
        plain = record('done')
        rows = driver.strict_mismatches([plain], [styled], [{}])
        self.assertEqual([row['kind'] for row in rows], ['messages'])
        vanilla_state = dict(vanilla)
        vanilla_state['state'] = {'x': -0.0}
        other_state = dict(vanilla)
        other_state['state'] = {'x': 0.0}
        rows = driver.strict_mismatches([vanilla_state], [other_state], [{}])
        self.assertEqual([row['kind'] for row in rows], ['state'])

    def test_one_projection_decides_strict_matches_and_the_failure_predicate(self):
        case = driver.prepare_case({'id': 'c', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/x', 'label': 'a'}]})
        left, right = base_record(case['ops'][0], '1b'), base_record(case['ops'][0], '1L')
        rows = driver.strict_mismatches([left], [right], driver._recorded_ops(case))
        result = driver.build_case_result(
            case, (driver.Observation(case['op_ids'][0], left, right, 'messages'),),
            rows, (), True, 1)
        self.assertTrue(driver.case_failed(result))
        self.assertEqual(result.signatures,
                         {tuple(driver.failure_signature('messages', left, right,
                                                         op_id=case['op_ids'][0]))})
        clean = driver.build_case_result(
            case, (driver.Observation(case['op_ids'][0], left, left),), (), (), True, 0)
        self.assertFalse(driver.case_failed(clean))

    def test_recorded_kinds_mirror_the_command_runner(self):
        runner = driver.runner_module()
        if hasattr(runner, 'writes_record'):
            # #7963 replaced the inline list with one predicate; compare the predicate itself.
            self.assertEqual(matrix.ALWAYS_RECORDED, runner.ALWAYS_RECORDED_OPS)
            for op in ({'op': 'cmd'}, {'op': 'cmd', 'record': False},
                       {'op': 'tick', 'record': True}, {'op': 'tick'},
                       {'op': 'random_tick', 'record': True}, {'op': 'random_tick'},
                       {'op': 'random_tick', 'record': False}, {'op': 'light'}):
                self.assertEqual(matrix.writes_record(op), runner.writes_record(op), op)
            return
        source = Path(runner.__file__).read_text(encoding='utf-8')
        match = re.search(r"recorded_ops = \[op for op in script if op\['op'\] in \((.*?)\)",
                          source, re.S)
        self.assertIsNotNone(match, 'the command runner recorded-op set moved')
        kinds = frozenset(re.findall(r"'([a-z_]+)'", match.group(1)))
        self.assertEqual(driver.RECORDED_KINDS, kinds)
        self.assertEqual(matrix.ALWAYS_RECORDED, kinds)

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

    def test_diff_is_one_line_per_field(self):
        vanilla = {'results': [[True, 1]], 'messages': []}
        rust = {'results': [[False, 0]], 'messages': []}
        lines = driver.diff_fields(vanilla, rust)
        self.assertEqual(len(lines), 2)
        self.assertTrue(all(': vanilla=' in line and ' rust=' in line for line in lines))


class ExecutorTests(unittest.TestCase):
    def session(self, tmp):
        binary = Path(tmp) / 'sunrise-client'
        binary.write_text('stand-in')
        return driver.Session(Path(driver.ROOT), binary, timeout=5)

    def test_every_run_is_one_data_document_through_the_checked_in_executor(self):
        case = driver.prepare_case({'id': 'c', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]})
        with tempfile.TemporaryDirectory() as tmp:
            with self.session(tmp) as session, \
                    mock.patch.object(driver, '_run_process', side_effect=fake_process()) as run:
                result = driver.execute_case(session, case)
                command = run.call_args.args[0]
                data_path = Path(command[2])
                payload = json.loads(data_path.read_text(encoding='utf-8'))
                scratch = session.scratch
            self.assertFalse(driver.case_failed(result))
            self.assertEqual(data_path.suffix, '.json')
            self.assertEqual(data_path.name, 'case-0001.json')
            self.assertIn('parity_case_executor.py', command[1])
            self.assertNotIn('.py', data_path.name)
            self.assertTrue(scratch.name.startswith('parity-'))
            self.assertEqual(payload['case']['op_ids'], ['c/a'])

    def test_one_scratch_directory_serves_every_run(self):
        case = driver.prepare_case({'id': 'c', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]})
        with tempfile.TemporaryDirectory() as tmp:
            with self.session(tmp) as session, \
                    mock.patch.object(driver, '_run_process', side_effect=fake_process()):
                scratch = session.scratch
                driver.execute_case(session, case)
                driver.execute_case(session, case)
                self.assertEqual({path.name for path in scratch.iterdir()},
                                 {'case-0001.json', 'run-0002', 'case-0003.json', 'run-0004'})

    def test_repro_is_json_data_and_never_a_python_wrapper(self):
        case = driver.prepare_case({'id': 'entity:Test', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]})
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'repro' / 'case.json'
            driver.write_repro(case, path)
            payload = json.loads(path.read_text(encoding='utf-8'))
            self.assertEqual(payload['schema'], parity_case_executor.SCHEMA)
            self.assertEqual(payload['case']['id'], 'entity:Test')
            self.assertIn('groups', payload)
            self.assertEqual(list(Path(tmp).rglob('*.py')), [])
            with self.assertRaises(ValueError):
                driver.write_repro(case, Path(tmp) / 'repro.py')

    def test_repro_paths_are_collision_free_and_stable(self):
        first = driver.prepare_case({'id': 'a', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]})
        second = driver.prepare_case({'id': 'b', 'plot': 1, 'ops': [
            {'op': 'cmd', 'cmd': '/data get B', 'label': 'b'}]})
        with tempfile.TemporaryDirectory() as tmp:
            one, _ = driver._unique_path(tmp, 'repro', driver.repro_payload(first))
            again, _ = driver._unique_path(tmp, 'repro', driver.repro_payload(first))
            other, _ = driver._unique_path(tmp, 'repro', driver.repro_payload(second))
            self.assertEqual(one, again)
            self.assertNotEqual(one, other)

    def test_a_stored_repro_runs_through_the_executor_and_returns_a_typed_result(self):
        case = driver.prepare_case({'id': 'entity:Test', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]})
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'case.json'
            payload = driver.repro_payload(case)
            path.write_text(json.dumps(payload))
            with self.session(tmp) as session, \
                    mock.patch.object(driver, '_run_process', side_effect=fake_process()) as run:
                result = driver.execute_case_data(session, path)
            self.assertEqual(result.case, 'entity:Test')
            self.assertEqual(result.op_ids, ('entity:Test/a',))
            self.assertEqual(Path(run.call_args.args[0][2]), path.resolve())

    def test_a_reduced_repro_that_does_not_verify_falls_back_to_the_full_case(self):
        case = driver.prepare_case({'id': 'c', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'},
            {'op': 'cmd', 'cmd': '/data get B', 'label': 'b'}]})
        reduced = driver.subgroup(case, [case['ops'][0]])
        full = make_result(case, {'c/a'})
        target = full.signatures
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            full_path = tmp / 'full.json'
            with mock.patch.object(driver, 'execute_case', return_value=full), \
                    mock.patch.object(driver, 'minimize_case',
                                      return_value=(reduced, {'runs': 2, 'minimal': True,
                                                              'verified': True})), \
                    mock.patch.object(driver, '_materialise_repro',
                                      side_effect=[(None, None), (full_path, full)]) as materialise:
                outcome = driver.choose_repro(object(), case, target, tmp, {})
            self.assertTrue(outcome['verified'])
            self.assertFalse(outcome['reduced'])
            self.assertEqual(outcome['repro'], str(full_path))
            self.assertIs(materialise.call_args_list[1].args[1], case)


class IsolationTests(unittest.TestCase):
    def cluster(self, cid='a', plot=0, ops=None, **extra):
        return {'id': cid, 'plot': plot,
                'ops': ops if ops is not None else [{'op': 'cmd', 'cmd': '/data get A',
                                                     'label': 'a'}], **extra}

    def test_plot_relative_bounded_fixture_is_batchable(self):
        case = self.cluster(ops=[
            {'op': 'cmd', 'cmd': '/fill 0 199 0 3 199 3 stone', 'label': 'floor'},
            {'op': 'cmd', 'cmd': '/execute if block 1 200 1 air', 'label': 'check',
             'expect_result': 1}])
        self.assertEqual(driver.classify_case(case), driver.BATCHABLE)

    def test_absolute_write_outside_the_plot_is_refused_when_claimed(self):
        case = self.cluster(isolation=driver.BATCHABLE, ops=[
            {'op': 'cmd', 'cmd': '/fill 500 200 0 502 200 2 stone', 'label': 'far'}])
        with self.assertRaises(SystemExit) as raised:
            driver.classify_case(case)
        self.assertIn('leaves the plot', str(raised.exception))

    def test_global_writes_make_a_fixture_unrestricted(self):
        case = self.cluster(ops=[{'op': 'cmd', 'cmd': '/gamerule keep_inventory true',
                                  'label': 'rule'}])
        self.assertEqual(driver.classify_case(case), driver.UNRESTRICTED)

    def test_a_draw_before_its_own_random_seed_is_unrestricted_or_refused(self):
        case = self.cluster(ops=[{'op': 'tick', 'n': 1, 'record': True}])
        self.assertEqual(driver.classify_case(case), driver.UNRESTRICTED)
        claimed = dict(case, isolation=driver.BATCHABLE)
        with self.assertRaises(SystemExit) as raised:
            driver.classify_case(claimed)
        self.assertIn('sync_randoms', str(raised.exception))
        seeded = self.cluster(ops=[{'op': 'sync_randoms', 'keys': {}},
                                   {'op': 'tick', 'n': 1, 'record': True}])
        self.assertEqual(driver.classify_case(seeded), driver.BATCHABLE)

    def test_unbounded_tick_effects_are_refused_when_claimed(self):
        case = self.cluster(isolation=driver.BATCHABLE, ops=[
            {'op': 'sync_randoms', 'keys': {}},
            {'op': 'tick', 'n': driver.MAX_BATCH_TICKS + 1, 'record': True}])
        with self.assertRaises(SystemExit) as raised:
            driver.classify_case(case)
        self.assertIn('ticks', str(raised.exception))

    def test_missing_or_unasserted_postconditions_are_refused(self):
        case = self.cluster(isolation=driver.BATCHABLE, postconditions=['check'],
                            ops=[{'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}])
        with self.assertRaises(SystemExit) as raised:
            driver.classify_case(case)
        self.assertIn('missing postcondition', str(raised.exception))
        unasserted = self.cluster(isolation=driver.BATCHABLE, postconditions=['check'],
                                  ops=[{'op': 'cmd', 'cmd': '/data get A', 'label': 'check'}])
        with self.assertRaises(SystemExit) as raised:
            driver.classify_case(unasserted)
        self.assertIn('no expected value', str(raised.exception))

    def test_batchable_cases_share_one_run_and_unrestricted_cases_get_their_own(self):
        batchable = [driver.prepare_case(self.cluster('a', 0)),
                     driver.prepare_case(self.cluster('b', 1))]
        unrestricted = driver.prepare_case(self.cluster(
            'c', 2, ops=[{'op': 'cmd', 'cmd': '/gamerule x y', 'label': 'g'}]))
        self.assertEqual(driver.case_batches(batchable + [unrestricted]),
                         [batchable, [unrestricted]])


class DdminTests(unittest.TestCase):
    def case(self):
        return driver.prepare_case({'id': 'entity:Test', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/summon test', 'label': 'summon', 'record': False},
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'},
            {'op': 'cmd', 'cmd': '/data get B', 'label': 'b'},
            {'op': 'cmd', 'cmd': '/data get C', 'label': 'c'},
            {'op': 'cmd', 'cmd': '/data get D', 'label': 'd'},
        ]})

    def test_ddmin_returns_a_1_minimal_failing_subset(self):
        calls = []

        def fails(subset):
            calls.append(list(subset))
            return 'a' in subset and 'c' in subset

        self.assertEqual(driver.ddmin(list('abcdef'), fails), ['a', 'c'])
        self.assertGreater(len(calls), 1)

    def test_probes_keep_original_order_and_prerequisites(self):
        case = self.case()
        original = [op.get('__id') for op in case['ops']]
        target = make_result(case, {'entity:Test/a'}).signatures
        probes = []

        def runner(probe):
            ids = [op.get('__id') for op in probe['ops']]
            probes.append(ids)
            self.assertEqual(ids, [op for op in original if op in ids])
            return make_result(probe, {'entity:Test/a'} if
                               {'entity:Test/a', 'entity:Test/d'} <= set(ids) else ())
        minimized, stats = driver.minimize_case(case, runner, target, max_runs=24)
        self.assertEqual([op['__id'] for op in driver._recorded_ops(minimized)],
                         ['entity:Test/a', 'entity:Test/d'])
        self.assertTrue(stats['minimal'])
        self.assertTrue(stats['verified'])
        self.assertGreater(stats['runs'], 0)

    def test_required_labels_survive_reduction(self):
        case = self.case()
        case['require_any'] = ['b']
        case['baseline'] = ['c']
        target = make_result(case, {'entity:Test/a'}).signatures

        def runner(probe):
            ids = {op['__id'] for op in driver._recorded_ops(probe)}
            return make_result(probe, {'entity:Test/a'} if
                               {'entity:Test/a', 'entity:Test/d'} <= ids else ())
        minimized, stats = driver.minimize_case(case, runner, target, max_runs=24)
        ids = {op['__id'] for op in driver._recorded_ops(minimized)}
        self.assertTrue(stats['verified'])
        self.assertIn('entity:Test/b', ids)
        self.assertIn('entity:Test/c', ids)
        self.assertIn('entity:Test/d', ids)

    def test_a_different_failure_is_not_accepted(self):
        case = self.case()
        target = {tuple(driver.failure_signature('messages', record('1'), record('2'),
                                                 op_id='entity:Test/a'))}

        def runner(probe):
            ids = {op['__id'] for op in driver._recorded_ops(probe)}
            return make_result(probe, {'entity:Test/b'} if
                               {'entity:Test/a', 'entity:Test/d'} <= ids else ())
        minimized, stats = driver.minimize_case(case, runner, target, max_runs=24)
        self.assertEqual(len(driver._recorded_ops(minimized)), 4)
        self.assertFalse(stats['minimal'])
        self.assertFalse(stats['verified'])

    def test_a_budget_hit_is_not_called_minimal(self):
        case = self.case()
        target = {tuple(driver.failure_signature('messages', record('1'), record('2'),
                                                 op_id='entity:Test/a'))}

        def runner(probe):
            return make_result(probe, {'entity:Test/a'})
        minimized, stats = driver.minimize_case(case, runner, target, max_runs=1)
        self.assertEqual(len(driver._recorded_ops(minimized)), 4)
        self.assertFalse(stats['minimal'])
        self.assertFalse(stats['verified'])
        self.assertEqual(stats['runs'], 1)

    def test_a_case_that_does_not_reproduce_standalone_is_not_reduced(self):
        case = self.case()
        target = {tuple(driver.failure_signature('messages', record('1'), record('2'),
                                                 op_id='entity:Test/a'))}

        def runner(probe):
            return make_result(probe)
        minimized, stats = driver.minimize_case(case, runner, target, max_runs=24)
        self.assertEqual(len(driver._recorded_ops(minimized)), 4)
        self.assertEqual(stats['runs'], 1)
        self.assertFalse(stats['verified'])


class PreambleTests(unittest.TestCase):
    def force_commands(self, count):
        return [(op.get('label'), op.get('cmd')) for op in driver.preamble(count)
                if str(op.get('label', '')).endswith('-force')]

    def test_each_forceload_request_stays_under_the_chunk_limit(self):
        for plots in ([0], list(range(84)), list(range(97)), list(range(104))):
            with self.subTest(plots=(plots[0], len(plots))):
                requests = self.force_commands(plots)
                self.assertEqual(len(requests), len(plots) + 1)
                for _, command in requests:
                    self.assertIsNotNone(re.fullmatch(r'/forceload add (-?\d+) (-?\d+)',
                                                      command), command)
                self.assertEqual(driver.plot_chunk_count(), 1)
                self.assertLessEqual(driver.plot_chunk_count(), driver.MAX_FORCELOAD_CHUNKS)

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

    def test_control_plot_does_not_follow_the_highest_selected_plot(self):
        controls = []
        for count in (1, 4, 9):
            ops = driver.preamble(list(range(count)))
            controls.append([op.get('cmd') for op in ops
                             if op.get('label') in ('control-force', 'control-floor',
                                                    'owner-position')])
        self.assertEqual(controls[0], controls[1])
        self.assertEqual(controls[1], controls[2])

    def test_preamble_state_is_verified_on_both_engines(self):
        ops = driver.preamble([0])
        recorded = [op['label'] for op in ops if driver._recorded(op)]
        for label in ('check-spawn_mobs', 'check-mob_drops', 'check-entity_drops',
                      'check-advance-time', 'check-advance-weather',
                      'check-spawn_wandering_traders', 'check-spawn-patrols',
                      'check-spawn_phantoms', 'check-spawn_wardens',
                      'check-show-advancement-messages', 'check-fire-spread-radius',
                      'check-difficulty', 'check-time', 'check-weather'):
            self.assertIn(label, recorded)
        time_probe = next(op for op in ops if op.get('label') == 'check-time')
        self.assertEqual(time_probe['cmd'], '/time query time')
        self.assertEqual(time_probe['expect_result'], 1000)

    def test_reset_ops_cover_the_isolation_contract_fields(self):
        ops = driver.reset_ops()
        labels = [op.get('label') for op in ops]
        for label in ('reset-time', 'reset-weather', 'reset-difficulty', 'reset-entities',
                      'reset-gamemode', 'reset-owner-position', 'reset-tick-state',
                      'reset-worldborder-center', 'reset-worldborder-size',
                      'reset-scoreboard-players'):
            self.assertIn(label, labels)
        self.assertFalse(any(op.get('record', True) for op in ops))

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
    def test_every_entry_pins_a_typed_witness_and_observations(self):
        entries = json.loads((ROOT / 'tools/quarantine.json').read_text())
        self.assertEqual(len(entries), 14)
        for entry in entries:
            witness = driver._entry_witness(entry)
            self.assertTrue(witness, entry['id'])
            self.assertTrue(all(len(item) == 7 and item[1] for item in witness), entry['id'])
            self.assertTrue(driver._entry_observations(entry), entry['id'])

    def case(self, cid='entity:Fixed'):
        return driver.prepare_case({'id': cid, 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]})

    def entry(self, case, **extra):
        result = make_result(case, changed=['health'])
        full = driver.failure_signature('messages', record('1b'), record('1L'),
                                        op_id=case['op_ids'][0])
        payload = {'id': case['id'], 'reason': 'r', 'issue': 7115,
                   'observations': list(result.op_ids), 'witness': [full]}
        payload.update(extra)
        return payload

    def run_recheck(self, tmp, entries, result, matrix=None, **kwargs):
        path = Path(tmp) / 'quarantine.json'
        path.write_text(json.dumps(entries))
        if matrix is None:
            matrix = {'domain': 'test', 'clusters': [
                {'id': entry['id'], 'plot': index, 'ops': [
                    {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]}
                for index, entry in enumerate(entries) if not entry.get('repro')]}
        report_path = Path(tmp) / 'recheck.json'
        with mock.patch.object(driver, 'QUARANTINE', path), \
                mock.patch.object(driver, 'RECHECK_REPORT', report_path), \
                mock.patch.object(driver, 'execute_case', return_value=result), \
                mock.patch.object(driver, 'execute_case_data',
                                  return_value=result) as data_run:
            report = driver.recheck_quarantine(
                matrix or {'domain': 'test', 'clusters': []},
                binary=Path(tmp) / 'sunrise-client', work_dir=Path(tmp) / 'work',
                quiet=True, **kwargs)
        return report, path, data_run

    def binary(self, tmp):
        binary = Path(tmp) / 'sunrise-client'
        binary.write_text('stand-in')
        return binary

    def test_promotion_needs_case_and_observation_ids(self):
        case = self.case()
        entries = [{'id': case['id'], 'reason': 'r'}]
        with tempfile.TemporaryDirectory() as tmp:
            self.binary(tmp)
            report, path, _ = self.run_recheck(
                tmp, entries, make_result(case, changed=['health']))
            self.assertEqual(report['missing_observations'], [case['id']])
            self.assertEqual(report['missing_witness'], [case['id']])
            self.assertEqual(report['fixed'], [])
            self.assertFalse(report['ok'])
            self.assertEqual(json.loads(path.read_text())[0]['reason'], 'r')

    def test_promotion_needs_clean_setup_strict_parity_and_a_state_witness(self):
        case = self.case()
        base = self.entry(case)
        with tempfile.TemporaryDirectory() as tmp:
            self.binary(tmp)
            dirty = make_result(case, changed=['health'], setup=[{
                'signature': ['', 'messages', '/preamble', 'a', 'b', '[]', '[]'],
                'kind': 'messages', 'position': 0}])
            report, _, _ = self.run_recheck(tmp, [base], dirty)
            self.assertEqual(report['still_failing'], [case['id']])
            self.assertEqual(report['fixed'], [])
            failing = make_result(case, {'entity:Fixed/a'}, changed=['health'])
            report, _, _ = self.run_recheck(tmp, [base], failing)
            self.assertEqual(report['mismatched_failures'], [case['id']])
            self.assertEqual(report['still_failing'], [])
            report, _, _ = self.run_recheck(tmp, [base], make_result(case))
            self.assertEqual(report['noop_suspects'], [case['id']])
            self.assertEqual(report['fixed'], [])

    def test_a_matching_failure_stays_still_failing(self):
        case = self.case()
        result = make_result(case, {'entity:Fixed/a'}, changed=['health'])
        entry = self.entry(case)
        entry['witness'] = [list(signature) for signature in result.signatures]
        with tempfile.TemporaryDirectory() as tmp:
            self.binary(tmp)
            report, _, _ = self.run_recheck(tmp, [entry], result)
            self.assertEqual(report['still_failing'], [case['id']])
            self.assertEqual(report['mismatched_failures'], [])

    def test_a_verified_case_is_promoted_under_the_lock_and_keeps_metadata(self):
        case = self.case()
        entries = [self.entry(case), {'id': 'entity:Other', 'reason': 'keep', 'issue': 1}]
        other = {'id': 'entity:Other', 'plot': 1, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]}
        fixed_cluster = {'id': case['id'], 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]}
        matrix = {'domain': 'test', 'clusters': [fixed_cluster, other]}
        with tempfile.TemporaryDirectory() as tmp:
            self.binary(tmp)
            with mock.patch.object(driver.file_lock, 'lock',
                                   wraps=driver.file_lock.lock) as lock:
                report, path, _ = self.run_recheck(
                    tmp, entries, make_result(case, changed=['health']), matrix=matrix,
                    auto_unquarantine=True)
            self.assertEqual(report['fixed'], [case['id']])
            remaining = json.loads(path.read_text())
            self.assertEqual([item['id'] for item in remaining], ['entity:Other'])
            self.assertEqual(remaining[0]['issue'], 1)
            self.assertGreaterEqual(lock.call_count, 2)
            self.assertFalse((Path(tmp) / 'recheck.json').is_symlink())

    def test_a_stale_entry_is_not_promoted(self):
        case = self.case()
        entry = self.entry(case)
        with tempfile.TemporaryDirectory() as tmp:
            self.binary(tmp)
            path = Path(tmp) / 'quarantine.json'
            path.write_text(json.dumps([entry]))

            def mutate(*_, **__):
                current = json.loads(path.read_text())
                current[0]['reason'] = 'concurrent edit'
                path.write_text(json.dumps(current))
                return make_result(case, changed=['health'])
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', Path(tmp) / 'r.json'), \
                    mock.patch.object(driver, 'execute_case', side_effect=mutate):
                report = driver.recheck_quarantine(
                    {'domain': 'test', 'clusters': [
                        {'id': case['id'], 'plot': 0, 'ops': [
                            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]}]},
                    binary=self.binary(tmp), work_dir=Path(tmp) / 'work',
                    auto_unquarantine=True, quiet=True)
            self.assertEqual(report['stale_entries'], [case['id']])
            self.assertEqual(report['fixed'], [])
            self.assertFalse(report['ok'])
            self.assertEqual(json.loads(path.read_text())[0]['reason'], 'concurrent edit')

    def test_a_failed_atomic_replace_keeps_the_old_entry(self):
        case = self.case()
        entry = self.entry(case)
        with tempfile.TemporaryDirectory() as tmp:
            self.binary(tmp)
            path = Path(tmp) / 'quarantine.json'
            path.write_text(json.dumps([entry]))
            real_replace = os.replace

            def replace(source, destination):
                if Path(destination).name == 'quarantine.json':
                    raise OSError('busy')
                return real_replace(source, destination)
            with mock.patch.object(driver, 'QUARANTINE', path), \
                    mock.patch.object(driver, 'RECHECK_REPORT', Path(tmp) / 'r.json'), \
                    mock.patch.object(driver, 'execute_case',
                                      return_value=make_result(case, changed=['health'])), \
                    mock.patch.object(driver.os, 'replace', side_effect=replace):
                report = driver.recheck_quarantine(
                    {'domain': 'test', 'clusters': [
                        {'id': case['id'], 'plot': 0, 'ops': [
                            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'}]}]},
                    binary=self.binary(tmp), work_dir=Path(tmp) / 'work',
                    auto_unquarantine=True, quiet=True)
            self.assertEqual(report['fixed'], [])
            self.assertEqual(report['stale_entries'], [case['id']])
            self.assertEqual(json.loads(path.read_text())[0]['id'], case['id'])
            self.assertEqual([item.name for item in Path(tmp).iterdir()
                              if item.name.startswith('.quarantine')], [])

    def test_a_data_backed_repro_is_used_and_must_match_the_case_id(self):
        case = self.case()
        with tempfile.TemporaryDirectory() as tmp:
            self.binary(tmp)
            repro = Path(tmp) / 'repro.json'
            repro.write_text(json.dumps(driver.repro_payload(case)))
            entry = self.entry(case, repro=str(repro))
            report, _, data_run = self.run_recheck(
                tmp, [entry], make_result(case, changed=['health']),
                auto_unquarantine=True)
            self.assertEqual(report['fixed'], [case['id']])
            data_run.assert_called_once()
            self.assertEqual(Path(data_run.call_args.args[1]), repro.resolve())

    def test_a_non_json_repro_is_refused(self):
        case = self.case()
        with tempfile.TemporaryDirectory() as tmp:
            self.binary(tmp)
            path = Path(tmp) / 'quarantine.json'
            path.write_text(json.dumps([self.entry(case, repro=str(Path(tmp) / 'repro.py'))]))
            with mock.patch.object(driver, 'QUARANTINE', path):
                with self.assertRaises(SystemExit) as raised:
                    driver.recheck_quarantine({'domain': 'test', 'clusters': []},
                                              binary=self.binary(tmp), quiet=True)
            self.assertIn('not JSON data', str(raised.exception))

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


class OrderIndependenceTests(unittest.TestCase):
    def result(self, ids, failed=(), preamble=(), records=True):
        return {'results': [{'cluster': cid, 'observations': [],
                             'op_ids': ['x'] if records else []} for cid in ids],
                'failed_clusters': list(failed),
                'preamble': {'mismatches': list(preamble)},
                'unattributed': [], 'repro_unverified': [], 'records': len(ids)}

    def check(self, forwards, backwards):
        matrix = {'domain': 'test', 'clusters': [
            {'id': 'a', 'plot': 0, 'ops': [{'op': 'cmd', 'cmd': '/x', 'label': 'x'}]},
            {'id': 'b', 'plot': 1, 'ops': [{'op': 'cmd', 'cmd': '/y', 'label': 'y'}]}]}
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
        report = self.check(self.result(['a', 'b']),
                            self.result(['b', 'a'], preamble=[{'label': 'x'}]))
        self.assertFalse(report['ok'])
        self.assertFalse(report['reverse_ok'])

    def test_a_case_without_records_is_not_order_independent(self):
        report = self.check(self.result(['a', 'b']), self.result(['b', 'a'], records=False))
        self.assertIn('b', report['missing_records'])
        self.assertFalse(report['ok'])

    def test_records_are_compared_by_stable_id_not_position(self):
        case = driver.prepare_case({'id': 'c', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get A', 'label': 'a'},
            {'op': 'cmd', 'cmd': '/data get B', 'label': 'b'}]})
        left = driver.Observation(case['op_ids'][0], record('ok'), record('ok'))
        right = driver.Observation(case['op_ids'][0], record('ok'), record('ok'))
        other = driver.Observation(case['op_ids'][1], record('ok'), record('ok'))
        forward = SimpleNamespace(observations=(left, other))
        reverse = SimpleNamespace(observations=(other, left))
        module = driver.runner_module()
        self.assertEqual(driver.order_differences(forward, reverse, case, module), [])
        changed = driver.Observation(case['op_ids'][0], record('ok'), record('ok'))
        typed = driver.Observation(case['op_ids'][0], record('ok'), record('1b'))
        differences = driver.order_differences(SimpleNamespace(observations=(changed,)),
                                               SimpleNamespace(observations=(typed,)),
                                               case, module)
        self.assertTrue(differences)
        self.assertEqual(differences[0]['op_id'], case['op_ids'][0])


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
                explicit = parity_paths.provenance(root, binary / 'explicit')
                missing = parity_paths.provenance(root, root / 'gone')
            self.assertEqual(Path(info['root']), root.resolve())
            self.assertEqual(Path(info['binary']), binary.resolve())
            self.assertTrue(info['binary_present'])
            self.assertFalse(info['binary_override'])
            self.assertTrue(explicit['binary_present'] is False)
            self.assertFalse(missing['binary_present'])
            self.assertIsNone(missing['binary_sha256'])

    def test_unique_work_directories_use_the_parity_prefix(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            first = driver._prepare_work(base, None)
            second = driver._prepare_work(base, None)
            self.assertNotEqual(first, second)
            self.assertTrue(first.is_absolute() and second.is_absolute())
            self.assertTrue(first.name.startswith('parity-'))
            self.assertTrue(second.name.startswith('parity-'))
            explicit = base / 'explicit'
            self.assertEqual(driver._prepare_work(base, explicit), explicit.resolve())
            explicit.joinpath('busy').write_text('x')
            with self.assertRaises(SystemExit):
                driver._prepare_work(base, explicit)

    def test_child_exit_1_without_a_report_surfaces_its_own_failure(self):
        proc = mock.Mock(returncode=1, stdout='child out', stderr='child failed: java missing',
                         timed_out=False)
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / 'binary'
            binary.write_text('x')
            with self.assertRaises(SystemExit) as raised, \
                    mock.patch.object(driver, '_run_process', return_value=proc):
                with driver.Session(Path(driver.ROOT), binary, timeout=5) as session:
                    session.execute([['case', [{'op': 'cmd', 'cmd': '/x', 'label': 'x'}]]])
            self.assertIn('java missing', str(raised.exception))
            self.assertIn('exited 1', str(raised.exception))

    def test_a_timeout_is_reported_distinctly_and_keeps_its_log(self):
        proc = mock.Mock(returncode=None, stdout='partial', stderr='', timed_out=True)
        with tempfile.TemporaryDirectory() as tmp:
            binary = Path(tmp) / 'binary'
            binary.write_text('x')
            with mock.patch.object(driver, '_run_process', return_value=proc):
                with driver.Session(Path(driver.ROOT), binary, timeout=5) as session:
                    with self.assertRaises(SystemExit) as raised:
                        session.execute([['case', [{'op': 'cmd', 'cmd': '/x', 'label': 'x'}]]])
            self.assertIn('timed out after 5s', str(raised.exception))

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

    def test_root_binds_the_invoked_executor(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / 'checkout'
            (root / 'tools').mkdir(parents=True)
            (root / 'tools' / 'parity_case_executor.py').write_text('')
            binary = Path(tmp) / 'binary'
            binary.write_text('x')
            with mock.patch.object(driver, '_run_process',
                                   side_effect=fake_process()) as run:
                with driver.Session(root, binary, timeout=5) as session:
                    session.execute([['case', [{'op': 'cmd', 'cmd': '/x', 'label': 'x'}]]])
            command, cwd = run.call_args.args[:2]
            self.assertEqual(command[1], str(root / 'tools' / 'parity_case_executor.py'))
            self.assertEqual(cwd, str(root.resolve()))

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
        for name in ('mega_harness_driver.py', 'parity_case_executor.py', 'parity_paths.py'):
            text = (ROOT / 'tools' / name).read_text(encoding='utf-8')
            self.assertNotIn('/srv/build/', text, name)

    def test_cli_documents_precedence_flags_and_the_seeded_permutation(self):
        import contextlib
        import io
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            driver.main(['--help'])
        text = out.getvalue()
        for flag in ('--recheck-quarantine', '--auto-unquarantine', '--verify-non-noop',
                     '--minimize', '--no-minimize', '--root', '--check-order-independence',
                     '--matrix', '--order-seed'):
            self.assertIn(flag, text)
        self.assertIn('SUNRISE_ROOT', text)
        self.assertIn('seeded permutation', text)
        self.assertIn('TURBO_BINARY', text)


class ValidateMatrixTests(unittest.TestCase):
    def cluster(self, cid='a', plot=0, ops=None):
        return {'id': cid, 'plot': plot,
                'ops': ops if ops is not None else [{'op': 'cmd', 'cmd': '/x', 'label': 'x'}]}

    def test_a_case_without_a_recorded_witness_is_refused(self):
        with self.assertRaises(SystemExit) as raised:
            driver.validate_matrix([self.cluster(
                ops=[{'op': 'cmd', 'cmd': '/x', 'record': False}])])
        self.assertIn('no recorded op', str(raised.exception))

    def test_duplicate_recorded_witness_labels_are_refused(self):
        cluster = {'id': 'a', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/a', 'label': 'same'},
            {'op': 'cmd', 'cmd': '/b', 'label': 'same'}]}
        problems = matrix.validate_matrix({'clusters': [cluster]})
        self.assertTrue(any('duplicate recorded witness labels' in problem
                            for problem in problems), problems)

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


class RunVerdictTests(unittest.TestCase):
    def test_a_typed_mismatch_fails_the_run_and_emits_a_json_repro(self):
        cluster = {'id': 'entity:Typed', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get a', 'label': 'typed-a'},
            {'op': 'cmd', 'cmd': '/data get b', 'label': 'typed-b'},
        ]}

        def render(op, group):
            if op.get('label') == 'typed-a':
                return base_record(op, '1b'), base_record(op, '1L')
            return base_record(op), base_record(op)

        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            binary = tmp / 'sunrise-client'
            binary.write_text('binary')
            with mock.patch.object(driver, '_run_process', side_effect=fake_process(render)):
                result = driver.run_matrix({'domain': 'test', 'clusters': [cluster]},
                                           binary=binary, work_dir=tmp / 'work',
                                           minimize=False, root=Path(driver.ROOT),
                                           write_last=False, quiet=True)
            self.assertTrue(driver.run_failed(result))
            self.assertEqual(result['failed_clusters'], ['entity:Typed'])
            row = result['results'][0]
            self.assertTrue(row['repro_verified'])
            self.assertTrue(row['repro'].endswith('.json'))
            self.assertEqual(list((tmp / 'work').rglob('*.py')), [])
            self.assertTrue((tmp / 'work' / row['repro']).is_file())
            self.assertEqual(result['isolation']['entity:Typed'], driver.BATCHABLE)

    def test_a_passing_case_emits_no_repro(self):
        cluster = {'id': 'entity:Clean', 'plot': 0, 'ops': [
            {'op': 'cmd', 'cmd': '/data get a', 'label': 'a'}]}
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            binary = tmp / 'sunrise-client'
            binary.write_text('binary')
            with mock.patch.object(driver, '_run_process', side_effect=fake_process()):
                result = driver.run_matrix({'domain': 'test', 'clusters': [cluster]},
                                           binary=binary, work_dir=tmp / 'work',
                                           minimize=False, root=Path(driver.ROOT),
                                           write_last=False, quiet=True)
            self.assertFalse(driver.run_failed(result))
            self.assertEqual(result['repros'], [])
            self.assertEqual(result['results'][0]['mismatches'], [])


def write_fixture(root):
    """A minimal prepared root: no external action-plan, no decompiled sources."""
    prepared = Path(root) / '.local' / 'sunrise-client' / '26.3'
    prepared.mkdir(parents=True, exist_ok=True)
    bars_on = {'east': 'true', 'north': 'false', 'south': 'false', 'waterlogged': 'false', 'west': 'false'}
    bars_off = dict(bars_on, east='false')
    (prepared / 'facts.json').write_text(json.dumps({
        'defaults': {'minecraft:air': {}},
        'states': [
            ['minecraft:iron_bars', False, False, '', {'properties': bars_on}],
            ['minecraft:iron_bars', False, False, '', {'properties': bars_off}],
            ['minecraft:wheat', False, False, '', {'properties': {'age': '0'}}],
            ['minecraft:wheat', False, False, '', {'properties': {'age': '1'}}],
        ]}))
    (prepared / 'block-behaviours.json').write_text(json.dumps({'blocks': [
        {'name': 'minecraft:iron_bars', 'class': ['IronBarsBlock']},
    ]}))
    (prepared / 'entity-types.json').write_text(json.dumps({
        'minecraft:pig': {'attributes': {}}, 'minecraft:villager': {'attributes': {}}}))
    harness = Path(root) / 'crates/sunrise-gameplay/src/game/administration/command_harness.rs'
    harness.parent.mkdir(parents=True, exist_ok=True)
    harness.write_text('match kind {\n    "tick" => {}\n    _ => {}\n}\n')
    return prepared


class NonNoopTests(unittest.TestCase):
    def random_tick_cluster(self):
        return {'id': 'random_tick:wheat', 'kind': 'random_tick',
                'baseline': ['self-outcome-0'], 'require_any': ['self-outcome-1'], 'ops': [
            {'op': 'random_tick'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 wheat[age=0]', 'label': 'self-outcome-0'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 wheat[age=1]', 'label': 'self-outcome-1'},
        ]}

    def test_initial_age_only_is_a_noop_suspect(self):
        cluster = self.random_tick_cluster()
        labels = ['#random_tick', 'self-outcome-0', 'self-outcome-1']
        records = [record('ok'), record('Test passed', True), record('Test failed', False)]
        verdict = driver.verify_non_noop(cluster, labels, records)
        self.assertTrue(verdict['suspect'])

    def test_above_probe_baseline_is_not_movement(self):
        # Sugar cane: above-outcome-1 is the initial air, above-outcome-0 the grown cane.
        cluster = {'id': 'random_tick:SugarCaneBlock:sugar_cane', 'kind': 'random_tick',
                   'baseline': ['self-outcome-0', 'above-outcome-1'],
                   'require_any': ['above-outcome-0'], 'ops': [{'op': 'random_tick'}]}
        labels = ['self-outcome-0', 'above-outcome-0', 'above-outcome-1']
        records = [record('ok'), record('no', False), record('air', True)]
        self.assertTrue(driver.verify_non_noop(cluster, labels, records)['suspect'])
        records = [record('ok'), record('cane', True), record('no', False)]
        self.assertFalse(driver.verify_non_noop(cluster, labels, records)['suspect'])

    def test_grown_age_is_observable_state_change(self):
        cluster = self.random_tick_cluster()
        labels = ['#random_tick', 'self-outcome-0', 'self-outcome-1']
        records = [record('ok'), record('Test failed', False), record('Test passed', True)]
        self.assertFalse(driver.verify_non_noop(cluster, labels, records)['suspect'])

    def test_ai_tick_equal_before_after_is_flagged(self):
        cluster = {'id': 'ai_tick:Bee', 'kind': 'ai_tick', 'ops': [{'op': 'tick'}]}
        labels = ['health-before', 'health-after']
        verdict = driver.verify_non_noop(cluster, labels, [record('20'), record('20')])
        self.assertTrue(verdict['suspect'])

    def test_exclusive_state_predicates_that_both_pass_moved(self):
        cluster = {'id': 'update:bars', 'kind': 'block_update', 'ops': [
            {'op': 'tick'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 bars[east=false]', 'label': 'bars-before'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 bars[east=true]', 'label': 'bars-after'},
        ]}
        labels = ['bars-before', 'bars-after']
        verdict = driver.verify_non_noop(cluster, labels, [record('ok'), record('ok')])
        self.assertFalse(verdict['suspect'])

    def test_identical_failing_observations_stay_suspect(self):
        cluster = {'id': 'update:bars', 'kind': 'block_update', 'ops': [
            {'op': 'tick'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 bars[east=false]', 'label': 'bars-before'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 bars[east=true]', 'label': 'bars-after'},
        ]}
        labels = ['bars-before', 'bars-after']
        failed = record('no', False)
        verdict = driver.verify_non_noop(cluster, labels, [failed, failed])
        self.assertTrue(verdict['suspect'])

    def test_ai_tick_stimulus_pair_moves(self):
        cluster = {'id': 'ai_tick:Bee', 'kind': 'ai_tick', 'ops': [{'op': 'tick'}]}
        labels = ['health-before', 'health-after']
        verdict = driver.verify_non_noop(cluster, labels, [record('20'), record('16')])
        self.assertFalse(verdict['suspect'])

    def test_static_precheck_flags_missing_state_assertion(self):
        cluster = {'id': 'random_tick:x', 'kind': 'random_tick', 'ops': [
            {'op': 'random_tick'},
            {'op': 'cmd', 'cmd': '/say hi', 'label': 'self-outcome-0'},
        ]}
        flags = matrix.static_noop_flags([cluster])
        self.assertEqual(len(flags), 1)
        self.assertIn('no block/NBT state assertion', flags[0]['reason'])

    def test_static_precheck_uses_the_runtime_outcome_labels(self):
        cluster = {'id': 'random_tick:x', 'kind': 'random_tick',
                   'baseline': ['above-outcome-0', 'self-outcome-0'], 'ops': [
            {'op': 'random_tick'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 wheat[age=0]', 'label': 'above-outcome-0'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 wheat[age=0]', 'label': 'self-outcome-0'},
        ]}
        flags = matrix.static_noop_flags([cluster])
        self.assertIn('no non-baseline transition', flags[0]['reason'])


class WitnessTests(unittest.TestCase):
    def test_expect_result_mismatch_fails_the_prerequisite(self):
        cluster = {'id': 'entity:Pig', 'ops': [
            {'op': 'cmd', 'cmd': '/summon pig', 'label': 'summon', 'record': False},
            {'op': 'cmd', 'cmd': '/execute if entity @e', 'label': 'identity', 'expect_result': 1},
        ]}
        failures = driver.prerequisite_failures(cluster, [{'results': [[False, 0]]}])
        self.assertEqual(len(failures), 1)
        self.assertIn('expected result 1', failures[0]['reason'])

    def test_proven_prerequisite_passes(self):
        cluster = {'id': 'entity:Pig', 'ops': [
            {'op': 'cmd', 'cmd': '/execute if entity @e', 'label': 'identity', 'expect_result': 1},
        ]}
        self.assertEqual(driver.prerequisite_failures(cluster, [{'results': [[True, 1]]}]), [])

    def test_light_precondition_requires_the_typed_levels(self):
        cluster = {'id': 'random_tick:ice', 'ops': [
            {'op': 'light', 'pos': [0, 200, 0], 'expect_light': [14, None]}]}
        failures = driver.prerequisite_failures(cluster, [{'results': [[True, 13], [True, 0]]}])
        self.assertEqual(len(failures), 1)
        self.assertIn('expected light', failures[0]['reason'])
        self.assertEqual(driver.prerequisite_failures(
            cluster, [{'results': [[True, 14], [True, 7]]}]), [])

    def test_missing_intended_transition_fails_the_fixture(self):
        cluster = {'id': 'random_tick:ice', 'require_any': ['self-outcome-1', 'self-outcome-2'], 'ops': [
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 ice', 'label': 'self-outcome-1'},
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 air', 'label': 'self-outcome-2'},
        ]}
        failures = driver.prerequisite_failures(
            cluster, [{'results': [[False, 0]]}, {'results': [[False, 0]]}])
        self.assertEqual([f['reason'] for f in failures], ['missing intended vanilla transition'])

    def test_observed_transition_passes(self):
        cluster = {'id': 'random_tick:ice', 'require_any': ['self-outcome-1'], 'ops': [
            {'op': 'cmd', 'cmd': '/execute if block 0 0 0 ice', 'label': 'self-outcome-1'},
        ]}
        self.assertEqual(driver.prerequisite_failures(cluster, [{'results': [[True, 1]]}]), [])


class MatrixContentTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.addCleanup(matrix.configure, ROOT)
        write_fixture(self.tmp.name)
        self.root = Path(self.tmp.name)

    def built(self, domain):
        matrix.configure(self.root)
        return matrix.build(domain)

    def test_random_tick_cases_are_only_real_random_tick_overrides(self):
        # Source audit: these overrides change state on the first draw with no RNG gate.
        matrix.configure(self.root)
        states = {case[0] for case in matrix.RANDOM_TICK_CASES}
        self.assertEqual(states, {
            'minecraft:sugar_cane[age=0]', 'minecraft:cactus[age=0]',
            'minecraft:farmland[moisture=7]', 'minecraft:redstone_ore[lit=true]',
            'minecraft:ice', 'minecraft:snow[layers=1]'})
        for gone in ('minecraft:barrel', 'minecraft:frogspawn', 'minecraft:frosted_ice',
                     'minecraft:redstone_lamp', 'minecraft:chest', 'minecraft:comparator'):
            self.assertNotIn(gone, {state.split('[', 1)[0] for state in states})

    def test_every_random_tick_case_declares_a_fireable_transition(self):
        harness = self.root / 'crates/sunrise-gameplay/src/game/administration/command_harness.rs'
        harness.write_text('match kind {\n    "random_tick" => {}\n    _ => {}\n}\n')
        written, _ = matrix.generate(self.root, ['random_tick', 'random_tick_scale', 'random_tick_rest'])
        self.assertTrue(written)
        clusters = [cluster for path in written for cluster in json.loads(path.read_text())['clusters']]
        self.assertTrue(clusters)
        for cluster in clusters:
            self.assertEqual(cluster['kind'], 'random_tick', cluster['id'])
            required = set(cluster.get('require_any') or ())
            baseline = set(cluster.get('baseline') or ())
            labels = {op.get('label') for op in cluster['ops']}
            self.assertTrue(required, cluster['id'])
            self.assertEqual(required & baseline, set(), cluster['id'])
            self.assertTrue((required | baseline) <= labels, cluster['id'])
        self.assertEqual(matrix.static_noop_flags(clusters), [])

    def test_lava_case_requires_a_fire_transition(self):
        matrix.configure(self.root)
        ops = [op for op in matrix._lava_fire_labels()]
        self.assertTrue(ops)
        self.assertTrue(all(re.search(r'outcome-\d+$', label) for label in ops))

    def test_entity_ids_are_typed_and_identities_are_witnessed(self):
        b = matrix.Builder({'defaults': {}, 'states': []}, {'blocks': []},
                           {'minecraft:pig': {'attributes': {}}})
        matrix.entity_clusters(b, limit=1)
        cluster = b.batch[0]
        cmds = [op['cmd'] for op in cluster['ops'] if op['op'] == 'cmd']
        self.assertTrue(any('type=minecraft:pig' in cmd for cmd in cmds))
        identities = [op for op in cluster['ops'] if op.get('label') == 'identity-summon']
        self.assertEqual(identities[0].get('expect_result'), 1)
        self.assertFalse(any(cmd.startswith('/tick step') for cmd in cmds))
        self.assertTrue(any(op['op'] == 'tick' for op in cluster['ops']))

    def test_be_keys_are_load_payload_only(self):
        source = Path(self.tmp.name) / 'HopperBlockEntity.java'
        source.write_text('''class HopperBlockEntity extends BlockEntity {
   public static int x(CompoundTag tag) { return tag.getIntOr("x", 0); }
   protected void loadAdditional(ValueInput input) {
      this.cooldown = input.getIntOr("TransferCooldown", -1);
      this.conditional = input.getIntOr("OnlyWithBook", 0);
   }
   protected void saveAdditional(ValueOutput output) {
      super.saveAdditional(output);
      if (!this.book.isEmpty()) {
         output.putInt("OnlyWithBook", this.conditional);
      }
      output.putInt("TransferCooldown", this.cooldown);
   }
}''')
        self.assertEqual(matrix.extract_be_keys(source), {'TransferCooldown': 'int'})

    def test_random_tick_light_precondition_has_a_readiness_witness(self):
        harness = self.root / 'crates/sunrise-gameplay/src/game/administration/command_harness.rs'
        harness.write_text('match kind {\n    "random_tick" => {}\n    _ => {}\n}\n')
        written, _ = matrix.generate(self.root, ['random_tick_scale'])
        scale = json.loads(Path(written[0]).read_text())
        ice = next(c for c in scale['clusters'] if c['id'] == 'random_tick:IceBlock:ice')
        ready = [op for op in ice['ops'] if op.get('label') == 'ready-IceBlock-0']
        self.assertEqual(len(ready), 1)
        self.assertEqual(ready[0]['expect_result'], 1)

    def test_ai_goal_case_proves_a_profession_transition(self):
        b = self.built('ai_tick')
        cluster = next(c for c in b.batch if c['id'] == 'ai_tick:VillagerGoal')
        witness = next(op for op in cluster['ops'] if op.get('label') == 'profession-after')
        self.assertEqual(witness['expect_result'], 1)
        self.assertIn('minecraft:farmer', witness['cmd'])
        self.assertTrue(any(op['op'] == 'tick' and op.get('n') for op in cluster['ops']))

    def test_generated_entity_ticks_pair_a_typed_stimulus(self):
        b = self.built('ai_tick_scale')
        cluster = next(c for c in b.batch if c['id'] == 'ai_tick:Villager')
        labels = [op.get('label') for op in cluster['ops'] if op['op'] == 'cmd']
        self.assertIn('before-portal', labels)
        self.assertIn('after-portal', labels)
        self.assertIn('health-pre', labels)
        self.assertNotIn('health-before', labels)

    def test_ai_scale_carries_the_real_goal_and_entity_ticks(self):
        b = self.built('ai_tick_scale')
        goal = next(c for c in b.batch if c['id'] == 'ai_tick:VillagerGoal')
        witness = next(op for op in goal['ops'] if op.get('label') == 'profession-after')
        self.assertEqual(witness['expect_result'], 1)
        villager = next(c for c in b.batch if c['id'] == 'ai_tick:Villager')
        self.assertEqual(villager['kind'], 'entity')

    def test_random_tick_preconditions_are_asserted(self):
        harness = self.root / 'crates/sunrise-gameplay/src/game/administration/command_harness.rs'
        harness.write_text('match kind {\n    "random_tick" => {}\n    _ => {}\n}\n')
        written, _ = matrix.generate(self.root, ['random_tick', 'random_tick_scale',
                                                 'random_tick_rest'])
        clusters = [cluster for path in written
                    for cluster in json.loads(path.read_text())['clusters']]
        cane = next(c for c in clusters if c['id'] == 'random_tick:SugarCaneBlock:sugar_cane')
        self.assertTrue(any('minecraft:water' in op.get('cmd', '') for op in cane['ops']))
        ice = next(c for c in clusters if c['id'] == 'random_tick:IceBlock:ice')
        light = next(op for op in ice['ops'] if op['op'] == 'light')
        self.assertEqual(light['expect_light'], [14, None])
        self.assertTrue(any('minecraft:stone' in op.get('cmd', '') for op in ice['ops']))
        lava = next(c for c in clusters if c['id'] == 'random_tick:lava')
        before = [index for index, op in enumerate(lava['ops'])
                  if (op.get('label') or '').startswith('no-fire-before-')]
        tick = next(index for index, op in enumerate(lava['ops'])
                    if op['op'] == 'random_tick')
        self.assertTrue(before)
        self.assertTrue(all(index < tick for index in before))

    def test_nbt_round_trips_compare_typed_values_on_source_and_clone(self):
        matrix.configure(self.root)
        source = (self.root / '.local/minecraft/26.3/sources/server/net/minecraft/world/'
                  'level/block/entity/HopperBlockEntity.java')
        source.parent.mkdir(parents=True, exist_ok=True)
        source.write_text('''class HopperBlockEntity extends BlockEntity {
   protected void loadAdditional(ValueInput input) {
      this.cooldown = input.getIntOr("TransferCooldown", -1);
   }
   protected void saveAdditional(ValueOutput output) {
      output.putInt("TransferCooldown", this.cooldown);
   }
}''')
        b = matrix.Builder({'defaults': {}, 'states': []},
                           {'blocks': [{'name': 'minecraft:hopper',
                                        'class': ['HopperBlockEntity']}]}, {})
        matrix.block_entity_clusters(b, picks=['minecraft:hopper'])
        cluster = b.batch[0]
        merged = next(op for op in cluster['ops'] if op.get('label') == 'merged-TransferCooldown')
        clone = next(op for op in cluster['ops'] if op.get('label') == 'clone-TransferCooldown')
        self.assertEqual(merged.get('expect_result'), 1)
        self.assertEqual(clone.get('expect_result'), 1)
        self.assertIn('{TransferCooldown:7}', merged['cmd'])
        self.assertIn('{TransferCooldown:7}', clone['cmd'])

    def test_scale_round_trips_require_their_assertions(self):
        off = {'north': 'false', 'south': 'false', 'east': 'false', 'west': 'false'}
        facts = {'defaults': {}, 'states': [
            ['minecraft:oak_fence', False, False, '', {'properties': off}],
            ['minecraft:oak_fence', False, False, '', {'properties': dict(off, north='true')}]]}
        b = matrix.Builder(facts, {'blocks': [{'name': 'minecraft:oak_fence',
                                               'class': ['FenceBlock']}]}, {})
        matrix.block_update_auto_clusters(b, [('FenceBlock', 1)], 's2')
        cluster = b.batch[0]
        for label in ('oak_fence-off', 'oak_fence-on', 'oak_fence-off-again'):
            op = next(op for op in cluster['ops'] if op.get('label') == label)
            self.assertEqual(op.get('expect_result'), 1, label)

    def test_all_builds_the_ai_tick_domain(self):
        text = (ROOT / 'tools' / 'gen_parity_matrix.py').read_text()
        all_block = text.split("if domain == 'all':", 1)[1].split('elif domain', 1)[0]
        self.assertIn('ai_tick_clusters(b)', all_block)


class SourceHygieneTests(unittest.TestCase):
    def test_no_multiline_comment_banners(self):
        for name in ('gen_parity_matrix.py', 'test_parity_matrix_parity.py'):
            lines = (ROOT / 'tools' / name).read_text().splitlines()
            banners = [(i + 1, line) for i, line in enumerate(lines[1:], start=0)
                       if line.strip().startswith('#') and lines[i].strip().startswith('#')]
            self.assertEqual(banners, [], name)

    def test_generator_never_unlinks_tracked_tests(self):
        text = (ROOT / 'tools' / 'gen_parity_matrix.py').read_text()
        self.assertNotIn('unlink', text)
        self.assertNotIn('test_wave1_', text)

    def test_all_includes_ai_and_random_tick_domains(self):
        text = (ROOT / 'tools' / 'gen_parity_matrix.py').read_text()
        for domain in ("'random_tick'", "'ai_tick'", "'ai_tick_scale'", "'random_tick_rest'"):
            self.assertIn(domain, text)

    def test_be_labels_do_not_claim_a_dangling_pair(self):
        for name in ('gen_parity_matrix.py',):
            text = (ROOT / 'tools' / name).read_text()
            self.assertNotIn('merged-before-', text)
            self.assertNotIn('-before-tick', text)

    def test_dragon_repro_is_data_with_the_positive_result(self):
        path = ROOT / 'tools/repro_turbo_ai_tick_rest_dragon_fireball.json'
        data = parity_case_executor.load(path)
        ops = [op for _name, group in data['groups'] for op in group]
        self.assertTrue(any(str(op.get('cmd', '')).startswith('/execute unless entity')
                            for op in ops))
        self.assertTrue(any(op.get('label') == 'projectile-consumed'
                            and op.get('expect_result') == 1 for op in ops))

    def test_quarantined_ai_cases_keep_their_typed_key(self):
        frog = next(c for c in matrix.AI_SCALE_CASES if c[0] == 'minecraft:frog')
        self.assertEqual(frog[3], ['Variant'])
        piglin = next(c for c in matrix.AI_SCALE_CASES if c[0] == 'minecraft:zombified_piglin')
        self.assertEqual(piglin[3], ['AngerTime'])

    def test_repros_are_data_backed_and_runnable(self):
        repros = sorted((ROOT / 'tools').glob('repro_turbo_*.json'))
        self.assertEqual(len(repros), 16)
        for path in repros:
            data = parity_case_executor.load(path)
            self.assertEqual(data['schema'], parity_case_executor.SCHEMA, path.name)
            self.assertTrue(data['case']['id'], path.name)
            self.assertTrue(data['groups'], path.name)
            self.assertEqual(data['args']['limit'], 500, path.name)
            self.assertEqual(list((ROOT / 'tools').glob(path.stem + '.py')), [])


class CleanCheckoutTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.addCleanup(matrix.configure, ROOT)
        self.root = Path(self.tmp.name)
        write_fixture(self.root)

    def test_generation_needs_no_external_action_plan_and_writes_under_root(self):
        written, _ = matrix.generate(self.root, ['blocks'])
        paths = [Path(path) for path in written]
        for path in paths:
            self.assertTrue(str(path).startswith(str(self.root)), path)
            self.assertFalse(matrix.validate_matrix(json.loads(path.read_text())), path)
        matrix_path = self.root / '.local/turbo/matrix_blocks.json'
        self.assertTrue(matrix_path.is_file())
        self.assertFalse((self.root / '.local/turbo/wave1_blocks_mega.py').exists())
        self.assertEqual(list((self.root / '.local/turbo').glob('*.py')), [])

    def test_random_tick_domains_generate_with_the_harness_op(self):
        harness = self.root / 'crates/sunrise-gameplay/src/game/administration/command_harness.rs'
        harness.write_text('match kind {\n    "random_tick" => {}\n    _ => {}\n}\n')
        written, _ = matrix.generate(self.root, ['random_tick', 'random_tick_scale', 'random_tick_rest'])
        self.assertTrue(written)
        rest = json.loads((self.root / '.local/turbo/matrix_random_tick_rest.json').read_text())
        lava = next(c for c in rest['clusters'] if c['id'] == 'random_tick:lava')
        self.assertTrue(lava['require_any'])
        self.assertTrue(all(re.search(r'outcome-\d+$', label) for label in lava['require_any']))
        scale = json.loads((self.root / '.local/turbo/matrix_random_tick_scale.json').read_text())
        ids = [c['id'] for c in scale['clusters']]
        self.assertFalse(any('frogspawn' in cid or 'frosted_ice' in cid or 'redstone_lamp' in cid
                             for cid in ids))
        ice = next(c for c in scale['clusters'] if c['id'] == 'random_tick:IceBlock:ice')
        self.assertTrue(ice['require_any'])

    def test_missing_harness_op_is_reported(self):
        with self.assertRaises(SystemExit) as caught:
            matrix.generate(self.root, ['random_tick'])
        self.assertIn('#7963', str(caught.exception))
        self.assertFalse((self.root / '.local/turbo/matrix_random_tick.json').exists())

    def test_malformed_prepared_input_is_a_clear_error(self):
        (self.root / '.local/sunrise-client/26.3/facts.json').write_text('[]')
        with self.assertRaises(SystemExit) as caught:
            matrix.generate(self.root, ['blocks'])
        self.assertIn('malformed prepared input', str(caught.exception))

    def test_nightly_domains_skip_gated_random_tick(self):
        runnable, gated = matrix.runnable_domains(self.root)
        self.assertFalse(set(runnable) & set(matrix._RANDOM_TICK_DOMAINS))
        self.assertEqual(set(gated), set(matrix._RANDOM_TICK_DOMAINS))

    def test_random_tick_gate_also_probes_the_driver(self):
        harness = self.root / 'crates/sunrise-gameplay/src/game/administration/command_harness.rs'
        harness.write_text('match kind {\n    "random_tick" => {}\n    _ => {}\n}\n')
        runnable, gated = matrix.runnable_domains(self.root)
        self.assertNotIn('random_tick', runnable)
        self.assertIn('gated', gated['random_tick'])

    def test_external_gap_dir_is_not_read(self):
        with mock.patch.dict('os.environ', {'PARITY_GAP_DIR': '/nonexistent/gap'}):
            written, _ = matrix.generate(self.root, ['blocks'])
        self.assertTrue(written)
        self.assertFalse((Path('/nonexistent/gap') / 'action-plan.json').exists())

class NightlyEntryTests(unittest.TestCase):
    def fixture(self, tmp):
        root = Path(tmp)
        prepared = root / '.local/sunrise-client/26.3'
        prepared.mkdir(parents=True)
        for name in ('facts.json', 'block-behaviours.json', 'entity-types.json'):
            (prepared / name).write_text('{}')
        binary = root / 'sunrise-client'
        binary.write_text('')
        matrix_path = root / '.local/turbo/matrix_blocks.json'
        matrix_path.parent.mkdir(parents=True)
        matrix_path.write_text(json.dumps({'domain': 'blocks', 'clusters': [
            {'id': 'blocks:x', 'plot': 0, 'kind': 'block',
             'ops': [{'op': 'cmd', 'cmd': '/x', 'label': 'x'}]}]}))
        return root, binary, matrix_path

    def verdict(self, **overrides):
        result = {'failed_clusters': [], 'noop_suspects': [], 'unattributed': [],
                  'repro_unverified': [], 'preamble': {'mismatches': []},
                  'records': 1, 'passed': 1, 'wall_seconds': 0.0, 'results': []}
        result.update(overrides)
        return result

    def test_missing_prerequisites_are_errors_not_skips(self):
        from tools import test_parity_matrix_parity as nightly
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(nightly.main(['--root', tmp]), 1)
            root, _binary, _matrix = self.fixture(tmp)
            self.assertEqual(nightly.main(['--root', tmp, '--binary', str(root / 'none')]), 1)

    def test_shared_preamble_failure_is_not_zero(self):
        from tools import test_parity_matrix_parity as nightly
        with tempfile.TemporaryDirectory() as tmp:
            root, binary, matrix_path = self.fixture(tmp)
            cases = {
                'preamble': self.verdict(preamble={'mismatches': [{'label': 'preamble[0]'}]}),
                'unattributed': self.verdict(unattributed=[{'position': 0, 'cmd': '/x'}]),
                'noop': self.verdict(noop_suspects=['blocks:x']),
            }
            for name, result in cases.items():
                with self.subTest(name), \
                        mock.patch.object(nightly.gen, 'generate', return_value=([matrix_path], False)), \
                        mock.patch.object(nightly.driver, 'run_matrix', return_value=result):
                    self.assertEqual(nightly.main(['--root', tmp, '--binary', str(binary)]), 1)

    def test_only_selects_cases_across_domains(self):
        from tools import test_parity_matrix_parity as nightly
        with tempfile.TemporaryDirectory() as tmp:
            root, binary, _matrix = self.fixture(tmp)
            paths = []
            for domain, cid in (('a', 'a:x'), ('b', 'b:y')):
                path = root / f'.local/turbo/matrix_{domain}.json'
                path.write_text(json.dumps({'domain': domain, 'clusters': [{
                    'id': cid, 'plot': 0, 'kind': 'block',
                    'ops': [{'op': 'cmd', 'cmd': '/x', 'label': 'x'}]}]}))
                paths.append(path)
            calls = []

            def run(matrix, **kwargs):
                calls.append((matrix['domain'], kwargs.get('only')))
                return self.verdict()

            with mock.patch.object(nightly.gen, 'generate', return_value=(paths, False)), \
                    mock.patch.object(nightly.driver, 'run_matrix', side_effect=run):
                self.assertEqual(nightly.main(['--root', tmp, '--binary', str(binary),
                                               '--only', 'a:x,b:y']), 0)
                self.assertEqual(calls, [('a', ['a:x']), ('b', ['b:y'])])
                calls.clear()
                self.assertEqual(nightly.main(['--root', tmp, '--binary', str(binary),
                                               '--only', 'missing:case']), 2)
                self.assertEqual(calls, [])

    def test_a_generator_noop_or_gated_domain_fails_or_skips_honestly(self):
        from tools import test_parity_matrix_parity as nightly
        with tempfile.TemporaryDirectory() as tmp:
            root, binary, matrix_path = self.fixture(tmp)
            with mock.patch.object(nightly.gen, 'generate', return_value=([matrix_path], True)), \
                    mock.patch.object(nightly.driver, 'run_matrix', return_value=self.verdict()):
                self.assertEqual(nightly.main(['--root', tmp, '--binary', str(binary)]), 1)
            with mock.patch.object(nightly.gen, 'runnable_domains',
                                   return_value=([], {'random_tick': 'needs #7963'})), \
                    mock.patch.object(nightly.gen, 'generate', return_value=([], False)), \
                    mock.patch.object(nightly.driver, 'run_matrix') as run:
                self.assertEqual(nightly.main(['--root', tmp, '--binary', str(binary)]), 0)
                run.assert_not_called()


class RecheckMatrixLocationTests(unittest.TestCase):
    def test_recheck_finds_the_generated_matrix_location(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_fixture(root)
            self.addCleanup(matrix.configure, ROOT)
            matrix.generate(root, ['blocks'])
            data = json.loads((root / '.local/turbo/matrix_blocks.json').read_text())
            cid = data['clusters'][0]['id']
            case = driver.prepare_case(data['clusters'][0])
            witness = driver.failure_signature('messages', record('1b'), record('1L'),
                                               op_id=case['op_ids'][0])
            (root / 'tools').mkdir(parents=True, exist_ok=True)
            (root / 'tools/quarantine.json').write_text(json.dumps([{
                'id': cid, 'reason': 'r', 'observations': list(case['op_ids']),
                'witness': [witness]}]))
            binary = root / 'sunrise-client'
            binary.write_text('stand-in')
            found = driver.load_quarantine_matrix(root)
            self.assertIn(cid, {cluster['id'] for cluster in found['clusters']})
            with mock.patch.object(driver, 'execute_case',
                                   return_value=make_result(case, changed=['health'])):
                report = driver.recheck_quarantine(root=root, binary=binary, quiet=True)
            self.assertEqual(report['missing_from_matrices'], [])
            self.assertEqual(report['checked'], 1)
            self.assertEqual(report['fixed'], [cid])


class ParityScopeTests(unittest.TestCase):
    def test_declared_scope_resolves_to_sources(self):
        from tools import parity
        scope = parity.harness_settings(
            ROOT / 'tools/test_parity_matrix_parity.py').get('PARITY_RUST_SCOPE')
        self.assertTrue(scope)
        files = [path.relative_to(ROOT).as_posix() for path in (ROOT / 'crates').rglob('*.rs')]
        for prefix in scope:
            self.assertTrue(prefix.endswith('/'), prefix)
            self.assertTrue(any(path.startswith(prefix) for path in files), prefix)
        kept, _reason = parity.narrow_rust_sources(
            ['crates/sunrise-gameplay/src/game/administration/command_harness.rs'], scope)
        self.assertEqual(kept, ['crates/sunrise-gameplay/src/game/administration/command_harness.rs'])


class GeneratorCliTests(unittest.TestCase):
    def test_generator_lists_domains_without_inputs(self):
        import contextlib
        import io
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(matrix.main(['--root', str(ROOT), '--list']), 0)
        self.assertIn('random_tick', out.getvalue())

    def test_no_absolute_build_paths_in_the_tools(self):
        for name in ('gen_parity_matrix.py', 'mega_harness_driver.py', 'test_parity_matrix_parity.py'):
            text = (ROOT / 'tools' / name).read_text(encoding='utf-8')
            self.assertNotIn('/srv/build/', text, name)


if __name__ == '__main__':
    unittest.main()
