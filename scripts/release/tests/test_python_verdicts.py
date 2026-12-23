"""Which differences between two runs of upstream's tests a release may have."""
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "python-tests"))
from verdicts import differences

DECLARED = {"tests": {"a::skips": {"official": "skipped", "ours": "passed", "reason": ""}}, "races": {"a::race": ""}}


class VerdictTests(unittest.TestCase):
    def check(self, name, official, ours, expected):
        cases = [{} if verdict == "absent" else {name: (verdict, "")} for verdict in (official, ours)]
        found = differences(*cases, declared=DECLARED)
        self.assertEqual([difference["declared"] for difference in found.values()], expected)

    def test_equal_verdicts_are_no_difference(self):
        self.check("a::other", "failure", "failure", [])

    def test_a_declared_difference(self):
        self.check("a::skips[1]", "skipped", "passed", [True])

    def test_another_verdict_than_declared(self):
        self.check("a::skips[1]", "skipped", "failure", [False])
        self.check("a::skips[1]", "passed", "failure", [False])

    def test_a_missing_test(self):
        self.check("a::other", "passed", "absent", [False])
        self.check("a::race", "passed", "absent", [False])

    def test_a_race(self):
        self.check("a::race", "passed", "failure", [True])
        self.check("a::race", "failure", "passed", [True])


if __name__ == "__main__":
    unittest.main()
