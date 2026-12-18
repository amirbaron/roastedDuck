#!/usr/bin/env python3
"""Compare every typed auto-loading signature with the matching DuckDB CLI.

Each probe opens a fresh session with concrete values. Compare the return
type and value, or the exception type and first message line. One-argument
age depends on the clock, so compare only its result type and nullability.
"""
import argparse
import csv
import io
import os
from pathlib import Path
import runpy
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
REGISTRY = runpy.run_path(str(ROOT / "scripts/generate-function-lists.py"))
INPUTS = {
    "BIGINT": "3::BIGINT",
    "DATE": "DATE '2001-02-03'",
    "TIMESTAMP": "TIMESTAMP '2001-02-03 04:05:06.125'",
    "TIMESTAMPTZ": "TIMESTAMPTZ '2001-02-03 04:05:06.125+00'",
    "TIMESTAMP_NS": "TIMESTAMP_NS '2001-02-03 04:05:06.125'",
    "TIMESTAMPTZ_NS": "TIMESTAMPTZ_NS '2001-02-03 04:05:06.125+00'",
    "TIME": "TIME '04:05:06.125'",
    "TIME_NS": "TIME_NS '04:05:06.125'",
    "TIMETZ": "TIMETZ '04:05:06.125-04:30'",
    "INTERVAL": "INTERVAL '1 hour'",
}


def probe(name, signature):
    types = signature.split(">")[0][1:-1].replace("'", "").split(",")
    part = "'day'" if "DATE" in types else "'hour'"
    values = dict(INPUTS, VARCHAR="'UTC'" if name in ("timezone", "time_bucket") else part,
                  **{"VARCHAR[]": f"[{part}]"})
    args = [values[t] for t in types]
    if name == "time_bucket" and len(types) == 3 and types[2] == "INTERVAL":
        args[-1] = "INTERVAL '1 minute'"
    if name in ("range", "generate_series") and types[0] == "BIGINT":
        args = ["1::BIGINT", "3::BIGINT", "1::BIGINT"][:len(args)] if len(args) > 1 else args
    output = "v IS NOT NULL" if name == "age" and len(types) == 1 else "v"
    return f"SELECT typeof(v), {output} FROM (SELECT {name}({', '.join(args)}) AS v)"


def execute(binary, sql, home):
    result = subprocess.run(
        [binary, "-no-init", "-no-agent", "-noheader", "-csv",
         "-c", "SET TimeZone='UTC'", "-c", sql],
        env=dict(os.environ, HOME=str(home), TZ="UTC", TMPDIR=str(home)),
        cwd=home, capture_output=True, text=True, timeout=30,
    )
    if result.returncode == 1 and result.stderr and not result.stdout:
        error = result.stderr.splitlines()[0]
        if " Error:" in error and not error.startswith("INTERNAL"):
            return ("error", error)
    rows = list(csv.reader(io.StringIO(result.stdout)))
    if result.returncode or len(rows) != 1 or len(rows[0]) != 2 or result.stderr:
        raise RuntimeError(f"{binary}: {sql}: exit={result.returncode}, "
                           f"stdout={result.stdout[:240]!r}, stderr={result.stderr[:240]!r}")
    return ("value", *rows[0])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, default=os.environ.get(
        "REF", ROOT / ".context/artifacts/duckdb-src/duckdb-2.0.1"))
    parser.add_argument("--binary", type=Path, default=Path(
        os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "release/roastedDuck")
    parser.add_argument("--reference", type=Path)
    args = parser.parse_args()
    source = args.source.resolve()
    reference = (args.reference or source / "build/release/duckdb").resolve()
    binary = args.binary.resolve()
    if binary.samefile(reference):
        parser.error("comparison requires two distinct binaries")
    entries = REGISTRY["extension_overloads"](source)
    failures = errors = 0
    with tempfile.TemporaryDirectory(prefix="temporal-overloads-") as home:
        for name, extension, signature in entries:
            sql = probe(name, signature)
            expected = execute(reference, sql, home)
            errors += expected[0] == "error"
            try:
                actual = execute(binary, sql, home)
            except (RuntimeError, subprocess.TimeoutExpired) as error:
                failures += 1
                print(error)
                continue
            if expected != actual:
                failures += 1
                print(f"{extension} {sql}\n  C++ {expected}\n  Rust {actual}")
    print(f"{len(entries)} signatures, {len(entries) - errors} reference values, "
          f"{errors} reference errors, {failures} differences")
    return int(failures != 0)


if __name__ == "__main__":
    raise SystemExit(main())
