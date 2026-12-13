"""cpp_serialize.py statements.jsonl out.jsonl: json_serialize_sql of every statement with the C++ 2.0.1 CLI.

Batches of statements go through `read_json` + `json_serialize_sql` like tools/corpus's oracle
(default variant only). A batch whose CLI run fails is split until the failing statement is isolated.
"""
import json
import os
import subprocess
import sys
import tempfile

CLI = os.environ.get("DUCKDB_CLI", "/Users/amirbaron/conductor/workspaces/duckdb-rust/montreal/.context/artifacts/duckdb-src/duckdb-2.0.1/build/release/duckdb")
WORK = tempfile.mkdtemp(prefix="m2-cpp-serialize-")


def run_batch(batch):
    inp = os.path.join(WORK, "in.jsonl")
    out = os.path.join(WORK, "out.jsonl")
    with open(inp, "w") as f:
        for row in batch:
            f.write(json.dumps({"id": row["id"], "sql": row["sql"]}) + "\n")
    load = (f"CREATE TEMP TABLE input AS SELECT * FROM read_json('{inp}', format = 'newline_delimited', "
            "columns = {id: 'UBIGINT', sql: 'VARCHAR'})")
    write = (f"COPY (SELECT id, json_serialize_sql(sql)::VARCHAR AS json FROM input ORDER BY id) "
             f"TO '{out}' (FORMAT json)")
    try:
        proc = subprocess.run([CLI, "-no-agent", ":memory:", "-c", load, "-c", write],
                              capture_output=True, timeout=600, cwd=WORK)
    except subprocess.TimeoutExpired:
        return None
    if proc.returncode != 0 or not os.path.exists(out):
        return None
    rows = [json.loads(line) for line in open(out) if line.strip()]
    os.remove(out)
    return rows


def resilient(batch):
    rows = run_batch(batch)
    if rows is not None:
        return rows
    if len(batch) == 1:
        return []
    mid = len(batch) // 2
    return resilient(batch[:mid]) + resilient(batch[mid:])


def main():
    statements = [json.loads(line) for line in open(sys.argv[1])]
    limit = int(os.environ.get("LIMIT", "0"))
    if limit:
        statements = statements[:limit]
    with open(sys.argv[2], "w") as out:
        for start in range(0, len(statements), 2000):
            for row in resilient(statements[start:start + 2000]):
                out.write(json.dumps(row) + "\n")
            out.flush()
            print(f"{start + 2000}/{len(statements)}", flush=True)


main()
