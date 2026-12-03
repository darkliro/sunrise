"""The SNBT parser: quoted strings, typed arrays, escapes, and hard failures (no prepared data)."""

import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools.snbt import SnbtError, parse_snbt, record  # noqa: E402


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

    def test_empty_structures_survive_flatten(self):
        self.assertEqual(record(parse_snbt('{a: {}, b: []}')),
                         {'a': ('empty', 'compound'), 'b': ('empty', 'list')})

    def test_unparsable_values_raise(self):
        for text in ('{a: [I; 1,]}', '{a: }', "'unterminated", '[I; nope]', r'"\u12"'):
            with self.assertRaises(SnbtError, msg=text):
                parse_snbt(text)


if __name__ == '__main__':
    unittest.main()
