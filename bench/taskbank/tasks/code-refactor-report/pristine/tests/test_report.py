import unittest

import report
import textutil


class SlugTest(unittest.TestCase):
    def test_same_behaviour(self):
        for value in ["Hello World", "A  B--C", "", None, 7]:
            self.assertEqual(report.slugify(value), textutil.slugify(value))
    def test_report_slug(self):
        self.assertEqual(report.report_slug("My Report!"), "my-report")


if __name__ == "__main__":
    unittest.main()
