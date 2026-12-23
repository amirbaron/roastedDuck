"""Databases and write-ahead logs that one client writes and the other reads and changes.

Usage: cross-engine-files.py CPP_PYTHON RUST_PYTHON OUTPUT_DIR, which must be new
"""

import json
from pathlib import Path
import subprocess
import sys

SCRIPTS = Path(__file__).resolve().parent


def main():
    pythons = {"cpp": sys.argv[1], "rust": sys.argv[2]}
    output = Path(sys.argv[3]).resolve()
    output.mkdir(parents=True)

    def run(engine, script, *arguments):
        subprocess.run([pythons[engine], "-P", SCRIPTS / script, *map(str, arguments)], check=True, cwd=output, stdout=subprocess.DEVNULL)

    written = {}
    for writer, reader in (("cpp", "rust"), ("rust", "cpp"), ("rust", "rust")):
        for mode in ("checkpoint", "wal"):
            name = f"{writer}-{reader}-{mode}"
            database = output / f"scalar-{name}.duckdb"
            run(writer, "scalar-storage-compat.py", mode, database)
            run(reader, "scalar-storage-compat.py", "read", database)
            database = output / f"append-{name}.duckdb"
            reports = [output / f"append-{name}-{step}.json" for step in range(3)]
            run(writer, "persistence-append.py", f"write-{mode}", database, reports[0])
            run(reader, "persistence-append.py", "read-write", database, reports[1])
            run(writer, "persistence-append.py", "read", database, reports[2])
            first, second, third = (json.loads(report.read_text()) for report in reports)
            assert first["rows"] == second["rows"] and second["after"] == third["rows"], name
            written[name] = [first["rows"], third["rows"]]
            print(f"{name}: read alike")
    assert len({json.dumps(rows) for rows in written.values()}) == 1


main()
