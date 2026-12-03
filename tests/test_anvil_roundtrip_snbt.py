"""The Anvil harness SNBT parser: quoted strings, typed arrays, and hard failures."""

import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import anvil_roundtrip_mega as mega  # noqa: E402


class SnbtTests(unittest.TestCase):
    def test_single_quoted_strings(self):
        self.assertEqual(mega.parse_snbt('{CustomName: \'{"text":"W2 chest"}\'}'),
                         {'CustomName': ('str', '{"text":"W2 chest"}')})
        self.assertEqual(mega.parse_snbt("'{\"text\":\"wave2\"}'"), ('str', '{"text":"wave2"}'))
        self.assertEqual(mega.parse_snbt(r"'a\'b'"), ('str', "a'b"))

    def test_empty_typed_arrays(self):
        self.assertEqual(mega.parse_snbt('[I;]'), ('I', ()))
        self.assertEqual(mega.parse_snbt('[L; ]'), ('L', ()))
        self.assertEqual(mega.parse_snbt('{a: [B;]}'), {'a': ('B', ())})

    def test_unparsable_values_raise(self):
        for text in ('{a: [I; 1,]}', '{a: }', "'unterminated", '[I; nope]'):
            with self.assertRaises(mega.SnbtError, msg=text):
                mega.parse_snbt(text)


if __name__ == '__main__':
    unittest.main()
