"""Cross-engine storage checks between roastedDuck and C++ DuckDB 2.0.1.

Usage: cross_engine_v2.py RUST_CLI CPP_CLI OUT [--entries-tool TOOL]
       [--cases expression,plain,gap,nested,sequence,statistics,catalog,types]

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
(`nested_cases`) have both engines write nested schemas (`CREATE SCHEMA a.b`), entries in
them (tables with indexes, foreign keys and defaults, views, macros, types, sequences), DML,
ALTERs, comments and drops at v2.0.0, into the WAL and into a checkpoint: the WAL entries,
files and checkpointed catalog entries are compared byte for byte, each engine replays and
reads both engines' files with the same answers, and both refuse nested schemas at v1.5.0
alike. The sequence cases (`sequence_cases`)
have C++ write sequences at v1.5.0, which does not store the value `currval` returns: each
engine reads them, upgrades the file to v2.0.0 and C++ reads both upgrades; a cycled
sequence whose last value cannot be derived must stay without one. The statistics cases
(`statistics_cases`) have both engines write string and INTERVAL columns at v2.0.0 (packed
string statistics with 12-byte bounds and minimum and total lengths, INTERVAL min/max) and
v1.5.0 (8-byte bounds, no INTERVAL statistics): C++ must read the same segment and column
statistics from both files. Each engine then changes and checkpoints a copy of the C++ file,
and C++ must read the same statistics from both, so that a roastedDuck checkpoint keeps what
C++ wrote; both engines answer the same filtered queries over all files. The catalog
cases (`catalog_cases`, which need `--entries-tool`) compare catalog metadata byte for byte:
both engines write tables with sequences, enums (also nested and in casts), macros, CHECKs,
generated columns, foreign keys (several children, two keys, a self reference) and indexes
(on columns, on expressions with a macro) in two schemas, then ALTER and drop some of them,
at every storage version that stores dependencies. Compared are the `CreateInfo` of every
checkpointed catalog entry, every WAL entry (the foreign key `ALTER`s included), and the
catalogs each engine checkpoints after loading, and after replaying the WAL of, C++'s files
attached under another name (the dependencies move to that catalog, which reorders them).
The types cases (`types_cases`) have both engines write the types 2.0.1 added or changed
(TIMESTAMPTZ_NS, TUPLE and the empty STRUCT, VARIANT shredded and not) at the default
version, v2.0.0 and v1.5.0 (no TUPLE: both engines refuse it), into a checkpoint and into
the WAL: the checkpointed files are compared byte for byte, each engine reads each
engine's checkpoint and replays each engine's WAL with the same answers, and the answers
over the two engines' files agree.
The compression cases (`compression_cases`) have both engines write one table per codec and
data shape (each codec forced, then the codecs the analysis picks), single-threaded, at v2.0.0
and v1.5.0: the files are compared byte for byte, and each engine reads each file through a
checksum of every column and the codec of every segment, with the same answers. The same data
is then appended to a checkpointed file and left in its WAL, and each engine replays each
engine's WAL.
Results go to OUT/report.json; OUT must not exist. File names have the same length for both engines, so that the query locations
stored in the catalog (offsets in the script, which starts with the file's path) agree.
"""
import argparse
import json
import os
import shutil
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
# Nested schemas (`CREATE SCHEMA a.b`) and the entries in them, written into the WAL (and,
# with `CHECKPOINT`, into the file) by each engine at v2.0.0.
NESTED_SCRIPTS = {
    'create-schema': "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE SCHEMA a.b.c; CREATE SCHEMA a.x;",
    'schema-created-and-dropped': "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE SCHEMA a.b.c; DROP SCHEMA a.b.c; "
                                  "CREATE SCHEMA a.c;",
    'entries': (
        "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE TYPE a.b.mood AS ENUM ('sad', 'ok'); "
        "CREATE SEQUENCE a.b.s START 3; "
        "CREATE TABLE a.b.t (i INTEGER PRIMARY KEY, s VARCHAR DEFAULT 'x', m a.b.mood, n BIGINT DEFAULT nextval('a.b.s')); "
        "CREATE TABLE a.b.f (k INTEGER REFERENCES t(i)); "
        "INSERT INTO a.b.t (i, s, m) VALUES (1, 'one', 'ok'), (2, 'two', 'sad'), (3, 'three', NULL); "
        "INSERT INTO a.b.f VALUES (1), (3); "
        "CREATE INDEX t_s ON a.b.t(s); CREATE VIEW a.b.v AS SELECT i * 10 AS x FROM a.b.t; "
        "CREATE MACRO a.b.twice(x) AS x * 2; CREATE MACRO a.b.tab() AS TABLE SELECT 42 AS answer; "
        "UPDATE a.b.t SET s = 'TWO' WHERE i = 2; DELETE FROM a.b.t WHERE i = 3 AND i NOT IN (SELECT k FROM a.b.f); "
        "ALTER TABLE a.b.t ADD COLUMN extra INTEGER DEFAULT 7; COMMENT ON TABLE a.b.t IS 'nested';"
    ),
    'drops': (
        "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE SCHEMA a.b.c; CREATE TABLE a.b.t (i INTEGER); "
        "CREATE TABLE a.b.c.u (j INTEGER); INSERT INTO a.b.c.u VALUES (5); CREATE SEQUENCE a.b.c.s; "
        "SELECT nextval('a.b.c.s'); DROP TABLE a.b.t; DROP SCHEMA a.b CASCADE; CREATE SCHEMA a.b;"
    ),
}
NESTED_QUERIES = (
    "SELECT schema_name, parent_schema, comment FROM duckdb_schemas() WHERE database_name = 'db' ORDER BY ALL; "
    "SELECT schema_name, table_name, comment, sql FROM duckdb_tables() WHERE database_name = 'db' ORDER BY ALL; "
    "SELECT schema_name, view_name, sql FROM duckdb_views() WHERE database_name = 'db' AND NOT internal ORDER BY ALL; "
    "SELECT schema_name, index_name, sql FROM duckdb_indexes() WHERE database_name = 'db' ORDER BY ALL; "
    "SELECT schema_name, sequence_name, start_value, last_value FROM duckdb_sequences() WHERE database_name = 'db' "
    "ORDER BY ALL; "
    "SELECT schema_name, function_name, macro_definition FROM duckdb_functions() WHERE database_name = 'db' "
    "AND NOT internal ORDER BY ALL; "
    "SELECT schema_name, type_name FROM duckdb_types() WHERE database_name = 'db' AND NOT internal ORDER BY ALL; "
)
NESTED_DATA = {
    'entries': ("SELECT * FROM db.a.b.t ORDER BY i; SELECT * FROM db.a.b.f ORDER BY k; SELECT * FROM db.a.b.v ORDER BY x; "
                "SELECT db.a.b.twice(21); SELECT * FROM db.a.b.tab(); SELECT nextval('db.a.b.s');"),
    'drops': "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'db';",
}
# A nested schema needs storage version v2.0.0 in a database file.
NESTED_OLD_VERSION = "CREATE SCHEMA a; CREATE SCHEMA a.b;"

# Triggers (`CREATE TRIGGER`, DuckDB 2.0) and their drops, written by each engine at v2.0.0:
# statement triggers with transition tables, `UPDATE OF` lists (renamed with their column),
# triggers in a nested schema, a trigger dropped and one dropped with its table, and the
# firing of the stored triggers when the database is read back.
TRIGGER_SCRIPTS = {
    'create': (
        "CREATE TABLE people (id INTEGER, name VARCHAR, age INTEGER); "
        "CREATE TABLE audit (op VARCHAR, n BIGINT); "
        "CREATE TABLE age_statistics (total_count BIGINT, total_age BIGINT); "
        "INSERT INTO age_statistics VALUES (0, 0); "
        "CREATE TRIGGER audit_ins AFTER INSERT ON people REFERENCING NEW TABLE AS new_people FOR EACH STATEMENT "
        "INSERT INTO audit SELECT 'insert', count(*) FROM new_people; "
        "CREATE TRIGGER stats_ins AFTER INSERT ON people REFERENCING NEW TABLE AS n FOR EACH STATEMENT "
        "UPDATE age_statistics SET total_count = total_count + (SELECT count(*) FROM n), "
        "total_age = total_age + (SELECT coalesce(sum(age), 0) FROM n); "
        "CREATE TRIGGER stats_upd AFTER UPDATE ON people REFERENCING OLD TABLE AS o NEW TABLE AS n "
        "FOR EACH STATEMENT UPDATE age_statistics SET total_age = total_age - (SELECT coalesce(sum(age), 0) FROM o) "
        "+ (SELECT coalesce(sum(age), 0) FROM n); "
        "CREATE TRIGGER before_del BEFORE DELETE ON people INSERT INTO audit VALUES ('delete', NULL); "
        "CREATE TRIGGER upd_of AFTER UPDATE OF name ON people INSERT INTO audit VALUES ('rename', NULL); "
        "INSERT INTO people VALUES (1, 'a', 30), (2, 'b', 40); UPDATE people SET age = age + 1; "
        "COMMENT ON TABLE people IS 'with triggers';"
    ),
    'nested-and-renamed': (
        "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE TABLE a.b.t (i INTEGER, j VARCHAR); "
        "CREATE TABLE a.b.log (k INTEGER); "
        "CREATE TRIGGER tr AFTER UPDATE OF j ON a.b.t INSERT INTO a.b.log VALUES (1); "
        "CREATE TRIGGER tr2 AFTER INSERT ON a.b.t INSERT INTO a.b.log VALUES (2); "
        "ALTER TABLE a.b.t RENAME COLUMN j TO k; INSERT INTO a.b.t VALUES (1, 'x'); "
        "UPDATE a.b.t SET k = 'y';"
    ),
    'drops': (
        "CREATE TABLE t (i INTEGER); CREATE TABLE u (j INTEGER); CREATE TABLE log (k INTEGER); "
        "CREATE TRIGGER t1 AFTER INSERT ON t INSERT INTO log VALUES (1); "
        "CREATE TRIGGER t2 AFTER DELETE ON t INSERT INTO log VALUES (2); "
        "CREATE TRIGGER u1 AFTER INSERT ON u INSERT INTO log VALUES (3); "
        "DROP TRIGGER t1 ON t; DROP TABLE u; CREATE OR REPLACE TRIGGER t2 AFTER DELETE ON t "
        "INSERT INTO log VALUES (4);"
    ),
}
TRIGGER_QUERIES = (
    "SELECT schema_name, trigger_name, table_name, action_timing, event_manipulation, columns, for_each, comment, "
    "sql FROM duckdb_triggers() WHERE database_name = 'db' ORDER BY ALL; "
    "SELECT schema_name, table_name, comment FROM duckdb_tables() WHERE database_name = 'db' ORDER BY ALL; "
)
TRIGGER_DATA = {
    'create': ("USE db; INSERT INTO people VALUES (3, 'c', 50); UPDATE people SET name = 'x' WHERE id = 1; "
               "DELETE FROM people WHERE id = 2; SELECT * FROM people ORDER BY ALL; "
               "SELECT * FROM audit ORDER BY ALL; SELECT * FROM age_statistics;"),
    'nested-and-renamed': ("USE db; INSERT INTO a.b.t VALUES (2, 'z'); UPDATE a.b.t SET k = 'w'; "
                           "SELECT * FROM a.b.log ORDER BY ALL;"),
    'drops': "USE db; INSERT INTO t VALUES (1); DELETE FROM t; SELECT * FROM log ORDER BY ALL;",
}
# Triggers need storage version v2.0.0 in a database file.
TRIGGER_OLD_VERSION = "CREATE TABLE t (i INTEGER); CREATE TRIGGER tr AFTER INSERT ON t INSERT INTO t VALUES (1);"

# Secure views (`CREATE SECURE VIEW`, `security_type` property 207 of the view's CreateInfo,
# v2.0.0) and FOR EACH ROW triggers with the writes they fire (M3 part 2), written into the
# WAL and into a checkpoint by each engine at v2.0.0.
SECURE_SCRIPTS = {
    'views': (
        "CREATE TABLE hidden (i INTEGER, s VARCHAR); INSERT INTO hidden VALUES (1, 'a'), (2, 'secret'); "
        "CREATE SECURE VIEW sv AS SELECT i FROM hidden WHERE s <> 'secret'; "
        "CREATE SECURE VIEW sv2 (x) AS SELECT i + 1 FROM hidden; "
        "CREATE VIEW rv AS SELECT * FROM sv; "
        "CREATE SECURE VIEW gone AS SELECT 1; DROP VIEW gone; "
        "CREATE OR REPLACE SECURE VIEW sv2 (x, y) AS SELECT i, s FROM hidden WHERE i > 1; "
        "COMMENT ON VIEW sv IS 'barrier';"
    ),
    'row-triggers': (
        "CREATE TABLE t (i INTEGER, s VARCHAR); CREATE TABLE audit (i INTEGER, s VARCHAR); "
        "CREATE TRIGGER t_ins AFTER INSERT ON t FOR EACH ROW INSERT INTO audit VALUES (NEW.i, NEW.s); "
        "CREATE TRIGGER t_del AFTER DELETE ON t FOR EACH ROW INSERT INTO audit VALUES (-OLD.i, 'del'); "
        "INSERT INTO t VALUES (1, 'a'), (1, 'a'), (2, NULL); DELETE FROM t WHERE i = 2;"
    ),
}
SECURE_QUERIES = (
    "SELECT schema_name, view_name, comment, sql FROM duckdb_views() WHERE database_name = 'db' ORDER BY ALL; "
    "SELECT trigger_name, table_name, for_each, sql FROM duckdb_triggers() WHERE database_name = 'db' ORDER BY ALL; "
)
SECURE_DATA = {
    'views': "USE db; SELECT * FROM sv ORDER BY ALL; SELECT * FROM sv2 ORDER BY ALL; SELECT * FROM rv ORDER BY ALL;",
    'row-triggers': ("USE db; SELECT * FROM audit ORDER BY ALL; INSERT INTO t VALUES (5, 'x'); "
                     "SELECT * FROM audit ORDER BY ALL;"),
}
SECURE_OLD_VERSION = "CREATE TABLE t (i INTEGER); CREATE SECURE VIEW v AS SELECT * FROM t;"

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

# Catalog entries with dependencies (DuckDB's `LogicalDependencyList`s, serialized in the
# order of a libc++ hash set): tables on sequences, enums, macros and the tables their
# foreign keys reference, in two schemas, indexes on their tables (and a macro), CTAS.
# One line, so that both shells give the statements the same query locations.
CATALOG_SCHEMA = ' '.join([
    "CREATE SCHEMA s;",
    "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');",
    "CREATE TYPE moods AS mood[];",
    "CREATE SEQUENCE seq START 10;",
    "CREATE SEQUENCE s.seq2;",
    "CREATE MACRO plus1(x) AS x + 1;",
    "CREATE TABLE p (id INTEGER PRIMARY KEY DEFAULT nextval('seq'), m mood DEFAULT 'ok', ms mood[],",
    "st STRUCT(a mood, b INTEGER), code VARCHAR UNIQUE, CHECK (m <> 'sad'::mood OR id > 0));",
    "CREATE TABLE c1 (pid INTEGER REFERENCES p(id), k INTEGER DEFAULT nextval('seq') + plus1(1),",
    "g INTEGER GENERATED ALWAYS AS (k * 2) VIRTUAL, note VARCHAR);",
    "CREATE TABLE c2 (pid INTEGER, code VARCHAR, note VARCHAR, FOREIGN KEY (pid) REFERENCES p(id),",
    "FOREIGN KEY (code) REFERENCES p(code));",
    "CREATE TABLE selfref (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES selfref(id));",
    "CREATE TABLE s.t (a INTEGER DEFAULT nextval('s.seq2'), b mood, c INTEGER DEFAULT nextval('seq'),",
    "d moods);",
    "CREATE TABLE s.u (x INTEGER PRIMARY KEY, y mood);",
    "CREATE TABLE s.w (x INTEGER REFERENCES s.u(x), z INTEGER DEFAULT nextval('s.seq2'));",
    "CREATE TABLE ctas AS SELECT 'ok'::mood AS m, 1 AS i;",
    "CREATE INDEX p_m ON p(m);",
    "CREATE INDEX p_expr ON p(plus1(id));",
    "CREATE INDEX p_cast ON p((m::VARCHAR));",
    "CREATE INDEX t_b ON s.t(b);",
    "CREATE VIEW vw AS SELECT id FROM p;",
])
# ALTERs that bind the table again (new dependencies), copy it (renames, comments), drop a
# foreign key's referencing table, and add one.
CATALOG_ALTERS = ' '.join([
    "ALTER TABLE p ADD COLUMN extra INTEGER DEFAULT nextval('s.seq2');",
    "ALTER TABLE c1 ALTER COLUMN k SET DEFAULT 5;",
    "ALTER TABLE s.t ALTER COLUMN a DROP DEFAULT;",
    "ALTER TABLE c2 RENAME COLUMN note TO note2;",
    "COMMENT ON TABLE s.u IS 'c';",
    "COMMENT ON COLUMN s.w.z IS 'cc';",
    "ALTER TABLE s.w RENAME TO w2;",
    "DROP TABLE c1;",
    "ALTER TABLE s.t ADD COLUMN m2 mood;",
    "CREATE TABLE c3 (pid INTEGER REFERENCES p(id));",
])
# Binding a table again binds its CHECKs, and a WAL replays before the database is the
# default one: a cast to a user type in the CHECK of an altered table fails the replay of
# the ALTER in both engines (`Type with name mood does not exist!`). The altered tables
# check without one; a table that is only commented on keeps it.
CATALOG_ALTER_SCHEMA = (CATALOG_SCHEMA
                        .replace("CHECK (m <> 'sad'::mood OR id > 0)", "CHECK (id > 0)")
                        .replace("y mood);", "y mood CHECK (y <> 'sad'::mood));"))
CATALOG_SCRIPTS = {'create': CATALOG_SCHEMA, 'alter': CATALOG_ALTER_SCHEMA + ' ' + CATALOG_ALTERS}
# Storage versions that store dependencies (v0.10.3 and up); before v2.0.0 without flags.
CATALOG_VERSIONS = [None, 'v1.5.0', 'v1.0.0']
# The name the files are loaded under to be checkpointed again.
CATALOG_RELOAD_ALIAS = 'zz'

# The types of 2.0.1 (`types_cases`): TIMESTAMPTZ_NS next to TIMESTAMP_NS, VARIANT values of
# mixed kinds, and VARIANT objects of one shape, which checkpoints shred.
TYPES_BASE = r"""
SET TimeZone = 'UTC';
CREATE TABLE tz (i INTEGER, t TIMESTAMPTZ_NS, n TIMESTAMP_NS);
INSERT INTO tz SELECT i, TIMESTAMPTZ_NS '2024-01-01 00:00:00.123456789+00' + to_microseconds(i * 1000003),
    TIMESTAMP_NS '1970-01-01 00:00:00.000000001' + to_microseconds(i) FROM range(5000) r(i);
INSERT INTO tz VALUES (NULL, NULL, NULL), (-1, 'infinity', '-infinity'),
    (-2, '1677-09-21 00:12:43.145224192+00', '2262-04-11 23:47:16.854775806');
CREATE TABLE var (i INTEGER, v VARIANT);
INSERT INTO var SELECT i, CASE i % 5 WHEN 0 THEN i::VARIANT WHEN 1 THEN ('s' || i)::VARIANT
    WHEN 2 THEN {'b': [i, i + 1], 'a': i}::VARIANT
    WHEN 3 THEN (TIMESTAMPTZ_NS '2024-01-01 00:00:00.5+00' + to_microseconds(i))::VARIANT
    ELSE NULL END FROM range(5000) r(i);
CREATE TABLE shredded (i INTEGER, v VARIANT);
INSERT INTO shredded SELECT i, {'id': i, 'name': 'n' || (i % 7), 'ts': TIMESTAMPTZ_NS '2024-01-01 00:00:00+00'
    + to_microseconds(i)}::VARIANT FROM range(5000) r(i);
CREATE TABLE shredded_ns (i INTEGER, v VARIANT);
INSERT INTO shredded_ns SELECT i, (TIMESTAMPTZ_NS '2020-01-01 00:00:00.000000001+00' + to_microseconds(i))::VARIANT
    FROM range(40000) r(i);
"""
TYPES_TUPLE = r"""
CREATE TABLE tup (i INTEGER, r TUPLE(INTEGER, VARCHAR), e STRUCT, s STRUCT(a INTEGER, b TUPLE(BIGINT)),
    l TUPLE(INTEGER)[]);
INSERT INTO tup SELECT i, row(i, 'x' || i), {}, {'a': i, 'b': row(i::BIGINT)}, [row(i), row(i + 1)]
    FROM range(5000) r(i);
INSERT INTO tup VALUES (NULL, NULL, NULL, NULL, NULL), (-1, row(NULL, NULL), {}, {'a': NULL, 'b': NULL}, []);
"""
TYPES_CHANGES = r"""
UPDATE tz SET t = t + INTERVAL 1 SECOND WHERE i % 3 = 0;
DELETE FROM var WHERE i % 7 = 0;
INSERT INTO shredded VALUES (5000, {'id': 5000, 'name': NULL, 'ts': NULL}::VARIANT), (5001, NULL);
INSERT INTO shredded_ns SELECT 40000 + i, (TIMESTAMPTZ_NS '2021-01-01 00:00:00.000000009+00' + to_microseconds(i))::VARIANT
    FROM range(35000) r(i);
"""
TYPES_TUPLE_CHANGES = r"""
UPDATE tup SET r = row(-i, 'y') WHERE i % 11 = 0;
"""
TYPES_QUERIES = [
    "SELECT count(*), count(t), min(t), max(t), min(n), max(n), sum(epoch_ns(t)::HUGEINT) FROM tz",
    "SELECT i, t, n, typeof(t) FROM tz WHERE i < 3 OR i < 0 ORDER BY i NULLS FIRST",
    "SELECT count(*), count(v), min(v)::VARCHAR, max(v)::VARCHAR FROM var",
    "SELECT variant_typeof(v), count(*) FROM var GROUP BY ALL ORDER BY ALL",
    "SELECT i, v::VARCHAR FROM var WHERE i < 10 ORDER BY i",
    "SELECT count(*), sum(v.id::BIGINT), count(DISTINCT v.name::VARCHAR), max(v.ts::TIMESTAMPTZ_NS) FROM shredded",
    "SELECT i, v::VARCHAR FROM shredded WHERE v.id::INTEGER BETWEEN 100 AND 103 OR i > 4999 ORDER BY i",
    # 30,000 rows or more of VARIANT TIMESTAMPTZ_NS shred on TIMESTAMPTZ_NS (review M4 part 2, B1)
    "SELECT count(*), min(v::TIMESTAMPTZ_NS), max(v::TIMESTAMPTZ_NS), sum(epoch_ns(v::TIMESTAMPTZ_NS)::HUGEINT) "
    "FROM shredded_ns",
    "SELECT stats(v) FROM shredded_ns LIMIT 1",
]
TYPES_TUPLE_QUERIES = [
    "SELECT count(*), count(r), min(r), max(r), typeof(r), typeof(e), typeof(s), typeof(l) FROM tup GROUP BY ALL",
    "SELECT i, r, e, s, l FROM tup WHERE i < 3 OR i IS NULL ORDER BY i NULLS FIRST",
    "SELECT sum(r[1]), count(DISTINCT r[2]), sum(s.b[1]) FROM tup",
]
TYPES_VERSIONS = [None, 'v2.0.0', 'v1.5.0']

# One table per codec and data shape (M5 part 1): (forced codec or 'auto', columns AS
# expressions over i, row count).
COMPRESSION_SHAPES = {
    'bitpacking': ('bitpacking', "i::INT AS a, (hash(i) % 1000)::INT AS b, CASE WHEN i % 3 = 0 THEN NULL ELSE i END::BIGINT "
                   "AS c, (i * 7 + 3)::BIGINT AS d, (i * 1000000000000)::HUGEINT AS e, (i % 7)::TINYINT AS f, "
                   "(i % 3 = 0) AS g, [i, NULL] AS h", 300000),
    'rle': ('rle', "(i // 1000)::INT AS a, (i // 7)::BIGINT AS b, CASE WHEN i % 100 < 50 THEN NULL ELSE i // 100 END::INT "
            "AS c, (i // 1000)::DOUBLE AS d", 300000),
    'alp': ('alp', "(i / 100)::DOUBLE AS a, CASE WHEN i % 9 = 0 THEN NULL ELSE i * 0.5 END::FLOAT AS b, CASE i % 6 WHEN 0 "
            "THEN 'inf'::DOUBLE WHEN 1 THEN -0.0 WHEN 2 THEN 'nan'::DOUBLE WHEN 3 THEN 1e300 ELSE i / 3 END AS c", 300000),
    'alprd': ('alprd', "sqrt(i::DOUBLE) AS a, (sin(i) * 1e10)::DOUBLE AS b, CASE WHEN i % 11 = 0 THEN NULL ELSE cos(i) "
              "END::FLOAT AS c", 300000),
    'dictionary': ('dictionary', "'value_' || (i % 50) AS a, CASE WHEN i % 4 = 0 THEN NULL ELSE 'x' || (i % 7) END AS b",
                   300000),
    'dict_fsst': ('dict_fsst', "'https://www.example.com/path/' || (i % 3000) || '/index.html' AS a, CASE WHEN i % 5 = 0 "
                  "THEN NULL WHEN i % 5 = 1 THEN '' ELSE 'k' || (i % 20) END AS b, 'unique string number ' || i AS c, "
                  "CASE WHEN i % 1000 = 0 THEN repeat('long', 2000) || i ELSE 'short' || (i % 10) END AS d", 300000),
    'zstd': ('zstd', "repeat('abcdefgh' || i, 20) AS a, CASE WHEN i % 6 = 0 THEN NULL ELSE 'z' || i END AS b", 100000),
    'roaring': ('roaring', "CASE WHEN i % 3 = 0 THEN NULL ELSE i END AS a, CASE WHEN i % 5000 < 3 THEN NULL ELSE i END "
                "AS b, (i % 3 = 0) AS c, (hash(i) % 2 = 0) AS d, CASE WHEN i % 13 = 0 THEN NULL ELSE i % 2 = 1 END AS e",
                300000),
    'uncompressed': ('uncompressed', "i::INT AS a, i / 3.0 AS b, CASE WHEN i % 5 = 0 THEN NULL ELSE 's' || i END AS c, "
                     "CASE WHEN i % 7 = 0 THEN NULL ELSE i % 2 = 0 END AS d, {'k': i} AS e, CASE WHEN i % 100 = 0 THEN "
                     "repeat('L', 5000) || i ELSE '' END AS f", 100000),
    'auto': ('auto', "i AS a, (i // 500)::BIGINT AS b, 5::INT AS c, 'value_' || (i % 50) AS d, 'unique ' || i AS e, "
             "(i / 100)::DOUBLE AS f, sqrt(i::DOUBLE) AS g, CASE WHEN i % 3 = 0 THEN NULL ELSE i END AS h, "
             "(i % 4)::TINYINT AS k, TIMESTAMP '2020-01-01' + INTERVAL (i) SECOND AS ts, (i / 7)::DECIMAL(18,3) AS dec, "
             "{'x': i, 'y': 'v' || (i % 10)} AS s, [i, i + 1] AS l", 300000),
}
COMPRESSION_VERSIONS = ['v2.0.0', 'v1.5.0']


def compression_queries(columns):
    names = [part.rsplit(' AS ', 1)[1] for part in columns.split(', ') if ' AS ' in part]
    checks = ', '.join(f'count({n}), bit_xor(hash({n}))' for n in names)
    return [f"SELECT count(*), {checks} FROM t",
            "SELECT column_name, segment_type, compression, count(*), sum(count) FROM pragma_storage_info('t') "
            "GROUP BY ALL ORDER BY ALL"]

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


def nested_cases(engines, out, env, tool):
    """Nested schemas at v2.0.0: each engine writes NESTED_SCRIPTS into the WAL and, in a
    second run, into a checkpoint. The WAL entries of the two engines are compared one by
    one, and the files and checkpointed catalog entries (with `--entries-tool`) byte for
    byte; each engine replays both engines' WALs and reads both engines' checkpoints, with
    the same answers. At v1.5.0 both engines refuse a nested schema with the same error."""
    return v2_object_cases(engines, out, env, tool, 'nested', NESTED_SCRIPTS, NESTED_QUERIES, NESTED_DATA,
                           NESTED_OLD_VERSION)


def trigger_cases(engines, out, env, tool):
    """Triggers at v2.0.0, as `nested_cases`: TRIGGER_SCRIPTS written into the WAL and into
    a checkpoint by each engine, compared entry by entry and byte for byte, read back by
    both engines (which fire the stored triggers) with the same answers; at v1.5.0 both
    engines refuse `CREATE TRIGGER` with the same error."""
    return v2_object_cases(engines, out, env, tool, 'trigger', TRIGGER_SCRIPTS, TRIGGER_QUERIES, TRIGGER_DATA,
                           TRIGGER_OLD_VERSION)


def secure_cases(engines, out, env, tool):
    """Secure views and row triggers at v2.0.0, as `nested_cases`: SECURE_SCRIPTS written
    into the WAL and into a checkpoint by each engine, compared entry by entry and byte for
    byte, read back by both engines with the same answers; at v1.5.0 both engines refuse
    `CREATE SECURE VIEW` with the same error."""
    return v2_object_cases(engines, out, env, tool, 'secure', SECURE_SCRIPTS, SECURE_QUERIES, SECURE_DATA,
                           SECURE_OLD_VERSION)


def v2_object_cases(engines, out, env, tool, prefix, scripts, queries, data, old_version):
    """The cases of catalog objects that need storage version v2.0.0 (see `nested_cases`)."""
    NESTED_SCRIPTS, NESTED_QUERIES, NESTED_DATA, NESTED_OLD_VERSION = scripts, queries, data, old_version
    cases = []
    for name, script in NESTED_SCRIPTS.items():
        for mode in ('wal', 'checkpoint'):
            case = {'version': f'{prefix}-{name}-{mode}', 'write': {}, 'read': {}}
            files = {}
            for writer, cli in engines.items():
                path = out / f'{prefix}-{name}-{mode}-{TAGS[writer]}.db'
                sql = ("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB';"
                       + attach(path, 'v2.0.0') + "CREATE TABLE dummy (x INTEGER); CHECKPOINT; " + script
                       + (" CHECKPOINT;" if mode == 'checkpoint' else ''))
                code, _, stderr = run(cli, sql, out, env)
                case['write'][writer] = {'exit': code, 'stderr': stderr.strip()[:500]}
                files[TAGS[writer]] = path
            if mode == 'wal':
                case['wal'] = compare_wals(files['R'], files['C'])
                case['bytes'] = {'identical': None, 'first_difference': None, 'headers_identical': None}
            else:
                case['bytes'] = compare_bytes(files['R'], files['C'])
                if tool:
                    case['catalog'] = compare_catalog_infos(tool, 'v2.0.0', files['R'], files['C'],
                                                            out / f'{prefix}-{name}-catalog.txt')
            answers = {}
            for file_tag, path in files.items():
                for reader, cli in engines.items():
                    copy = out / f'{prefix}-{name}-{mode}-{file_tag}-by-{TAGS[reader]}.db'
                    copy_database(path, copy)
                    query = f"ATTACH '{copy}' AS db; " + NESTED_QUERIES + NESTED_DATA.get(name, '')
                    code, stdout, stderr = run(cli, query, out, env)
                    answers[f'{file_tag}-by-{TAGS[reader]}'] = (code, stderr.strip() if code else stdout.strip())
                    case['read'][f'{file_tag}-by-{TAGS[reader]}'] = {'exit': code, 'stderr': stderr.strip()[:500]}
            (out / f'{prefix}-{name}-{mode}.out').write_text(json.dumps(answers, indent=1))
            reference = answers['C-by-C']
            for key, answer in answers.items():
                case['read'][f'{key}:agree'] = answer == reference
            cases.append(case)
    case = {'version': f'{prefix}-v1.5.0-refused', 'write': {}, 'read': {}}
    errors = {}
    for writer, cli in engines.items():
        path = out / f'{prefix}-old-{TAGS[writer]}.db'
        code, _, stderr = run(cli, attach(path, 'v1.5.0') + NESTED_OLD_VERSION, out, env)
        errors[writer] = stderr.strip()
        case['write'][writer] = {'exit': code, 'stderr': stderr.strip()[:500]}
    case['read']['refused:agree'] = errors['rust'] == errors['cpp'] and 'v2.0.0' in errors['cpp']
    case['bytes'] = {'identical': None, 'first_difference': None, 'headers_identical': None}
    cases.append(case)
    return cases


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


def types_cases(engines, out, env):
    """The 2.0.1 types per storage version: each engine's checkpoint compared byte for byte
    and read by both engines, then the changes left in the WAL and replayed by both engines.
    Below v2.0.0 TUPLE columns are refused, alike."""
    cases = []
    for version in TYPES_VERSIONS:
        label = f'types-{version or "default"}'
        tuples = version != 'v1.5.0'
        schema = TYPES_BASE + (TYPES_TUPLE if tuples else '')
        changes = TYPES_CHANGES + (TYPES_TUPLE_CHANGES if tuples else '')
        queries = TYPES_QUERIES + (TYPES_TUPLE_QUERIES if tuples else [])
        case = {'version': label, 'write': {}, 'read': {}}
        files = {}
        wal_files = {}
        for writer, cli in engines.items():
            path = out / f'{label}-{TAGS[writer]}.db'
            code, _, stderr = run(cli, attach(path, version) + schema + 'CHECKPOINT;', out, env)
            case['write'][writer] = {'exit': code, 'stderr': stderr.strip()[:500]}
            files[TAGS[writer]] = path
            wal = out / f'{label}-wal-{TAGS[writer]}.db'
            copy_database(path, wal)
            script = ("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB';"
                      + attach(wal, None) + changes)
            code, _, stderr = run(cli, script, out, env)
            case['write'][f'{writer}-wal'] = {'exit': code, 'stderr': stderr.strip()[:500],
                                              'wal': Path(f'{wal}.wal').exists()}
            wal_files[f'wal-{TAGS[writer]}'] = wal
            if not tuples:
                refused = out / f'{label}-refused-{TAGS[writer]}.db'
                code, _, stderr = run(cli, attach(refused, version) + 'CREATE TABLE u (r TUPLE(INTEGER));', out, env)
                case['write'][f'{writer}-tuple-refused'] = {'refused': code != 0, 'stderr': stderr.strip()[:300]}
        if not tuples:
            refusals = [case['write'][f'{writer}-tuple-refused'] for writer in engines]
            case['read']['tuple-refusal:agree'] = (all(r['refused'] for r in refusals)
                                                   and refusals[0]['stderr'].replace(
                                                       f'{label}-refused-R', '').split('\n')[0]
                                                   == refusals[1]['stderr'].replace(
                                                       f'{label}-refused-C', '').split('\n')[0])
        case['bytes'] = compare_bytes(files['R'], files['C'])
        read_queries(engines, out, env, case, label, files, queries)
        read_queries(engines, out, env, case, label, wal_files, queries)
        # The two engines' files hold the same data: the answers over them agree too.
        for prefix in ('', 'wal-'):
            outs = [out / f'{label}-{prefix}{tag}.out' for tag in ('R', 'C')]
            case['read'][f'{label}:{prefix}writers-agree'] = (
                all(path.exists() for path in outs) and outs[0].read_text() == outs[1].read_text())
        cases.append(case)
    return cases


def compression_cases(engines, out, env):
    """One table per codec and shape, written single-threaded by both engines at each
    version: the files byte for byte, the answers over both, and each engine's WAL of the
    same rows replayed by both engines."""
    cases = []
    spill = out / 'compression-spill'
    limits = (f"SET memory_limit = '4GB'; SET temp_directory = '{spill}'; "
              "SET max_temp_directory_size = '20GB'; SET threads = 1;")
    for name, (codec, columns, rows) in COMPRESSION_SHAPES.items():
        force = '' if codec == 'auto' else f"SET force_compression = '{codec}';"
        create = f"{limits} {force} CREATE TABLE t AS SELECT {columns} FROM range({rows}) r(i);"
        queries = compression_queries(columns)
        for version in COMPRESSION_VERSIONS:
            label = f'compression-{name}-{version}'
            case = {'version': label, 'write': {}, 'read': {}}
            files = {}
            wal_files = {}
            for writer, cli in engines.items():
                path = out / f'{label}-{TAGS[writer]}.db'
                code, _, stderr = run(cli, attach(path, version) + create + 'CHECKPOINT;', out, env)
                case['write'][writer] = {'exit': code, 'stderr': stderr.strip()[:500]}
                files[TAGS[writer]] = path
                wal = out / f'{label}-wal-{TAGS[writer]}.db'
                run(cli, attach(wal, version) + f'{limits} CREATE TABLE t AS SELECT ' + columns
                    + ' FROM range(0) r(i); CHECKPOINT;', out, env)
                script = ("PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB';"
                          + attach(wal, None) + f"{limits} {force} INSERT INTO t SELECT {columns} "
                          f"FROM range({rows}) r(i);")
                code, _, stderr = run(cli, script, out, env)
                case['write'][f'{writer}-wal'] = {'exit': code, 'stderr': stderr.strip()[:500],
                                                  'wal': Path(f'{wal}.wal').exists()}
                wal_files[f'wal-{TAGS[writer]}'] = wal
            case['bytes'] = compare_bytes(files['R'], files['C'])
            read_queries(engines, out, env, case, label, files, queries)
            # The replayed rows answer the checksum alike (the WAL keeps no segments).
            read_queries(engines, out, env, case, label, wal_files, queries[:1])
            outs = [out / f'{label}-{tag}.out' for tag in ('R', 'C')]
            case['read'][f'{label}:writers-agree'] = (
                all(path.exists() for path in outs) and outs[0].read_text() == outs[1].read_text())
            cases.append(case)
    shutil.rmtree(spill, ignore_errors=True)
    return cases


def varint(data, position):
    """An unsigned LEB128 value at `position`; returns it and the position after it."""
    result, shift = 0, 0
    while True:
        byte = data[position]
        position += 1
        result |= (byte & 0x7F) << shift
        shift += 7
        if not byte & 0x80:
            return result, position


def wal_entries(path):
    """The entries of a WAL file (`[u64 size][u64 checksum][payload]` after the header
    object), as (WALType, payload) pairs; [] without a WAL."""
    if not path.exists():
        return []
    data = path.read_bytes()
    position = 0
    while True:
        field = int.from_bytes(data[position:position + 2], 'little')
        position += 2
        if field == 0xFFFF:
            break
        if field == 102:
            count, position = varint(data, position)
            for _ in range(count):
                _, position = varint(data, position)
        else:
            _, position = varint(data, position)
    entries = []
    while position < len(data):
        size = int.from_bytes(data[position:position + 8], 'little')
        payload = data[position + 16:position + 16 + size]
        position += 16 + size
        wal_type = varint(payload, 2)[0] if payload[:2] == bytes([100, 0]) else None
        entries.append((wal_type, payload))
    return entries


def compare_wals(rust_path, cpp_path):
    """The WAL entries of the two files, compared one by one."""
    rust, cpp = wal_entries(Path(f'{rust_path}.wal')), wal_entries(Path(f'{cpp_path}.wal'))
    differing = []
    for index in range(max(len(rust), len(cpp))):
        a = rust[index] if index < len(rust) else (None, b'')
        b = cpp[index] if index < len(cpp) else (None, b'')
        if a[1] != b[1]:
            differing.append({'entry': index, 'types': [a[0], b[0]], 'sizes': [len(a[1]), len(b[1])],
                              'first_difference': first_difference(a[1], b[1])})
    return {'entries': [len(rust), len(cpp)], 'identical': not differing, 'differing': differing}


def catalog_infos(tool, version, path):
    """The checkpointed catalog entries of a file: type, `CreateInfo` bytes, JSON and the
    whole entry (with a table's storage pointers and index storage)."""
    sys.path.insert(0, str(Path(__file__).parent))
    from catalog_stream import catalog_stream, entries
    result = []
    for entry in entries(str(tool), version or 'v2.0.0', catalog_stream(path)):
        data = bytes.fromhex(entry['bytes'])
        result.append({'type': entry['type'], 'info': data[:entry['info_end'] - entry['start']],
                       'json': entry['info'], 'bytes': data})
    return result


def compare_catalog_infos(tool, version, rust_path, cpp_path, report_path):
    """The `CreateInfo` of every checkpointed catalog entry of the two files, compared
    byte for byte (the storage pointers that follow a table's are not compared); the
    differing entries go to `report_path`."""
    try:
        rust, cpp = (catalog_infos(tool, version, path) for path in (rust_path, cpp_path))
    except SystemExit as error:
        report_path.write_text(f'{error}\n')
        return {'entries': None, 'identical': False, 'differing': [], 'error': str(error)[:300]}
    lines, differing = [], []
    for index in range(max(len(rust), len(cpp))):
        a = rust[index] if index < len(rust) else None
        b = cpp[index] if index < len(cpp) else None
        if a and b and a['info'] == b['info']:
            continue
        differing.append(index)
        lines.append(f'entry {index}: ' + ('only in C++' if a is None else 'only in roastedDuck' if b is None else
                                           f"differs at byte {first_difference(a['info'], b['info'])}"))
        for side, entry in (('R', a), ('C', b)):
            if entry:
                lines.append(f"  {side} {entry['json']}")
    report_path.write_text('\n'.join(lines) + '\n')
    whole = [index for index, (a, b) in enumerate(zip(rust, cpp)) if a['bytes'] != b['bytes']]
    return {'entries': [len(rust), len(cpp)], 'identical': not differing, 'differing': differing,
            'whole_entries_differing': whole}


def catalog_cases(engines, out, env, tool):
    """CATALOG_SCRIPTS per storage version: the catalog metadata both engines checkpoint and
    log compared byte for byte, and the catalogs each engine checkpoints after loading and
    after replaying C++'s files under CATALOG_RELOAD_ALIAS."""
    if tool is None:
        raise SystemExit('the catalog cases need --entries-tool')
    cases = []
    for name, script in CATALOG_SCRIPTS.items():
        for version in CATALOG_VERSIONS:
            label = f"catalog-{name}-{version or 'default'}"
            case = {'version': label, 'write': {}, 'read': {}}
            files, wal_files = {}, {}
            for writer, cli in engines.items():
                path = out / f'{label}-{TAGS[writer]}.db'
                code, _, stderr = run(cli, attach(path, version) + ' ' + script + ' CHECKPOINT;', out, env)
                case['write'][writer] = {'exit': code, 'stderr': stderr.strip()[:500]}
                files[writer] = path
                wal_path = out / f'{label}-wal-{TAGS[writer]}.db'
                code, _, stderr = run(cli, "PRAGMA disable_checkpoint_on_shutdown; SET checkpoint_threshold = '1TB'; "
                                      + attach(wal_path, version) + ' ' + script, out, env)
                case['write'][f'{writer}-wal'] = {'exit': code, 'stderr': stderr.strip()[:500]}
                wal_files[writer] = wal_path
            case['catalog'] = compare_catalog_infos(tool, version, files['rust'], files['cpp'],
                                                    out / f'{label}-catalog.txt')
            case['wal'] = compare_wals(wal_files['rust'], wal_files['cpp'])
            # Each engine opens C++'s file under another name, as its default database (a WAL
            # replays in it), and checkpoints it.
            for stage, source in (('reload', files['cpp']), ('replay', wal_files['cpp'])):
                written = {}
                for writer, cli in engines.items():
                    directory = out / f'{label}-{stage}-C-by-{TAGS[writer]}'
                    directory.mkdir()
                    copy = directory / f'{CATALOG_RELOAD_ALIAS}.db'
                    copy_database(source, copy)
                    result = subprocess.run([str(cli), str(copy), '-csv', '-c',
                                             'CREATE TABLE zz_marker (i INTEGER); FORCE CHECKPOINT;'],
                                            cwd=directory, env=env, capture_output=True, timeout=300)
                    case['write'][f'{stage}:{writer}'] = {
                        'exit': result.returncode, 'stderr': result.stderr.decode(errors='replace').strip()[:500]}
                    written[writer] = copy
                case[stage] = compare_catalog_infos(tool, version, written['rust'], written['cpp'],
                                                    out / f'{label}-{stage}-catalog.txt')
            case['bytes'] = {'identical': None, 'first_difference': None, 'headers_identical': None}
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
                        help='comma-separated subset of expression,plain,gap,nested,trigger,secure,sequence,statistics,catalog,types,'
                             'compression '
                             '(default: all; catalog needs --entries-tool)')
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    env = os.environ.copy()
    env.update(TZ='UTC', DUCKDB_AGENT_MODE='0')
    engines = {'rust': args.rust.resolve(), 'cpp': args.cpp.resolve()}
    tool = args.entries_tool.resolve() if args.entries_tool else None
    selected = (args.cases.split(',') if args.cases
                else ['expression', 'plain', 'gap', 'nested', 'trigger', 'secure', 'sequence', 'statistics', 'types',
                      'compression']
                + (['catalog'] if tool else []))
    cases = []
    if 'expression' in selected:
        cases += expression_cases(engines, out, env, tool)
    if 'plain' in selected:
        cases += plain_cases(engines, out, env)
    if 'gap' in selected:
        cases += gap_cases(engines, out, env)
    if 'nested' in selected:
        cases += nested_cases(engines, out, env, tool)
    if 'trigger' in selected:
        cases += trigger_cases(engines, out, env, tool)
    if 'secure' in selected:
        cases += secure_cases(engines, out, env, tool)
    if 'sequence' in selected:
        cases += sequence_cases(engines, out, env)
    if 'statistics' in selected:
        cases += statistics_cases(engines, out, env)
    if 'catalog' in selected:
        cases += catalog_cases(engines, out, env, tool)
    if 'types' in selected:
        cases += types_cases(engines, out, env)
    if 'compression' in selected:
        cases += compression_cases(engines, out, env)
    report = {'cases': cases}
    (out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')
    for case in report['cases']:
        reads = {k: v for k, v in case['read'].items() if 'agree' in k}
        exits = {k: v['exit'] for k, v in list(case['write'].items()) + list(case['read'].items())
                 if isinstance(v, dict) and v.get('exit')}
        layouts = {k: v['identical'] for k, v in case.items() if 'layout' in k}
        if case['version'].startswith('catalog-'):
            summary = {stage: {key: case[stage][key] for key in ('identical', 'entries', 'differing',
                                                                 'whole_entries_differing') if key in case[stage]}
                       for stage in ('catalog', 'wal', 'reload', 'replay')}
            print(case['version'], json.dumps({'nonzero_exits': exits, **summary}))
            continue
        wal = case.get('wal')
        print(case['version'], json.dumps({'agree': reads, 'nonzero_exits': exits, 'bytes': case['bytes'],
                                           'catalog': case.get('catalog', {}).get('summary'),
                                           'wal': {k: wal[k] for k in ('entries', 'identical')} if wal else None,
                                           'layout': layouts or None}))
    return 0


if __name__ == '__main__':
    sys.exit(main())
