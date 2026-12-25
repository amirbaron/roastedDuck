"""Runs the unmodified upstream tests with an installed client, and compares each verdict.

Usage: run-upstream.py PYTHON DUCKDB_PYTHON_CHECKOUT OUTPUT_DIR [--reference JUNIT_XML] [-- PYTEST_ARGUMENTS]

The checkout is that of `python/upstream.json`. The tests run in a working directory, home and
temporary directory of their own below OUTPUT_DIR, which must be new. Without arguments for pytest
they are `tests/fast` in three processes. The reference is the `junit.xml` of a run with the
official wheel; differences that `python/test-differences.json` does not declare are printed.
"""

import argparse
import collections
import os
from pathlib import Path
import subprocess
import sys

import verdicts


def compare(reference, path):
    official, ours = verdicts.read(reference), verdicts.read(path)
    differences = verdicts.differences(official, ours)
    groups = collections.Counter()
    for name, difference in differences.items():
        change = f"{difference['official']} -> {difference['ours']}"
        groups[change] += 1
        if not difference["declared"]:
            print(f"{change}: {name}\n    {difference['message'][:300]!r}")
    undeclared = sum(not difference["declared"] for difference in differences.values())
    print(f"{len(official)} and {len(ours)} tests, {len(differences)} verdicts differ: {dict(groups)}")
    print(f"{undeclared} of them are not in {verdicts.DECLARED.name}")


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
