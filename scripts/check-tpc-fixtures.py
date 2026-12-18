#!/usr/bin/env python3
"""Check the data returned by tpch_queries/answers and tpcds_queries/answers.

Use the string constants actually compiled into the reference, since some
of them differ from the corresponding .sql and .csv files. No dbgen run or
DuckDB build is needed. REF or the first argument selects the source tree.
"""
import os
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
DEFAULT = ROOT / ".context/artifacts/duckdb-src/duckdb-2.0.1"
CONSTANT = re.compile(rb"const uint8_t (\w+)\[\] = \{([^}]*)\}")


def verify(source, extension, generator, count, scales):
    crate = ROOT / "crates" / extension
    header = source / "extension" / extension / generator / "include" / f"{extension}_constants.hpp"
    arrays = {key.decode(): body for key, body in CONSTANT.findall(header.read_bytes())}
    expected = {}
    for i in range(1, count + 1):
        name = ("q" if extension == "tpch" else "") + f"{i:02d}"
        expected[f"{extension.upper()}_QUERIES_{name}"] = crate / "queries" / f"{name}.sql"
        for sf in scales:
            key = f"{extension.upper()}_ANSWERS_SF{sf.replace('.', '_')}_{name}"
            expected[key] = crate / "answers" / f"sf{sf}" / f"{name}.csv"

    errors = []
    for key in arrays.keys() ^ expected.keys():
        errors.append(f"unexpected or missing reference constant {key}")
    for key, path in expected.items():
        if key not in arrays:
            continue
        data = bytes(map(int, re.findall(rb"\d+", arrays[key])))
        if not data.endswith(b"\0") or b"\0" in data[:-1]:
            errors.append(f"invalid C string in {key}")
        elif not path.is_file() or path.read_bytes() != data[:-1]:
            errors.append(f"{path.relative_to(ROOT)} differs from {key}")
    if not errors:
        print(f"{extension} matched {len(expected)} embedded strings")
    return errors


if __name__ == "__main__":
    ref = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(os.environ.get("REF", DEFAULT))
    mismatches = verify(ref, "tpch", "dbgen", 22, ["0.01", "0.1", "1"])
    mismatches += verify(ref, "tpcds", "dsdgen", 99, ["0.01", "1"])
    if mismatches:
        sys.exit("\n".join(sorted(mismatches)))
