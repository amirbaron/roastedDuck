"""Cross-engine storage checks between roastedDuck and C++ DuckDB 2.0.1.

Usage: cross_engine_v2.py RUST_CLI CPP_CLI OUT [--entries-tool TOOL]
       [--cases expression,plain,gap,nested,sequence,statistics]

For every storage version (the default, v2.0.0, v1.5.0, v1.0.0) both engines run the
same script, a schema whose catalog stores expressions (views, macros, table macros,
defaults, CHECKs, generated columns, indexes on expressions, enums in expressions),
into a fresh database file and checkpoint it. The files are compared byte for byte (the
random database identifier and the main header checksum that covers it are masked),
and each engine reads both files back through the same queries; the answers must
agree. With `--entries-tool` (the `catalog_stream_entries` example of
roastedduck-catalog) the catalog metadata of the two files is also compared entry by
entry (`catalog_stream.py`, report in OUT/<version>-catalog.txt). The same script then
runs with checkpoints disabled and each engine replays the other's WAL. The plain cases
repeat both checks at v1.5.0 and v2.0.0 for a schema without stored expressions, with
DML, catalog changes and ALTERs in the WAL. The row-id gap cases (`gap_cases`) delete a
whole leading row group of a table with and without an index and checkpoint it, at the
default storage version (v2.0.0 keeps the gap) and at v1.5.0 (row ids are made dense):
the files are compared byte for byte and read by both engines, each engine appends to
and checkpoints each engine's file (the writes C++ must read back), and each engine
replays the other's WAL of deletes and updates by row id. The nested-schema cases
(`nested_cases`) leave C++ 2.0.1 WAL entries of nested schemas (`CREATE SCHEMA a.b`,
entries in it, sequence values, drops); roastedDuck has no nested schemas yet, so its
replay must refuse them with the nested-schema error and leave the files as they were,
instead of replaying them into top-level schemas. The sequence cases (`sequence_cases`)
have C++ write sequences at v1.5.0, which does not store the value `currval` returns: each
engine reads them, upgrades the file to v2.0.0 and C++ reads both upgrades; a cycled
sequence whose last value cannot be derived must stay without one. The statistics cases
(`statistics_cases`) have both engines write string and INTERVAL columns at v2.0.0 (packed
string statistics with 12-byte bounds and minimum and total lengths, INTERVAL min/max) and
v1.5.0 (8-byte bounds, no INTERVAL statistics): C++ must read the same segment and column
statistics from both files. Each engine then changes and checkpoints a copy of the C++ file,
and C++ must read the same statistics from both, so that a roastedDuck checkpoint keeps what
C++ wrote; both engines answer the same filtered queries over all files. Results go to
OUT/report.json; OUT must not exist. File names have the same length for both engines, so that the query locations
stored in the catalog (offsets in the script, which starts with the file's path) agree.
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

SCHEMA = r"""
SET lambda_syntax = 'ENABLE_SINGLE_ARROW';
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE SEQUENCE seq START 10 INCREMENT 5;
CREATE TABLE t (
    i INTEGER PRIMARY KEY,
    s VARCHAR DEFAULT 'none' CHECK (length(s) < 100),
    d DOUBLE,
    m mood DEFAULT 'ok'::mood CHECK (m <> 'sad'::mood OR i > 0),
    g INTEGER GENERATED ALWAYS AS (i * 2) VIRTUAL,
    n BIGINT DEFAULT nextval('seq'),
    l INTEGER[] DEFAULT [1, 2, 3],
    dc DECIMAL(18, 3) DEFAULT 1_000.5,
    h DOUBLE DEFAULT 1e3,
    b BLOB DEFAULT '\xFF'::BLOB,
    ts TIMESTAMP DEFAULT TIMESTAMP '2024-01-02 03:04:05',
    iv INTERVAL DEFAULT INTERVAL 2 DAY,
    gs VARCHAR GENERATED ALWAYS AS (upper(s) || '!') VIRTUAL
);
CREATE TABLE u (k INTEGER REFERENCES t(i), v VARCHAR UNIQUE, w DATE NOT NULL);
CREATE INDEX t_s ON t(s);
CREATE INDEX t_expr ON t((i + 1), lower(s));
CREATE VIEW v AS SELECT i, s, g FROM t WHERE i > 1;
CREATE VIEW v2 AS SELECT m::VARCHAR AS mv, m = 'happy'::mood AS happy,
    CASE WHEN i % 2 = 0 THEN 'even' ELSE 'odd' END AS parity, list_transform(l, x -> x + 1) AS l2,
    l[1:2] AS sl, l[:] AS sl2, row_number() OVER (PARTITION BY m ORDER BY i DESC) AS rn,
    lag(i, 2, 0) OVER (ORDER BY i) AS lg, i IN (1, 2, 3) AS inl, s LIKE 'row%' AS lk, i BETWEEN 2 AND 5 AS bt,
    {'a': i, 'b': s} AS st, TRY_CAST(s AS INTEGER) AS tc, COALESCE(d, 0) AS co,
    EXISTS (SELECT 1 FROM u WHERE u.k = t.i) AS ex, (SELECT max(k) FROM u) AS sq, 1_000 AS lit, 1e3 AS sci,
    x'FF' AS hx, -i AS neg, NOT (i > 2) AS nt, i::DECIMAL(10, 2) AS dec2, [i, i + 1][2] AS idx FROM t;
CREATE VIEW v3 AS WITH c AS (SELECT i FROM t)
    SELECT count(*) FILTER (WHERE c.i > 2) AS cnt, string_agg(DISTINCT s ORDER BY s) AS agg
    FROM c JOIN t USING (i) GROUP BY ALL;
CREATE VIEW v4 AS SELECT * EXCLUDE (d) FROM t WHERE i < 5 UNION ALL SELECT * EXCLUDE (d) FROM t WHERE i > 2990
    ORDER BY i LIMIT 10 OFFSET 1;
CREATE MACRO add_one(x) AS x + 1;
{typed_macro}
CREATE MACRO tm(x) AS TABLE SELECT * FROM t WHERE i <= x;
CREATE MACRO lam(l) AS list_reduce(l, lambda a, b: a + b);
INSERT INTO t (i, s, d, m) SELECT r, 'row ' || r, r / 3, (['sad', 'ok', 'happy'])[r % 3 + 1]::mood
    FROM range(1, 3001) r(r);
INSERT INTO u VALUES (1, 'a', DATE '2024-01-02'), (2, 'b', DATE '2025-03-04');
"""

# Typed macro parameters need storage version v1.4.0 (both engines refuse them before).
TYPED_MACRO = "CREATE MACRO typed(a INTEGER, b := 5) AS a + b;"

# Changes left in the WAL on top of SCHEMA (with checkpoints disabled).
WAL_CHANGES = "UPDATE t SET s = 'changed' WHERE i % 7 = 0; DELETE FROM t WHERE i % 11 = 0;"

QUERIES = [
    "SELECT count(*), sum(i), sum(g), count(DISTINCT s), min(s), max(s), sum(d)::DECIMAL(18,3), "
    "count(m), sum(n), sum(len(l)), sum(dc), sum(h), count(b), max(ts), max(iv), max(gs) FROM t",
    "SELECT * FROM u ORDER BY k",
    "SELECT count(*), sum(g) FROM v",
    "SELECT cnt, length(agg) FROM v3",
    "SELECT i, s, gs FROM v4",
    "SELECT add_one(41), lam([1, 2, 3])",
    "SELECT count(*) FROM tm(10)",
    "SELECT table_name, column_name, data_type, column_default, is_nullable FROM information_schema.columns "
    "ORDER BY table_name, ordinal_position",
    "SELECT index_name, sql, expressions FROM duckdb_indexes() ORDER BY index_name",
    "SELECT constraint_type, constraint_text FROM duckdb_constraints() WHERE table_name IN ('t', 'u') "
    "ORDER BY table_name, constraint_index",
    "SELECT view_name, sql FROM duckdb_views() WHERE NOT internal ORDER BY view_name",
    "SELECT function_name, macro_definition, parameters, parameter_types FROM duckdb_functions() "
    "WHERE function_type LIKE '%macro' AND NOT internal ORDER BY 1",
    "SELECT sequence_name, start_value, increment_by FROM duckdb_sequences()",
    "SELECT tags FROM duckdb_databases() WHERE database_name = 'db'",
    # last: v2's arrow lambda binds when it was stored before v2.0.0 (with a deprecation
    # warning) and is a binder error from v2.0.0 on, which ends the script
    "SELECT count(*), sum(rn), sum(lg), count(*) FILTER (WHERE happy), count(*) FILTER (WHERE ex) FROM v2",
    "SELECT * FROM v2 ORDER BY neg LIMIT 5",
]

VERSIONS = [None, 'v2.0.0', 'v1.5.0', 'v1.0.0']

# A schema without stored expressions (no defaults, checks, generated columns, views or
# macros).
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

# Row-id gaps (DuckDB 2.0.1 `RowGroupCollection::InitializeVacuumState`): a checkpoint
# drops a fully deleted row group, and from v2.0.0 on the rows after it keep their row ids.
GAP_TABLES = {
    'indexed': 'CREATE TABLE t (i INTEGER PRIMARY KEY, j INTEGER);',
    'plain': 'CREATE TABLE t (i INTEGER, j INTEGER);',
}
GAP_FILL = ("INSERT INTO t SELECT range, range * 10 FROM range(300000); CHECKPOINT; "
            "DELETE FROM t WHERE i < 122880; CHECKPOINT;")
# Appended to a gap file and checkpointed again (the write C++ must read back).
GAP_APPEND = "INSERT INTO t VALUES (1, 10), (2, 20); CHECKPOINT;"
# Left in the WAL of a gap file: deletes and updates address rows by row id.
GAP_WAL_CHANGES = ("DELETE FROM t WHERE i = 130000; UPDATE t SET j = -1 WHERE i = 140000; "
                   "INSERT INTO t VALUES (3, 30);")
GAP_QUERIES = [
    "SELECT count(*), min(rowid), max(rowid), sum(i), sum(j) FROM t",
    "SELECT rowid, i, j FROM t WHERE i IN (1, 2, 3, 122879, 122880, 130000, 140000, 200000, 252880, 262880, "
    "299999) ORDER BY i",
    "SELECT rowid, i, j FROM t WHERE rowid IN (0, 1, 122879, 122880, 200000, 299999, 300000, 300001) ORDER BY rowid",
    "SELECT count(*) FROM t WHERE i < 122880",
    "SELECT count(DISTINCT row_group_id) FROM pragma_storage_info('t')",
]
GAP_VERSIONS = [None, 'v1.5.0']
# The row group layout C++ reads from a file: which rows each row group holds.
GAP_LAYOUT = ("SELECT row_group_id, column_name, segment_id, start, count, segment_type FROM pragma_storage_info('t') "
              "ORDER BY ALL")

# WAL entries of nested schemas (C++ 2.0.1), one script per kind of entry.
NESTED_WALS = {
    'create-schema': "CREATE SCHEMA a; CREATE SCHEMA a.b;",
    'schema-created-and-dropped': "CREATE SCHEMA a; CREATE SCHEMA a.b; DROP SCHEMA a.b;",
    'entries': "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE TABLE a.b.t (i INTEGER); INSERT INTO a.b.t VALUES (1); "
               "CREATE SEQUENCE a.b.s; SELECT nextval('a.b.s'); DROP TABLE a.b.t;",
    # A checkpointed nested schema fails when the checkpoint is loaded, before the WAL.
    'checkpointed-schema': "CREATE SCHEMA a; CREATE SCHEMA a.b; CHECKPOINT; CREATE TABLE a.b.t (i INTEGER);",
}
NESTED_ERROR = 'Nested schemas are not supported yet'

# Sequences written at v1.5.0 (no `last_value`): a cycled one whose counter wrapped, one
# whose last value is the counter minus the increment, and one never used.
SEQUENCE_SCHEMA = ("CREATE SEQUENCE cyc START 1 MAXVALUE 2 CYCLE; SELECT nextval('cyc'), nextval('cyc'); "
                   "CREATE SEQUENCE plain START 10 INCREMENT 5; SELECT nextval('plain'), nextval('plain'); "
                   "CREATE SEQUENCE unused;")
SEQUENCE_QUERIES = [
    "SELECT sequence_name, start_value, last_value FROM duckdb_sequences() WHERE database_name = 'db' ORDER BY 1",
    "SELECT currval('cyc')",
    "SELECT currval('plain')",
    "SELECT currval('unused')",
    "SELECT nextval('cyc'), nextval('plain'), nextval('unused')",
]

# String columns of every kind (short, 9 to 12 bytes, truncated, empty, non-ASCII,
# dictionary-compressible with NULLs, BLOB) and INTERVAL columns, with a table of NULLs only.
STATS_SCHEMA = (
    "CREATE TABLE t AS SELECT i, (i || ' days')::INTERVAL iv, "
    "CASE WHEN i % 10 = 0 THEN NULL ELSE to_months(i % 7) + to_microseconds(i) END iv2, "
    "'prefix_' || i s, "
    "CASE WHEN i % 3 = 0 THEN '' WHEN i % 3 = 1 THEN 'abcdefghijkl' || i ELSE 'ü' || i END u, "
    "repeat('x', i % 20) || i r, ('blob' || i)::BLOB b, "
    "CASE WHEN i % 5 = 0 THEN NULL ELSE 'cat' || (i % 4) END d FROM range(5000) t(i); "
    "CREATE TABLE e (s VARCHAR, iv INTERVAL); INSERT INTO e VALUES (NULL, NULL);"
)
STATS_CHANGES = (
    "UPDATE t SET s = s || 'abcdefghijkl', iv = iv + INTERVAL 1 MONTH WHERE i < 10; DELETE FROM t WHERE i > 4990; "
    "INSERT INTO t SELECT i, to_days(-i), NULL, 'zz' || i, 'ü', '', NULL, 'cat9' FROM range(5000, 5100) t(i);"
)
STATS_INFO = [
    "SELECT row_group_id, column_name, segment_id, segment_type, stats FROM pragma_storage_info('t') ORDER BY ALL",
    "SELECT row_group_id, column_name, segment_id, segment_type, stats FROM pragma_storage_info('e') ORDER BY ALL",
    # Table statistics; the distinct counts are estimates from samples.
    "SELECT regexp_replace(stats(iv) || stats(iv2) || stats(s) || stats(u) || stats(r) || stats(b) || stats(d), "
    "'''approx_unique'': [0-9]+, ', '', 'g') FROM t LIMIT 1",
    "SELECT regexp_replace(stats(s) || stats(iv), '''approx_unique'': [0-9]+, ', '', 'g') FROM e LIMIT 1",
]
STATS_QUERIES = [
    "SELECT min(s), max(s), min(u), max(u), min(r), max(r), min(iv), max(iv), min(iv2), max(iv2) FROM t",
    "SELECT count(*) FROM t WHERE s = 'prefix_42' OR s > 'prefix_9' OR r < 'x1' OR u = 'abcdefghijkl1'",
    "SELECT count(*) FROM t WHERE iv BETWEEN INTERVAL 10 DAYS AND INTERVAL 20 DAYS OR iv2 > INTERVAL 6 MONTHS",
    "SELECT count(*), count(s), count(iv) FROM e WHERE s IS NULL AND iv IS NULL",
]
STATS_VERSIONS = ['v2.0.0', 'v1.5.0']

# Same-length file name tags of the two engines.
TAGS = {'rust': 'R', 'cpp': 'C'}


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


def compare_bytes(rust_path, cpp_path):
    rust_bytes, cpp_bytes = (masked(p.read_bytes()) if p.exists() else b'' for p in (rust_path, cpp_path))
    diff = first_difference(rust_bytes, cpp_bytes)
    return {
        'sizes': [len(rust_bytes), len(cpp_bytes)],
        'identical': diff is None,
        'first_difference': diff,
        'headers_identical': rust_bytes[:3 * BLOCK] == cpp_bytes[:3 * BLOCK],
    }


def compare_catalogs(tool, version, rust_path, cpp_path, report_path):
    """catalog_stream.py on the two files; returns its summary line and exit status."""
    script = Path(__file__).with_name('catalog_stream.py')
    result = subprocess.run([sys.executable, str(script), str(tool), version or 'v2.0.0', str(rust_path),
                             str(cpp_path)], capture_output=True, text=True)
    report_path.write_text(result.stdout + result.stderr)
    lines = [line for line in result.stdout.splitlines() if line.startswith('entry')]
    return {
        'identical': result.returncode == 0,
        'summary': (result.stdout.splitlines() or [result.stderr.strip()])[0],
        'differing_entries': [line for line in lines if 'identical' not in line],
    }


def expression_cases(engines, out, env, entries_tool):
    """SCHEMA per version: checkpointed files compared and read by both engines, then the
    same schema left in the WAL and replayed by both engines."""
    cases = []
    for version in VERSIONS:
        label = version or 'default'
        case = {'version': label, 'write': {}, 'read': {}}
        files = {}
        for writer, cli in engines.items():
            path = out / f'{label}-{TAGS[writer]}.db'
            code, _, stderr = run(cli, attach(path, version) + schema_for(version) + 'CHECKPOINT;', out, env)
            case['write'][writer] = {'exit': code, 'stderr': stderr.strip()[:500]}
            files[writer] = path
        case['bytes'] = compare_bytes(files['rust'], files['cpp'])
        if entries_tool:
            case['catalog'] = compare_catalogs(entries_tool, version, files['rust'], files['cpp'],
                                               out / f'{label}-catalog.txt')
        read_back(engines, out, env, case, label, files, readonly=True)
        # The same schema left in the WAL: every engine replays every engine's log.
        wal_files = {}
        for writer, cli in engines.items():
            path = out / f'{label}-wal-{TAGS[writer]}.db'
            script = ("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB';"
                      + attach(path, version) + schema_for(version) + WAL_CHANGES)
            code, _, stderr = run(cli, script, out, env)
            case['write'][f'{writer}-wal'] = {'exit': code, 'stderr': stderr.strip()[:500],
                                              'wal': Path(f'{path}.wal').exists()}
            wal_files[writer] = path
        read_back(engines, out, env, case, f'{label}-wal', wal_files, readonly=False)
        cases.append(case)
    return cases


def read_back(engines, out, env, case, label, files, readonly):
    """Each engine reads each engine's file (a copy of it, WAL included) through QUERIES."""
    answers = {}
    for writer, path in files.items():
        for reader, cli in engines.items():
            copy = out / f'{label}-{TAGS[writer]}-for-{TAGS[reader]}.db'
            copy_database(path, copy)
            options = ' (READ_ONLY)' if readonly else ''
            sql = f"ATTACH '{copy}' AS db{options}; USE db;" + ';'.join(QUERIES) + ';'
            code, stdout, stderr = run(cli, sql, out, env)
            answers[(reader, writer)] = (code, stdout, stderr.strip())
            case['read'][f'{label}:{reader}<-{writer}'] = {'exit': code, 'stderr': stderr.strip()[:500]}
    for writer in files:
        a, b = answers[('rust', writer)], answers[('cpp', writer)]
        agree = a[:2] == b[:2]
        case['read'][f'{label}:agree<-{writer}'] = agree
        if agree:
            (out / f'{label}-{TAGS[writer]}.out').write_text(a[1])
        else:
            (out / f'{label}-{TAGS[writer]}-read-by-R.out').write_text(a[1] + a[2])
            (out / f'{label}-{TAGS[writer]}-read-by-C.out').write_text(b[1] + b[2])


def schema_for(version):
    typed = '' if version == 'v1.0.0' else TYPED_MACRO
    return SCHEMA.replace('{typed_macro}', typed)


def plain_cases(engines, out, env):
    """PLAIN_SCHEMA per version: the checkpointed files byte for byte and read by both
    engines, then PLAIN_WAL_CHANGES left in the WAL and replayed by both engines."""
    cases = []
    for version in PLAIN_VERSIONS:
        case = {'version': f'plain-{version}', 'write': {}, 'read': {}}
        files = {}
        for writer, cli in engines.items():
            path = out / f'plain-{version}-{TAGS[writer]}.db'
            checkpointed = out / f'plain-{version}-{TAGS[writer]}-checkpointed.db'
            code, _, stderr = run(cli, attach(checkpointed, version) + PLAIN_SCHEMA + 'CHECKPOINT;', out, env)
            case['write'][f'{writer}-checkpoint'] = {'exit': code, 'stderr': stderr.strip()[:500]}
            copy_database(checkpointed, path)
            script = ("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB';"
                      + attach(path, None) + PLAIN_WAL_CHANGES)
            code, _, stderr = run(cli, script, out, env)
            case['write'][f'{writer}-wal'] = {
                'exit': code, 'stderr': stderr.strip()[:500], 'wal': Path(f'{path}.wal').exists()}
            files[writer] = (checkpointed, path)
        case['bytes'] = compare_bytes(files['rust'][0], files['cpp'][0])
        for stage, queries, index in (('checkpoint', PLAIN_CHECKPOINT_QUERIES, 0), ('wal', PLAIN_QUERIES, 1)):
            for writer in engines:
                answers = {}
                for reader, cli in engines.items():
                    copy = out / f'plain-{version}-{stage}-{TAGS[writer]}-for-{TAGS[reader]}.db'
                    copy_database(files[writer][index], copy)
                    sql = f"ATTACH '{copy}' AS db; USE db;" + ';'.join(queries) + ';'
                    code, stdout, stderr = run(cli, sql, out, env)
                    answers[reader] = (code, stdout)
                    case['read'][f'{stage}:{reader}<-{writer}'] = {'exit': code, 'stderr': stderr.strip()[:500]}
                agree = answers['rust'] == answers['cpp']
                case['read'][f'{stage}:agree<-{writer}'] = agree
                if not agree:
                    for reader, (_, stdout) in answers.items():
                        (out / f'plain-{version}-{stage}-{TAGS[writer]}-read-by-{TAGS[reader]}.out').write_text(stdout)
                else:
                    (out / f'plain-{version}-{stage}-{TAGS[writer]}.out').write_text(answers['cpp'][1])
        cases.append(case)
    return cases


def gap_cases(engines, out, env):
    """Row-id gaps per table kind and storage version: the checkpointed files byte for byte
    and read by both engines, appends checkpointed by each engine into each engine's file,
    and each engine's WAL of deletes and updates by row id replayed by each engine."""
    cases = []
    for kind, table in GAP_TABLES.items():
        for version in GAP_VERSIONS:
            label = f"gap-{kind}-{version or 'default'}"
            case = {'version': label, 'write': {}, 'read': {}}
            files = {}
            for writer, cli in engines.items():
                path = out / f'{label}-{TAGS[writer]}.db'
                code, _, stderr = run(cli, attach(path, version) + table + GAP_FILL, out, env)
                case['write'][writer] = {'exit': code, 'stderr': stderr.strip()[:500]}
                files[writer] = path
            case['bytes'] = compare_bytes(files['rust'], files['cpp'])
            case['layout'] = compare_layout(engines['cpp'], out, env, files['rust'], files['cpp'])
            gap_read(engines, out, env, case, label, files)
            # Each engine appends to each engine's file and checkpoints it.
            appended = {}
            for writer in engines:
                for appender, cli in engines.items():
                    path = out / f'{label}-{TAGS[writer]}-app-{TAGS[appender]}.db'
                    copy_database(files[writer], path)
                    code, _, stderr = run(cli, f"ATTACH '{path}' AS db; USE db;" + GAP_APPEND, out, env)
                    case['write'][f'append:{appender}->{writer}'] = {'exit': code, 'stderr': stderr.strip()[:500]}
                    appended[f'{TAGS[writer]}-app-{TAGS[appender]}'] = path
            # The engines write the same bytes when they append to the same file.
            for writer in engines:
                case[f'append-bytes-{TAGS[writer]}'] = compare_bytes(
                    appended[f'{TAGS[writer]}-app-R'], appended[f'{TAGS[writer]}-app-C'])
                case[f'append-layout-{TAGS[writer]}'] = compare_layout(
                    engines['cpp'], out, env, appended[f'{TAGS[writer]}-app-R'], appended[f'{TAGS[writer]}-app-C'])
            gap_read(engines, out, env, case, f'{label}-append', appended)
            # Deletes and updates by row id in each engine's WAL.
            wal_files = {}
            for writer, cli in engines.items():
                path = out / f'{label}-wal-{TAGS[writer]}.db'
                copy_database(files[writer], path)
                script = ("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB';"
                          f"ATTACH '{path}' AS db; USE db;" + GAP_WAL_CHANGES)
                code, _, stderr = run(cli, script, out, env)
                case['write'][f'{writer}-wal'] = {'exit': code, 'stderr': stderr.strip()[:500],
                                                  'wal': Path(f'{path}.wal').exists()}
                wal_files[TAGS[writer]] = path
            gap_read(engines, out, env, case, f'{label}-wal', wal_files)
            cases.append(case)
    return cases


def compare_layout(cpp, out, env, rust_path, cpp_path):
    """Whether C++ reads the same row group layout (row ids per row group, segments) from
    the file roastedDuck wrote as from the one C++ wrote."""
    layouts = []
    for path in (rust_path, cpp_path):
        copy = out / f'{path.name}-layout.db'
        copy_database(path, copy)
        code, stdout, stderr = run(cpp, f"ATTACH '{copy}' AS db (READ_ONLY); USE db; {GAP_LAYOUT};", out, env)
        layouts.append((code, stdout, stderr.strip()))
    if layouts[0] != layouts[1]:
        (out / f'{rust_path.name}-layout.out').write_text(layouts[0][1] + layouts[0][2])
        (out / f'{cpp_path.name}-layout.out').write_text(layouts[1][1] + layouts[1][2])
    return {'identical': layouts[0] == layouts[1], 'exit': [layouts[0][0], layouts[1][0]]}


def nested_cases(engines, out, env):
    """C++ 2.0.1 WALs of nested-schema entries replayed by roastedDuck: each must be refused
    with the nested-schema error (no misplaced top-level entries) and the files left alone.
    Until nested schemas exist (M3) the first nested entry of a WAL ends the replay, so the
    later ones are refused by the same check without being reached."""
    case = {'version': 'nested-schema-wal', 'write': {}, 'read': {}}
    for name, script in NESTED_WALS.items():
        path = out / f'nested-{name}.db'
        sql = ("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB';"
               f"ATTACH '{path}' AS db; USE db; CREATE TABLE dummy (x INTEGER); CHECKPOINT; {script}")
        code, _, stderr = run(engines['cpp'], sql, out, env)
        case['write'][f'cpp:{name}'] = {'exit': code, 'stderr': stderr.strip()[:500],
                                        'wal': Path(f'{path}.wal').exists()}
        copy = out / f'nested-{name}-for-R.db'
        copy_database(path, copy)
        files = [Path(f'{copy}{suffix}') for suffix in ('', '.wal')]
        before = [file.read_bytes() if file.exists() else b'' for file in files]
        code, _, stderr = run(engines['rust'], f"ATTACH '{copy}' AS db; CHECKPOINT db;", out, env)
        after = [file.read_bytes() if file.exists() else b'' for file in files]
        refused = code != 0 and NESTED_ERROR in stderr
        case['read'][f'{name}:rust-refuses'] = {'exit': code, 'stderr': stderr.strip()[:500]}
        case['read'][f'{name}:agree<-cpp'] = refused and before == after
    case['bytes'] = {'identical': None, 'first_difference': None, 'headers_identical': None}
    return [case]


def sequence_cases(engines, out, env):
    """Sequences of a v1.5.0 file C++ wrote: read by both engines, then upgraded to v2.0.0
    by each engine (a checkpoint writes `last_value`) and read by both engines."""
    case = {'version': 'sequence-v1.5.0', 'write': {}, 'read': {}}
    path = out / 'seq-v150.db'
    code, _, stderr = run(engines['cpp'], attach(path, 'v1.5.0') + SEQUENCE_SCHEMA + 'CHECKPOINT;', out, env)
    case['write']['cpp'] = {'exit': code, 'stderr': stderr.strip()[:500]}
    files = {'C': path}
    for writer, cli in engines.items():
        upgraded = out / f'seq-v200-{TAGS[writer]}.db'
        copy_database(path, upgraded)
        script = (f"ATTACH '{upgraded}' AS db (STORAGE_VERSION 'v2.0.0'); USE db; "
                  "CREATE TABLE dummy (x INTEGER); CHECKPOINT;")
        code, _, stderr = run(cli, script, out, env)
        case['write'][f'upgrade:{writer}'] = {'exit': code, 'stderr': stderr.strip()[:500]}
        files[f'upgrade-{TAGS[writer]}'] = upgraded
    by_cpp = {}
    for name, file in files.items():
        answers = {}
        for reader, cli in engines.items():
            outputs = []
            # One query per run: a failing `currval` ends a script.
            for query in SEQUENCE_QUERIES:
                copy = out / f'seq-{name}-for-{TAGS[reader]}.db'
                copy_database(file, copy)
                code, stdout, stderr = run(cli, f"ATTACH '{copy}' AS db; USE db; {query};", out, env)
                # An error is compared by its message (the shells print headers differently).
                outputs.append((code, stderr.strip() if code else stdout.strip()))
            answers[reader] = outputs
        agree = answers['rust'] == answers['cpp']
        case['read'][f'{name}:agree'] = agree
        by_cpp[name] = answers['cpp']
        (out / f'seq-{name}.out').write_text(json.dumps(answers, indent=1))
    # C++ reads the same sequences from both engines' upgrades.
    case['read']['upgrade-R=upgrade-C:agree'] = by_cpp['upgrade-R'] == by_cpp['upgrade-C']
    case['bytes'] = {'identical': None, 'first_difference': None, 'headers_identical': None}
    return [case]


def statistics_cases(engines, out, env):
    """String and INTERVAL statistics written by both engines, and by each engine's
    checkpoint of a changed C++ file: C++ must read the same statistics from the files of
    both engines, and both engines must answer STATS_QUERIES alike."""
    cases = []
    for version in STATS_VERSIONS:
        case = {'version': f'statistics-{version}', 'write': {}, 'read': {}}
        files = {}
        for writer, cli in engines.items():
            path = out / f'stats-{version}-{TAGS[writer]}.db'
            code, _, stderr = run(cli, attach(path, version) + STATS_SCHEMA + 'CHECKPOINT;', out, env)
            case['write'][writer] = {'exit': code, 'stderr': stderr.strip()[:500]}
            files[TAGS[writer]] = path
        case['bytes'] = compare_bytes(files['R'], files['C'])
        for writer, cli in engines.items():
            changed = out / f'stats-{version}-C-changed-by-{TAGS[writer]}.db'
            copy_database(files['C'], changed)
            code, _, stderr = run(cli, attach(changed, None) + STATS_CHANGES + 'CHECKPOINT;', out, env)
            case['write'][f'change:{writer}'] = {'exit': code, 'stderr': stderr.strip()[:500]}
            files[f'C-changed-by-{TAGS[writer]}'] = changed
        # C++ reads the statistics of each pair of files.
        for label, (rust_file, cpp_file) in {'written': ('R', 'C'),
                                             'changed': ('C-changed-by-R', 'C-changed-by-C')}.items():
            infos = []
            for name in (rust_file, cpp_file):
                copy = out / f'stats-{version}-{name}-info.db'
                copy_database(files[name], copy)
                sql = f"ATTACH '{copy}' AS db (READ_ONLY); USE db;" + ';'.join(STATS_INFO) + ';'
                code, stdout, stderr = run(engines['cpp'], sql, out, env)
                infos.append((code, stdout, stderr.strip()))
                (out / f'stats-{version}-{name}-info.out').write_text(stdout + stderr)
            case['read'][f'{label}:statistics-agree'] = infos[0] == infos[1] and infos[0][0] == 0
        read_queries(engines, out, env, case, f'stats-{version}', files, STATS_QUERIES)
        cases.append(case)
    return cases


def read_queries(engines, out, env, case, label, files, queries):
    """Each engine reads (a copy of) each file through `queries`; the answers must agree."""
    for name, path in files.items():
        answers = {}
        for reader, cli in engines.items():
            copy = out / f'{label}-{name}-for-{TAGS[reader]}.db'
            copy_database(path, copy)
            sql = f"ATTACH '{copy}' AS db; USE db;" + ';'.join(queries) + ';'
            code, stdout, stderr = run(cli, sql, out, env)
            answers[reader] = (code, stdout)
            case['read'][f'{label}:{reader}<-{name}'] = {'exit': code, 'stderr': stderr.strip()[:500]}
        agree = answers['rust'] == answers['cpp']
        case['read'][f'{label}:agree<-{name}'] = agree
        if agree:
            (out / f'{label}-{name}.out').write_text(answers['cpp'][1])
        else:
            for reader, (_, stdout) in answers.items():
                (out / f'{label}-{name}-read-by-{TAGS[reader]}.out').write_text(stdout)


def gap_read(engines, out, env, case, label, files):
    """Each engine reads (a copy of) each file through GAP_QUERIES; the answers must agree."""
    read_queries(engines, out, env, case, label, files, GAP_QUERIES)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('rust', type=Path)
    parser.add_argument('cpp', type=Path)
    parser.add_argument('out', type=Path)
    parser.add_argument('--entries-tool', type=Path, default=None)
    parser.add_argument('--cases', default=None,
                        help='comma-separated subset of expression,plain,gap,nested,sequence,statistics '
                             '(default: all)')
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    env = os.environ.copy()
    env.update(TZ='UTC', DUCKDB_AGENT_MODE='0')
    engines = {'rust': args.rust.resolve(), 'cpp': args.cpp.resolve()}
    tool = args.entries_tool.resolve() if args.entries_tool else None
    selected = (args.cases.split(',') if args.cases
                else ['expression', 'plain', 'gap', 'nested', 'sequence', 'statistics'])
    cases = []
    if 'expression' in selected:
        cases += expression_cases(engines, out, env, tool)
    if 'plain' in selected:
        cases += plain_cases(engines, out, env)
    if 'gap' in selected:
        cases += gap_cases(engines, out, env)
    if 'nested' in selected:
        cases += nested_cases(engines, out, env)
    if 'sequence' in selected:
        cases += sequence_cases(engines, out, env)
    if 'statistics' in selected:
        cases += statistics_cases(engines, out, env)
    report = {'cases': cases}
    (out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')
    for case in report['cases']:
        reads = {k: v for k, v in case['read'].items() if 'agree' in k}
        exits = {k: v['exit'] for k, v in list(case['write'].items()) + list(case['read'].items())
                 if isinstance(v, dict) and v.get('exit')}
        layouts = {k: v['identical'] for k, v in case.items() if 'layout' in k}
        print(case['version'], json.dumps({'agree': reads, 'nonzero_exits': exits, 'bytes': case['bytes'],
                                           'catalog': case.get('catalog', {}).get('summary'),
                                           'layout': layouts or None}))
    return 0


if __name__ == '__main__':
    sys.exit(main())
