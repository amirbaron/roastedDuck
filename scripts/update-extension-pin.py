"""Write `extensions/<name>/upstream.json` for the source a DuckDB release pins.

The test drivers check the tests they copy from the source against its hashes.
"""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess


def hashes(source, directory, endings):
    files = subprocess.run(
        ["git", "-C", source, "ls-files", directory], capture_output=True, text=True, check=True
    ).stdout.splitlines()
    return {file: hashlib.sha256((source / file).read_bytes()).hexdigest()
            for file in sorted(files) if file.endswith(endings)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("name", help="Directory below extensions/")
    parser.add_argument("source", type=Path, help="Clean checkout of the pinned commit")
    parser.add_argument("--duckdb", required=True, help="DuckDB version, such as 2.0.1")
    args = parser.parse_args()

    def git(*command):
        return subprocess.run(["git", "-C", args.source, *command],
                              capture_output=True, text=True, check=True).stdout.strip()

    if git("status", "--porcelain", "--untracked-files=no"):
        raise SystemExit(f"{args.source} has local changes")
    path = Path(__file__).resolve().parents[1] / "extensions" / args.name / "upstream.json"
    previous = json.loads(path.read_text())
    # The source of a submodule is not in the checkout, so its commit is all that is recorded.
    submodules = {name: {"repository": submodule["repository"], "commit": git("rev-parse", f"HEAD:{name}")}
                  for name, submodule in previous.get("submodules", {}).items()}
    path.write_text(json.dumps({
        "repository": previous["repository"],
        "commit": git("rev-parse", "HEAD"),
        "duckdb_version": args.duckdb,
        **({"submodules": submodules} if submodules else {}),
        "sql_tests": hashes(args.source, "test", (".test", ".test_slow")),
        "source_files": hashes(args.source, "src", (".cpp", ".hpp", ".c", ".h")),
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
