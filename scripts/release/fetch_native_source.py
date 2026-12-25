#!/usr/bin/env python3
"""Fetch the pinned DuckDB source with the C API, ADBC and Swift tests into OUT/duckdb."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import tarfile
import urllib.request

pins = json.loads((Path(__file__).resolve().parent / "reference-pins.json").read_text())
version = pins["version"]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--out", type=Path, required=True)
args = parser.parse_args()
args.out.mkdir(parents=True, exist_ok=False)
archive = args.out / f"duckdb-v{version}.tar.gz"
url = f"https://codeload.github.com/duckdb/duckdb/tar.gz/refs/tags/v{version}"
with urllib.request.urlopen(url, timeout=90) as response, archive.open("wb") as stream:
    shutil.copyfileobj(response, stream)
with archive.open("rb") as stream:
    assert hashlib.file_digest(stream, "sha256").hexdigest() == pins["source_sha256"]
with tarfile.open(archive) as source:
    source.extractall(args.out, filter="data")
print((args.out / f"duckdb-{version}").rename(args.out / "duckdb").resolve())
