"""Cross-engine storage checks between roastedDuck and C++ DuckDB 2.0.1.

Usage: cross_engine_v2.py RUST_CLI CPP_CLI OUT

For every storage version (the default, v1.0.0, v1.5.0, v2.0.0) both engines run the
same script into a fresh database file and checkpoint it. The files are compared byte
for byte (the random database identifier and the main header checksum that covers it
are masked), and each engine reads both files back through the same queries; the
answers must agree. A WAL case writes with checkpoints disabled and lets each engine
replay the other's log. Results go to OUT/report.json; OUT must not exist.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

BLOCK = 4096
# Main header: checksum (8) + magic (4) + version (8) + flags (32) + desc (32) + hash (32)
# + encryption metadata (8), then the database identifier (16).
IDENTIFIER = (8 + 4 + 8 + 32 + 32 + 32 + 8, 16)

SCHEMA = """
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE SEQUENCE seq START 10 INCREMENT 5;
CREATE TABLE t (
    i INTEGER PRIMARY KEY,
    s VARCHAR DEFAULT 'none' CHECK (length(s) < 100),
    d DOUBLE,
    m mood,
    g INTEGER GENERATED ALWAYS AS (i * 2) VIRTUAL,
    n BIGINT DEFAULT nextval('seq')
);
CREATE TABLE u (k INTEGER REFERENCES t(i), v VARCHAR UNIQUE, w DATE NOT NULL);
CREATE INDEX t_s ON t(s);
CREATE VIEW v AS SELECT i, s, g FROM t WHERE i > 1;
CREATE MACRO add_one(x) AS x + 1;
CREATE MACRO tm(x) AS TABLE SELECT * FROM t WHERE i <= x;
INSERT INTO t (i, s, d, m) SELECT r, 'row ' || r, r / 3, (['sad', 'ok', 'happy'])[r % 3 + 1]
    FROM range(1, 3001) r(r);
INSERT INTO u VALUES (1, 'a', DATE '2024-01-02'), (2, 'b', DATE '2025-03-04');
"""

QUERIES = [
    "SELECT count(*), sum(i), sum(g), count(DISTINCT s), min(s), max(s), sum(d)::DECIMAL(18,3), "
    "count(m), sum(n) FROM t",
    "SELECT * FROM u ORDER BY k",
    "SELECT count(*), sum(g) FROM v",
    "SELECT add_one(41)",
    "SELECT count(*) FROM tm(10)",
    "SELECT table_name, column_name, data_type, column_default, is_nullable FROM information_schema.columns "
    "ORDER BY table_name, ordinal_position",
    "SELECT index_name, sql FROM duckdb_indexes() ORDER BY index_name",
    "SELECT constraint_type, constraint_text FROM duckdb_constraints() WHERE table_name IN ('t', 'u') "
    "ORDER BY table_name, constraint_index",
    "SELECT view_name, sql FROM duckdb_views() WHERE NOT internal",
    "SELECT function_name, macro_definition FROM duckdb_functions() WHERE function_type LIKE '%macro' "
    "AND NOT internal ORDER BY 1",
    "SELECT sequence_name, start_value, increment_by FROM duckdb_sequences()",
    "SELECT tags FROM duckdb_databases() WHERE database_name = 'db'",
]

VERSIONS = [None, 'v1.0.0', 'v1.5.0', 'v2.0.0']


def run(cli, sql, cwd, env):
    result = subprocess.run([str(cli), '-csv', '-c', sql], cwd=cwd, env=env, capture_output=True,
                            timeout=300)
    return result.returncode, result.stdout.decode(errors='replace'), result.stderr.decode(errors='replace')


def attach(path, version):
    options = f" (STORAGE_VERSION '{version}')" if version else ''
    return f"ATTACH '{path}' AS db{options}; USE db;"


def masked(data):
    data = bytearray(data)
    data[0:8] = b'\0' * 8
    start, length = IDENTIFIER
    data[start:start + length] = b'\0' * length
    return bytes(data)


def first_difference(a, b):
    for index, (x, y) in enumerate(zip(a, b)):
        if x != y:
            return index
    return None if len(a) == len(b) else min(len(a), len(b))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('rust', type=Path)
    parser.add_argument('cpp', type=Path)
    parser.add_argument('out', type=Path)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    env = os.environ.copy()
    env.update(TZ='UTC', DUCKDB_AGENT_MODE='0')
    engines = {'rust': args.rust.resolve(), 'cpp': args.cpp.resolve()}
    report = {'cases': []}
    for version in VERSIONS:
        label = version or 'default'
        files = {}
        case = {'version': label, 'write': {}, 'read': {}}
        for writer, cli in engines.items():
            path = out / f'{label}-{writer}.db'
            code, stdout, stderr = run(cli, attach(path, version) + SCHEMA + 'CHECKPOINT;', out, env)
            case['write'][writer] = {'exit': code, 'stderr': stderr.strip()}
            files[writer] = path
        rust_bytes, cpp_bytes = (masked(files[w].read_bytes()) if files[w].exists() else b'' for w in engines)
        diff = first_difference(rust_bytes, cpp_bytes)
        case['bytes'] = {
            'sizes': [len(rust_bytes), len(cpp_bytes)],
            'identical': diff is None,
            'first_difference': diff,
            'headers_identical': rust_bytes[:3 * BLOCK] == cpp_bytes[:3 * BLOCK],
        }
        answers = {}
        for reader, cli in engines.items():
            for writer, path in files.items():
                key = f'{reader}<-{writer}'
                sql = f"ATTACH '{path}' AS db (READ_ONLY); USE db;" + ';'.join(QUERIES) + ';'
                code, stdout, stderr = run(cli, sql, out, env)
                answers[key] = (code, stdout, stderr.strip())
                case['read'][key] = {'exit': code, 'stderr': stderr.strip()[:500]}
        for writer in files:
            a, b = answers[f'rust<-{writer}'], answers[f'cpp<-{writer}']
            case['read'][f'agree<-{writer}'] = a == b
            if a != b:
                (out / f'{label}-{writer}-rust.out').write_text(a[1] + a[2])
                (out / f'{label}-{writer}-cpp.out').write_text(b[1] + b[2])
        report['cases'].append(case)
    # WAL replay: write without checkpointing, then the other engine replays the log.
    wal_case = {'version': 'wal', 'read': {}}
    for writer, cli in engines.items():
        path = out / f'wal-{writer}.db'
        script = ('PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = \'1TB\';'
                  + attach(path, None) + SCHEMA + "UPDATE t SET s = 'changed' WHERE i % 7 = 0; DELETE FROM t WHERE i % 11 = 0;")
        code, _, stderr = run(cli, script, out, env)
        wal_case[f'write-{writer}'] = {'exit': code, 'stderr': stderr.strip(), 'wal': Path(str(path) + '.wal').exists()}
        for reader, reader_cli in engines.items():
            copy = out / f'wal-{writer}-for-{reader}.db'
            copy.write_bytes(path.read_bytes())
            Path(str(copy) + '.wal').write_bytes(Path(str(path) + '.wal').read_bytes())
            sql = f"ATTACH '{copy}' AS db; USE db;" + ';'.join(QUERIES[:5]) + ';'
            code, stdout, stderr = run(reader_cli, sql, out, env)
            wal_case['read'][f'{reader}<-{writer}'] = {'exit': code, 'stderr': stderr.strip()[:500], 'out': stdout}
        a, b = (wal_case['read'][f'{r}<-{writer}'] for r in engines)
        wal_case['read'][f'agree<-{writer}'] = (a['exit'], a['out']) == (b['exit'], b['out'])
    report['cases'].append(wal_case)
    (out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')
    for case in report['cases']:
        print(case['version'], json.dumps({k: v for k, v in case.items() if k not in ('version',)})[:2000])
    return 0


if __name__ == '__main__':
    sys.exit(main())
