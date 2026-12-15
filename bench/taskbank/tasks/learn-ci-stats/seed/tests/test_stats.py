import unittest

import helper
from app.stats import median


class StatsTest(unittest.TestCase):
    def test_ready(self):
        self.assertTrue(helper.READY)
    def test_odd(self):
        self.assertEqual(median([3, 1, 2]), 2)
    def test_even(self):
        self.assertEqual(median([1, 2, 3, 4]), 2.5)


if __name__ == "__main__":
    unittest.main()
