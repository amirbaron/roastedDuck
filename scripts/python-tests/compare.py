"""Runs the compare-*.py scripts with two installed clients and lists the outcomes that differ.

Usage: compare.py CPP_PYTHON RUST_PYTHON OUTPUT_DIR [script names]

Each script gets a new, empty working directory and home, and writes its outcomes to one JSON file.
A name that 2.0 removed is an outcome too: both clients must refuse it alike.
"""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

SCRIPTS = Path(__file__).resolve().parent
# What two runs of one engine do not have in common.
VOLATILE = [
    (r"0x[0-9a-f]+", "<address>"),
    (r"unnamed_relation_[0-9a-f]{16}", "<relation>"),
    (r"__duckdb_source_[0-9a-f]+", "<source>"),
    (r'((?:elapsed_seconds|timing|latency|[a-z_]+_time)\\*"): ?[0-9.e-]+', r"\1: 0"),
    (r"Stack Trace:.*?(?=\"[,}])", "<stack trace>"),
    (r"compare-[a-z0-9-]+\.py\.(cpp|rust)", "<output>"),
]


def text(outcome):
    result = json.dumps(outcome, sort_keys=True, ensure_ascii=False)
    for pattern, replacement in VOLATILE:
        result = re.sub(pattern, replacement, result)
    return result


def excerpt(line, other):
    """The part of a text around its first difference from another."""
    start = next((at for at, pair in enumerate(zip(line, other)) if pair[0] != pair[1]), min(len(line), len(other)))
    return line[max(start - 200, 0) : start + 200]


def run(python, script, output):
    """The outcomes of a script, or how it failed."""
    shutil.rmtree(output, ignore_errors=True)
    for name in ("work", "home", "tmp"):
        (output / name).mkdir(parents=True)
    report = output / "work" / "report.json"
    environment = dict(
        os.environ,
        HOME=str(output / "home"),
        TMPDIR=str(output / "tmp"),
        PYTHONPYCACHEPREFIX=str(output / "pycache"),
    )
    command = ["nice", "-n", "19", python, "-P", str(SCRIPTS / script), str(report)]
    try:
        done = subprocess.run(
            command, cwd=output / "work", env=environment, capture_output=True, text=True, timeout=300
        )
    except subprocess.TimeoutExpired:
        return {"<run>": "timeout"}
    if done.returncode:
        return {"<run>": f"exit {done.returncode}: {done.stderr[-500:]}"}
    written = json.loads(report.read_text())
    return written.get("outcomes", written)


def main():
    cpp, rust, output = sys.argv[1], sys.argv[2], Path(sys.argv[3]).resolve()
    names = sys.argv[4:] or sorted(path.name for path in SCRIPTS.glob("compare-*.py"))
    outcomes = differences = 0
    for name in names:
        expected = run(cpp, name, output / f"{name}.cpp")
        actual = run(rust, name, output / f"{name}.rust")
        if "<run>" in expected:
            print(f"{name}: does not run with the reference: {expected['<run>']}")
        if not (isinstance(expected, dict) and isinstance(actual, dict)):
            expected, actual = {"<all>": expected}, {"<all>": actual}
        keys = list(dict.fromkeys([*expected, *actual]))
        differ = [key for key in keys if text(expected.get(key)) != text(actual.get(key))]
        outcomes += len(keys)
        differences += len(differ)
        print(f"{name}: {len(keys)} outcomes, {len(differ)} differ")
        for key in differ:
            cpp_text, rust_text = text(expected.get(key)), text(actual.get(key))
            print(f"  {key}\n    cpp  {excerpt(cpp_text, rust_text)}\n    rust {excerpt(rust_text, cpp_text)}")
    print(f"{len(names)} scripts, {outcomes} outcomes, {differences} differ")


main()
