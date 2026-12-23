"""Runs the unmodified upstream tests with an installed client, and compares each verdict.

Usage: run-upstream.py PYTHON DUCKDB_PYTHON_CHECKOUT OUTPUT_DIR [--reference JUNIT_XML] [-- PYTEST_ARGUMENTS]

The checkout is that of `python/upstream.json`. The tests run in a working directory, home and
temporary directory of their own below OUTPUT_DIR, which must be new. Without arguments for pytest
they are `tests/fast` in three processes. The reference is the `junit.xml` of a run with the
official wheel.
"""

import argparse
import collections
import os
from pathlib import Path
import subprocess
import sys
import xml.etree.ElementTree as ElementTree


def verdicts(path):
    found = {}
    for case in ElementTree.parse(path).getroot().iter("testcase"):
        verdict, message = "passed", ""
        for child in case:
            if child.tag in ("failure", "error", "skipped"):
                verdict = "xfailed" if child.get("type") == "pytest.xfail" else child.tag
                message = child.get("message") or ""
        found[f"{case.get('classname')}::{case.get('name')}"] = (verdict, message)
    return found


def compare(reference, path):
    expected, actual = verdicts(reference), verdicts(path)
    groups = collections.Counter()
    for name in sorted(expected.keys() | actual.keys()):
        before, after = expected.get(name, ("absent", "")), actual.get(name, ("absent", ""))
        if before[0] != after[0]:
            groups[f"{before[0]} -> {after[0]}"] += 1
            print(f"{before[0]} -> {after[0]}: {name}\n    {after[1][:300]!r}")
    print(f"{len(expected)} and {len(actual)} tests, {sum(groups.values())} verdicts differ: {dict(groups)}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("python", type=Path)
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--reference", type=Path)
    arguments, tests = parser.parse_known_args()
    tests = [test for test in tests if test != "--"] or ["tests/fast", "-n", "3"]
    source, output = arguments.source.resolve(), arguments.output.resolve()
    for name in ("work", "home", "tmp"):
        (output / name).mkdir(parents=True)
    environment = dict(
        os.environ,
        HOME=str(output / "home"),
        TMPDIR=str(output / "tmp"),
        PYTHONPYCACHEPREFIX=str(output / "pycache"),
    )
    tests = [str(source / test) if test.startswith("tests/") else test for test in tests]
    command = [
        # Not resolved: the link of a virtual environment is what selects it.
        *("nice", "-n", "19", str(arguments.python.absolute()), "-P", "-m", "pytest", "-q"),
        *("-c", str(source / "pyproject.toml"), f"--rootdir={source}", "-p", "no:codspeed"),
        *("-o", f"cache_dir={output / 'cache'}", f"--basetemp={output / 'pytest'}"),
        *(f"--junitxml={output / 'junit.xml'}", *tests),
    ]
    with (output / "log").open("w") as log:
        code = subprocess.run(command, cwd=output / "work", env=environment, stdout=log, stderr=log).returncode
    print((output / "log").read_text().rstrip().rsplit("\n", 1)[-1])
    if arguments.reference:
        compare(arguments.reference, output / "junit.xml")
    sys.exit(code)


main()
