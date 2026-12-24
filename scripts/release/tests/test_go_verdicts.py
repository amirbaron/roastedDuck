from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from go_verdicts import read_verdicts


class GoVerdictsTest(unittest.TestCase):
    def test_subtests_and_verdicts(self):
        started, finished = read_verdicts("\x16=== RUN   TestA\n\x16=== RUN   TestA/one\n"
                                          "\x16--- FAIL: TestA (0.10s)\n\x16    --- SKIP: TestA/one (0.00s)\n")
        self.assertEqual(started, {"TestA", "TestA/one"})
        self.assertEqual(finished, {"TestA": "fail", "TestA/one": "skip"})

    def test_output_of_a_child_process_is_not_a_verdict(self):
        started, finished = read_verdicts("\x16=== RUN   TestA\n    a_test.go:7: child:\n"
                                          "        === RUN   TestA\n        --- PASS: TestA (0.09s)\n"
                                          "\x16--- FAIL: TestA (0.10s)\n")
        self.assertEqual((started, finished), ({"TestA"}, {"TestA": "fail"}))

    def test_verdict_after_output_without_newline(self):
        _, finished = read_verdicts("\x16=== RUN   TestA\nprinted\x16--- PASS: TestA (0.10s)\n")
        self.assertEqual(finished, {"TestA": "pass"})

    def test_repeated_verdict_rejected(self):
        with self.assertRaises(AssertionError):
            read_verdicts("\x16--- PASS: TestA (0.10s)\n\x16--- PASS: TestA (0.10s)\n")


if __name__ == "__main__":
    unittest.main()
