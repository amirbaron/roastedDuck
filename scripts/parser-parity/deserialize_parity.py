"""json_deserialize_sql parity: the SQL roastedDuck and C++ DuckDB 2.0.1 print for the same
json_serialize_sql documents.

Usage: deserialize_parity.py RUST_CLI CPP_CLI CPP_JSONL OUT_DIR [--limit N]

CPP_JSONL is the C++ json_serialize_sql output of the corpus statements (one
`{"id": ..., "json": "..."}` object per line, as `compare_exact.py` reads it). The
documents without an error are written to OUT_DIR/documents.jsonl; each engine runs
`json_deserialize_sql` over all of them (`try`, so that one failure does not stop the
others; documents nested deeper than 200 levels are left out, DuckDB's JSON reader stops
at 256 without `try` catching it) and the outputs are compared document by document.
Prints the counts and writes the differences to OUT_DIR/differences.txt.
"""
import argparse
import csv
import json
import os
from pathlib import Path
import subprocess
import sys


def depth(value):
    """The nesting depth of a JSON value."""
    deepest = 0
    stack = [(value, 0)]
    while stack:
        item, level = stack.pop()
        if isinstance(item, dict):
            stack.extend((child, level + 1) for child in item.values())
        elif isinstance(item, list):
            stack.extend((child, level + 1) for child in item)
        else:
            continue
        deepest = max(deepest, level + 1)
    return deepest


def run(cli, documents, out, env):
    sql = (f"COPY (SELECT id, try(json_deserialize_sql(json)) AS sql FROM read_json('{documents}', "
           f"format := 'newline_delimited', columns := {{id: 'BIGINT', json: 'VARCHAR'}}) ORDER BY id) "
           f"TO '{out}' (FORMAT csv, HEADER true);")
    result = subprocess.run([str(cli), '-c', sql], capture_output=True, text=True, env=env)
    if result.returncode != 0:
        raise SystemExit(f'{cli}: {result.stderr.strip()[:500]}')
    with open(out, newline='') as f:
        return {int(row['id']): row['sql'] for row in csv.DictReader(f)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('rust', type=Path)
    parser.add_argument('cpp', type=Path)
    parser.add_argument('cpp_jsonl', type=Path)
    parser.add_argument('out', type=Path)
    parser.add_argument('--limit', type=int, default=0)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    documents = out / 'documents.jsonl'
    count = 0
    too_deep = 0
    with open(documents, 'w') as f:
        for line in open(args.cpp_jsonl):
            row = json.loads(line)
            document = json.loads(row['json'])
            if document.get('error'):
                continue
            # documents deeper than yyjson's limit fail in DuckDB without `try` catching it
            if depth(document) > 200:
                too_deep += 1
                continue
            f.write(json.dumps({'id': row['id'], 'json': row['json']}) + '\n')
            count += 1
            if args.limit and count >= args.limit:
                break
    env = dict(os.environ, DUCKDB_AGENT_MODE='0', TZ='UTC')
    rust = run(args.rust.resolve(), documents, out / 'rust.csv', env)
    cpp = run(args.cpp.resolve(), documents, out / 'cpp.csv', env)
    identical = sum(1 for key in cpp if rust.get(key) == cpp[key])
    with open(out / 'differences.txt', 'w') as f:
        for key in sorted(cpp):
            if rust.get(key) != cpp[key]:
                f.write(f'[{key}]\n  C++  {cpp[key]!r}\n  Rust {rust.get(key)!r}\n')
    print(f'documents: {count} (and {too_deep} nested too deeply to read), identical: {identical} '
          f'({100.0 * identical / max(count, 1):.2f}%), different: {count - identical}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
