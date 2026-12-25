"""format_parity.py statements.jsonl workdir: duckdb_format_sql parity with the C++ 2.0.1 CLI.

Every statement of the corpus is formatted by the C++ CLI (`duckdb_format_sql`) and by
roastedDuck's port (the parser crate's `format_dump` example) under a few configurations;
the script prints, per configuration, how many outputs are identical and a few that differ.
Env: DUCKDB_CLI (the C++ 2.0.1 CLI), FORMAT_DUMP (the built `format_dump` example).
"""
import json
import os
import subprocess
import sys

CLI = os.environ.get("DUCKDB_CLI", "/Users/amirbaron/conductor/workspaces/duckdb-rust/montreal/.context/artifacts/duckdb-src/duckdb-2.0.1/build/release/duckdb")
DUMP = os.environ["FORMAT_DUMP"]
CONFIGS = [
    ("default", 4, 100, "upper"),
    ("multiline", 4, 0, "upper"),
    ("narrow", 2, 20, "lower"),
    ("preserve", 3, 60, "preserve"),
]


def cpp(statements, out, indent, threshold, case):
    sql_map = f"MAP {{'indent_size': '{indent}', 'inline_threshold': '{threshold}', 'keyword_case': '{case}'}}"
    load = (f"CREATE TEMP TABLE input AS SELECT * FROM read_json('{statements}', format = 'newline_delimited', "
            "columns = {id: 'UBIGINT', sql: 'VARCHAR'})")
    write = (f"COPY (SELECT id, duckdb_format_sql(sql, {sql_map}) AS out FROM input ORDER BY id) "
             f"TO '{out}' (FORMAT json)")
    subprocess.run([CLI, "-no-agent", ":memory:", "-c", load, "-c", write], check=True,
                   capture_output=True, cwd=os.path.dirname(out))


def main():
    statements, work = sys.argv[1], sys.argv[2]
    os.makedirs(work, exist_ok=True)
    sources = {}
    for line in open(statements):
        row = json.loads(line)
        sources[row["id"]] = row["sql"]
    for name, indent, threshold, case in CONFIGS:
        cpp_out = os.path.join(work, f"cpp-{name}.jsonl")
        rust_out = os.path.join(work, f"rust-{name}.jsonl")
        if not os.path.exists(cpp_out):
            cpp(statements, cpp_out, indent, threshold, case)
        subprocess.run([DUMP, statements, rust_out, str(indent), str(threshold), case], check=True)
        expected = {r["id"]: r["out"] for r in map(json.loads, open(cpp_out))}
        actual = {r["id"]: r["out"] for r in map(json.loads, open(rust_out))}
        same = sum(1 for i in expected if actual.get(i) == expected[i])
        diffs = [i for i in expected if actual.get(i) != expected[i]]
        print(f"{name}: {same}/{len(expected)} identical")
        for i in diffs[:3]:
            print("  id", i, json.dumps(sources[i][:300]))
            print("    cpp ", json.dumps(expected[i][:400]))
            print("    rust", json.dumps((actual.get(i) or "")[:400]))


main()
