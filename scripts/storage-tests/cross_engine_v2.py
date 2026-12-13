"""Cross-engine storage checks between roastedDuck and C++ DuckDB 2.0.1.

Usage: cross_engine_v2.py RUST_CLI CPP_CLI OUT

For every storage version (the default, v1.0.0, v1.5.0, v2.0.0) both engines run the
same script into a fresh database file and checkpoint it. The files are compared byte
for byte (the random database identifier and the main header checksum that covers it
are masked), and each engine reads both files back through the same queries; the
answers must agree. A WAL case writes with checkpoints disabled and lets each engine
replay the other's log. The plain cases repeat both checks at v1.5.0 and v2.0.0 for a
schema without stored expressions, with DML, catalog changes and ALTERs in the WAL.
Results go to OUT/report.json; OUT must not exist.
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

# A schema without stored expressions (no defaults, checks, generated columns, views or
# macros), which roastedDuck reads in every format while the 2.0 parse tree is pending.
PLAIN_SCHEMA = """
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE SEQUENCE seq START 10 INCREMENT 5;
CREATE SCHEMA s;
CREATE TABLE t (i INTEGER PRIMARY KEY, n INTEGER NOT NULL, m mood, l INTEGER[], iv INTERVAL, v VARCHAR UNIQUE);
CREATE INDEX t_n ON t(n);
CREATE TABLE a (i INTEGER, d INTEGER, n INTEGER NOT NULL, iv INTERVAL);
CREATE TABLE s.b (x INTEGER);
INSERT INTO t SELECT r, r % 5, (['sad', 'ok', 'happy'])[r % 3 + 1], [r, r + 1], to_days(r), 'v' || r
    FROM range(1, 2001) r(r);
INSERT INTO a VALUES (1, 2, 3, INTERVAL 1 DAY), (4, 5, 6, NULL);
SELECT nextval('seq');
"""

# Changes left in the WAL on top of a checkpointed PLAIN_SCHEMA: DML, catalog entries
# created and dropped, and every expression-free ALTER.
PLAIN_WAL_CHANGES = """
UPDATE t SET n = -n WHERE i % 7 = 0;
DELETE FROM t WHERE i % 11 = 0;
INSERT INTO t VALUES (5000, 1, 'ok', [], INTERVAL 1 HOUR, 'x');
SELECT nextval('seq');
CREATE INDEX t_m ON t(m);
ALTER TABLE a ADD COLUMN j INTEGER;
ALTER TABLE a RENAME COLUMN d TO k;
ALTER TABLE a DROP COLUMN iv;
ALTER TABLE a ALTER COLUMN k SET NOT NULL;
ALTER TABLE a ALTER COLUMN n DROP NOT NULL;
ALTER TABLE a RENAME TO a2;
ALTER TABLE s.b RENAME TO b2;
COMMENT ON TABLE a2 IS 'table comment';
COMMENT ON COLUMN a2.k IS 'column comment';
CREATE SCHEMA s2;
CREATE TABLE s2.c (y VARCHAR);
DROP SCHEMA s2 CASCADE;
CREATE TYPE color AS ENUM ('red');
DROP TYPE color;
"""

PLAIN_QUERIES = [
    "SELECT count(*), sum(i), sum(n), count(DISTINCT m), sum(len(l)), max(iv), count(DISTINCT v) FROM t",
    "SELECT i, n, m FROM t WHERE i IN (7, 11, 14, 5000) ORDER BY i",
    "SELECT * FROM a2 ORDER BY ALL",
    "SELECT schema_name, table_name, comment FROM duckdb_tables() WHERE database_name = 'db' ORDER BY ALL",
    "SELECT table_name, column_name, column_index, data_type, is_nullable, comment FROM duckdb_columns() "
    "WHERE database_name = 'db' ORDER BY ALL",
    "SELECT index_name, table_name FROM duckdb_indexes() WHERE database_name = 'db' ORDER BY ALL",
    "SELECT schema_name FROM duckdb_schemas() WHERE database_name = 'db' ORDER BY ALL",
    "SELECT enum_range(NULL::mood) AS moods",
    "SELECT nextval('seq')",
]

# Before the WAL changes the renamed tables do not exist yet.
PLAIN_CHECKPOINT_QUERIES = [q.replace('a2', 'a') for q in PLAIN_QUERIES]

PLAIN_VERSIONS = ['v1.5.0', 'v2.0.0']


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


def copy_database(path, copy):
    for suffix in ('', '.wal'):
        source, target = Path(f'{path}{suffix}'), Path(f'{copy}{suffix}')
        if target.exists():
            target.unlink()
        if source.exists():
            target.write_bytes(source.read_bytes())


def plain_cases(engines, out, env):
    """PLAIN_SCHEMA per version: the checkpointed files byte for byte and read by both
    engines, then PLAIN_WAL_CHANGES left in the WAL and replayed by both engines."""
    cases = []
    for version in PLAIN_VERSIONS:
        case = {'version': f'plain-{version}', 'write': {}, 'read': {}}
        files = {}
        for writer, cli in engines.items():
            path = out / f'plain-{version}-{writer}.db'
            checkpointed = out / f'plain-{version}-{writer}-checkpointed.db'
            code, _, stderr = run(cli, attach(checkpointed, version) + PLAIN_SCHEMA + 'CHECKPOINT;', out, env)
            case['write'][f'{writer}-checkpoint'] = {'exit': code, 'stderr': stderr.strip()[:500]}
            copy_database(checkpointed, path)
            script = ("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB';"
                      + attach(path, None) + PLAIN_WAL_CHANGES)
            code, _, stderr = run(cli, script, out, env)
            case['write'][f'{writer}-wal'] = {
                'exit': code, 'stderr': stderr.strip()[:500], 'wal': Path(f'{path}.wal').exists()}
            files[writer] = (checkpointed, path)
        rust_bytes, cpp_bytes = (masked(files[w][0].read_bytes()) for w in engines)
        diff = first_difference(rust_bytes, cpp_bytes)
        case['bytes'] = {
            'sizes': [len(rust_bytes), len(cpp_bytes)],
            'identical': diff is None,
            'first_difference': diff,
            'headers_identical': rust_bytes[:3 * BLOCK] == cpp_bytes[:3 * BLOCK],
        }
        for stage, queries, index in (('checkpoint', PLAIN_CHECKPOINT_QUERIES, 0), ('wal', PLAIN_QUERIES, 1)):
            for writer in engines:
                answers = {}
                for reader, cli in engines.items():
                    copy = out / f'plain-{version}-{stage}-{writer}-for-{reader}.db'
                    copy_database(files[writer][index], copy)
                    sql = f"ATTACH '{copy}' AS db; USE db;" + ';'.join(queries) + ';'
                    code, stdout, stderr = run(cli, sql, out, env)
                    answers[reader] = (code, stdout)
                    case['read'][f'{stage}:{reader}<-{writer}'] = {'exit': code, 'stderr': stderr.strip()[:500]}
                agree = answers['rust'] == answers['cpp']
                case['read'][f'{stage}:agree<-{writer}'] = agree
                if not agree:
                    for reader, (_, stdout) in answers.items():
                        (out / f'plain-{version}-{stage}-{writer}-{reader}.out').write_text(stdout)
                else:
                    (out / f'plain-{version}-{stage}-{writer}.out').write_text(answers['cpp'][1])
        cases.append(case)
    return cases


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
    report['cases'].extend(plain_cases(engines, out, env))
    (out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')
    for case in report['cases']:
        print(case['version'], json.dumps({k: v for k, v in case.items() if k not in ('version',)})[:2000])
    return 0


if __name__ == '__main__':
    sys.exit(main())
