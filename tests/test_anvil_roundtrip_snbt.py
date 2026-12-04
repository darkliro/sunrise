"""The SNBT parser: quoted strings, typed arrays, escapes, float bits, separators and hard failures."""

import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools.snbt import SnbtError, parse_snbt, record, walk  # noqa: E402


class SnbtTests(unittest.TestCase):
    def test_single_quoted_strings(self):
        self.assertEqual(parse_snbt('{CustomName: \'{"text":"W2 chest"}\'}'),
                         {'CustomName': ('str', '{"text":"W2 chest"}')})
        self.assertEqual(parse_snbt("'{\"text\":\"wave2\"}'"), ('str', '{"text":"wave2"}'))
        self.assertEqual(parse_snbt(r"'a\'b'"), ('str', "a'b"))

    def test_empty_typed_arrays(self):
        self.assertEqual(parse_snbt('[I;]'), ('I', ()))
        self.assertEqual(parse_snbt('[L; ]'), ('L', ()))
        self.assertEqual(parse_snbt('{a: [B;]}'), {'a': ('B', ())})

    def test_uppercase_long_and_escapes(self):
        self.assertEqual(parse_snbt('0L'), ('l', 0))
        self.assertEqual(parse_snbt('[L; 0L]'), ('L', (0,)))
        self.assertEqual(parse_snbt(r'"a\u00a7b"'), ('str', 'a\u00a7b'))
        self.assertEqual(parse_snbt(r'"a\nb"'), ('str', 'a\nb'))

    def test_float_bits_are_distinct(self):
        self.assertNotEqual(parse_snbt('0.0f'), parse_snbt('-0.0f'))
        self.assertNotEqual(parse_snbt('0.0d'), parse_snbt('-0.0d'))
        self.assertNotEqual(record(parse_snbt('0.0f')), record(parse_snbt('-0.0f')))

    def test_typed_array_item_kind_must_match(self):
        self.assertEqual(parse_snbt('[I; 1]'), ('I', (1,)))
        for text in ('[I; 1b]', '[I; 1L]', '[B; 1]', '[L; 1]', '[I; 1.0]'):
            with self.assertRaises(SnbtError, msg=text):
                parse_snbt(text)

    def test_missing_separators_raise(self):
        for text in ('{a:1 b:2}', '[1 2]', '[I; 1 2]', '{a:1,b:2 c:3}'):
            with self.assertRaises(SnbtError, msg=text):
                parse_snbt(text)

    def test_folded_markers_raise(self):
        for text in ('{<...>}', '[<...>]', '[I; 1, <...>]', '<...>', '{a:<...>}'):
            with self.assertRaises(SnbtError, msg=text):
                parse_snbt(text)

    def test_structure_stays_in_the_path(self):
        dotted = record(parse_snbt('{"a.b": 1}'))
        nested = record(parse_snbt('{a: {b: 1}}'))
        self.assertNotEqual(set(dotted), set(nested))
        self.assertIn(r'a\.b', dotted)
        self.assertIn('a.b', nested)
        self.assertEqual(dotted[r'a\.b'], ('i', 1))
        self.assertEqual(list(walk(parse_snbt('{"a.b": 1}')))[0][0], (('key', 'a.b'),))
        self.assertEqual(list(walk(parse_snbt('{a: {b: 1}}')))[0][0], (('key', 'a'), ('key', 'b')))

    def test_empty_structures_survive_flatten(self):
        self.assertEqual(record(parse_snbt('{a: {}, b: []}')),
                         {'a': ('empty', 'compound'), 'b': ('empty', 'list')})

    def test_unparsable_values_raise(self):
        for text in ('{a: [I; 1,]}', '{a: }', "'unterminated", '[I; nope]', r'"\u12"'):
            with self.assertRaises(SnbtError, msg=text):
                parse_snbt(text)


if __name__ == '__main__':
    unittest.main()
