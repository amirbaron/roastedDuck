from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from assemble_release import newest_artifacts, unsuccessful_jobs


class AssembleReleaseTest(unittest.TestCase):
    def test_artifact_of_the_last_attempt_is_used(self):
        old = {"id": 1, "name": "a", "created_at": "2026-12-24T20:00:00Z"}
        new = {"id": 2, "name": "a", "created_at": "2026-12-24T22:00:00Z"}
        self.assertEqual(newest_artifacts([old, new]), {"a": new})
        self.assertEqual(newest_artifacts([new, old]), {"a": new})

    def test_failures_of_earlier_attempts_are_recorded(self):
        jobs = [{"name": "good", "conclusion": "success", "html_url": "", "steps": []},
                {"name": "bad", "conclusion": "failure", "html_url": "u",
                 "steps": [{"name": "one", "conclusion": "success"}, {"name": "two", "conclusion": "failure"}]}]
        with patch("assemble_release.api", return_value={"jobs": jobs}):
            self.assertEqual(unsuccessful_jobs({"id": 7, "run_attempt": 1}), [])
            self.assertEqual(unsuccessful_jobs({"id": 7, "run_attempt": 2}),
                             [{"attempt": 1, "name": "bad", "conclusion": "failure", "url": "u", "failed_steps": ["two"]}])


if __name__ == "__main__":
    unittest.main()
