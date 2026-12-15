import unittest

from freq import word_frequency


class FreqTest(unittest.TestCase):
    def test_basic(self):
        self.assertEqual(word_frequency("The cat, the CAT!"), {"the": 2, "cat": 2})
    def test_empty(self):
        self.assertEqual(word_frequency(" . ! "), {})
    def test_punct(self):
        self.assertEqual(word_frequency('(one) "two" three.'), {"one": 1, "two": 1, "three": 1})


if __name__ == "__main__":
    unittest.main()
