#!/usr/bin/env python3
"""Compares the answers that depend on the platform with those of DuckDB's own release for it.

Runs conformance/platform-answers.sql in DuckDB's shell and in ours: last digits of floating
point results (`long double`, fused multiply-adds, the C library's functions) and the order of
hash maps. DuckDB's shell is the pinned release for this platform, or the one that --reference
names. Exits with 1 if a line differs."""

import argparse
import difflib
import hashlib
import json
import pathlib
import platform
import subprocess
import sys
import tarfile
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
RELEASE = "https://github.com/duckdb/duckdb/releases/download/v{version}/{archive}"


def official_shell(directory):
    """Downloads the pinned DuckDB shell for this platform into `directory`."""
    pins = json.loads((ROOT / "scripts/release/reference-pins.json").read_text())
    machine = {"x86_64": "amd64", "aarch64": "arm64"}.get(platform.machine(), platform.machine())
    pin = pins.get(f"{platform.system().lower()}-{machine}", {})
    if "shell_archive" not in pin:
        sys.exit("no DuckDB shell is pinned for this platform; name one with --reference")
    url = RELEASE.format(version=pins["version"], archive=pin["shell_archive"])
    with urllib.request.urlopen(url, timeout=120) as response:
        data = response.read()
    if hashlib.sha256(data).hexdigest() != pin["shell_archive_sha256"]:
        sys.exit(f"{url} is not the pinned archive")
    archive = directory / pin["shell_archive"]
    archive.write_bytes(data)
    with tarfile.open(archive) as files:
        files.extract("duckdb", directory, filter="data")
    return directory / "duckdb"


def answers(shell, output):
    """Runs the statements in `shell`, keeps its output and returns the lines."""
    with open(ROOT / "conformance/platform-answers.sql", "rb") as statements:
        run = subprocess.run(
            [shell, "-no-agent", "-no-init", "-list"],
            stdin=statements,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=600,
        )
    output.write_bytes(run.stdout)
    return run.stdout.decode(errors="backslashreplace").splitlines()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=pathlib.Path, required=True, help="roastedDuck's shell")
    parser.add_argument("--reference", type=pathlib.Path, help="DuckDB's shell")
    parser.add_argument("--out", type=pathlib.Path, required=True, help="a new directory")
    arguments = parser.parse_args()
    arguments.out.mkdir(parents=True)
    reference = arguments.reference or official_shell(arguments.out)
    expected = answers(reference.resolve(), arguments.out / "duckdb.txt")
    actual = answers(arguments.binary.resolve(), arguments.out / "roastedduck.txt")
    difference = list(difflib.unified_diff(expected, actual, "DuckDB", "roastedDuck", lineterm="", n=0))
    print("\n".join(difference[:400]))
    changed = sum(line.startswith("-") for line in difference[2:])
    print(f"{len(expected)} lines, {changed} of DuckDB's differ")
    return 1 if difference or not expected else 0


if __name__ == "__main__":
    sys.exit(main())
