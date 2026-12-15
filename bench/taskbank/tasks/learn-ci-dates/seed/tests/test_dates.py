import unittest
from datetime import date

import helper
from app.dates import days_between


class DatesTest(unittest.TestCase):
    def test_ready(self):
        self.assertTrue(helper.READY)
    def test_week(self):
        self.assertEqual(days_between(date(2024, 1, 1), date(2024, 1, 8)), 7)
    def test_same(self):
        self.assertEqual(days_between(date(2024, 3, 3), date(2024, 3, 3)), 0)


if __name__ == "__main__":
    unittest.main()
