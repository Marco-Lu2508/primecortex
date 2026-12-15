import unittest

import helper
from app.textutil import title_case


class TitleTest(unittest.TestCase):
    def test_ready(self):
        self.assertTrue(helper.READY)
    def test_words(self):
        self.assertEqual(title_case("hello brave world"), "Hello Brave World")
    def test_mixed(self):
        self.assertEqual(title_case("mIXED case HERE"), "Mixed Case Here")


if __name__ == "__main__":
    unittest.main()
