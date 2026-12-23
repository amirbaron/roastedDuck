"""The verdicts of upstream's Python tests, and which differences from the official wheel are expected."""

import json
from pathlib import Path
import xml.etree.ElementTree as ElementTree

DECLARED = Path(__file__).resolve().parents[2] / "python/test-differences.json"


def read(path):
    """The verdict and message of every test in a `junit.xml`."""
    found = {}
    for case in ElementTree.parse(path).getroot().iter("testcase"):
        verdict, message = "passed", ""
        for child in case:
            if child.tag in ("failure", "error", "skipped"):
                verdict = "xfailed" if child.get("type") == "pytest.xfail" else child.tag
                message = child.get("message") or ""
        name = f"{case.get('classname')}::{case.get('name')}"
        assert name not in found, name
        found[name] = (verdict, message)
    assert found, f"no tests in {path}"
    return found


def differences(official, ours, declared=None):
    """The tests whose verdicts differ, each with whether that is declared."""
    declared = declared or json.loads(DECLARED.read_text())
    found = {}
    for name in sorted(official.keys() | ours.keys()):
        before, after = official.get(name, ("absent", "")), ours.get(name, ("absent", ""))
        if before[0] == after[0]:
            continue
        expected = name in declared["races"] and {before[0], after[0]} == {"passed", "failure"}
        for start, difference in declared["tests"].items():
            if name.startswith(start) and (before[0], after[0]) == (difference["official"], difference["ours"]):
                expected = True
        found[name] = {"official": before[0], "ours": after[0], "message": after[1], "declared": expected}
    return found
