import unittest

import helper
from app.calc import clamp


class ClampTest(unittest.TestCase):
    def test_ready(self):
        self.assertTrue(helper.READY)
    def test_above(self):
        self.assertEqual(clamp(42, 0, 10), 10)
    def test_below(self):
        self.assertEqual(clamp(-1, 0, 10), 0)


if __name__ == "__main__":
    unittest.main()
