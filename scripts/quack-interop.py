#!/usr/bin/env python3
"""Check that roastedDuck and DuckDB 2.0.1 speak the same Quack protocol. No packages.

Runs one scenario with every pairing of client and server (DuckDB with DuckDB, DuckDB with
roastedDuck, and so on) and compares what the shells print, statement by statement, with
what DuckDB prints to itself. Exits 1 on any difference.

The servers listen on this machine only, on ports the system chooses.
"""
import argparse
import difflib
import os
from pathlib import Path
import queue
import re
import subprocess
import sys
import tempfile
import threading

# The clients and the server of a pairing. `c` and `d` are two client processes, `s` is the
# server. `{server}` is its address, `{https}` that of its second server, with a certificate
# whose fingerprint is `{fingerprint}`.
SCENARIO = r"""
== a query and its types
c SELECT * FROM quack_query('{server}', 'SELECT 42 AS answer, ''x'' AS s', token := 'secret');
c DESCRIBE FROM quack_query('{server}', 'SELECT * FROM all_types', token := 'secret');
c SELECT * FROM quack_query('{server}', 'SELECT * FROM all_types', token := 'secret');
c SELECT * FROM quack_query('{server}', 'SELECT 1 AS a, 2 AS a', token := 'secret');
c SELECT * FROM quack_query('{server}', 'SELECT 1 WHERE false', token := 'secret');
c SELECT * FROM quack_query('{server}', 'SELECT NULL', token := 'secret');
c SELECT count(*), sum(i), max(s), sum(length(b)), sum(l[1]) FROM quack_query('{server}', 'FROM big', token := 'secret');
c SELECT i, s FROM quack_query('{server}', 'SELECT * FROM big ORDER BY i DESC', token := 'secret') LIMIT 3;

== errors
c SELECT * FROM quack_query('{server}', 'SELECT 1', token := 'wrong');
c SELECT * FROM quack_query('{server}', 'SELECT 1');
c SELECT * FROM quack_query('{server}', 'SELEC 1', token := 'secret');
c SELECT * FROM quack_query('{server}', 'SELECT nothing', token := 'secret');
c SELECT * FROM quack_query('{server}', 'SELECT 1; SELECT 2', token := 'secret');
c SELECT * FROM quack_query('{server}', '', token := 'secret');
c SELECT * FROM quack_query('{server}', 'SELECT CASE WHEN i = 99999 THEN error(''late'') ELSE i END FROM big', token := 'secret');
c SELECT * FROM quack_query(NULL, 'SELECT 1', token := 'secret');
c SELECT * FROM quack_query('{server}', 'SELECT 1', token := 'secret', client_id := 'abc');
c SELECT * FROM quack_query('{server}', 'SELECT 1', token := 'secret', heartbeat_timeout := 0);
c SELECT * FROM quack_query('http://x', 'SELECT 1', token := 'secret');
c ATTACH '{server}' AS q (TOKEN 'wrong');
c ATTACH '{server}' AS q (TOKEN 'secret', NONSENSE 1);
c ATTACH '{server}' AS q (TOKEN 'secret', READ_ONLY);
c ATTACH '{server}' AS q (TOKEN 'secret', DISABLE_SSL true, SSL_FINGERPRINT '00');
c ATTACH '{server}' AS q;

== an attached catalog
c ATTACH '{server}' AS q (TOKEN 'secret', CLIENT_ID 'interop');
c SELECT database_name, path, type, readonly FROM duckdb_databases() WHERE database_name = 'q';
c SELECT schema_name FROM duckdb_schemas() WHERE database_name = 'q' ORDER BY ALL;
c SELECT table_name, estimated_size, column_count, sql FROM duckdb_tables() WHERE database_name = 'q' ORDER BY ALL;
c SELECT table_name, column_name, data_type, is_nullable, column_default FROM duckdb_columns() WHERE database_name = 'q' AND table_name IN ('child', 'parent') ORDER BY table_name, column_index;
c SELECT column_name, data_type FROM duckdb_columns() WHERE database_name = 'q' AND table_name = 'v' ORDER BY column_index;
c SELECT view_name, sql FROM duckdb_views() WHERE database_name = 'q' AND NOT internal ORDER BY ALL;
c SELECT table_name, constraint_type, constraint_text FROM duckdb_constraints() WHERE database_name = 'q' ORDER BY ALL;
c SHOW TABLES FROM q;
c DESCRIBE q.child;
c SELECT * FROM q.parent ORDER BY ALL;
c SELECT * FROM q.v ORDER BY ALL;
c SELECT count(*) FROM q.big;
c SELECT rowid FROM q.parent;
c SELECT * FROM q.missing;
c SELECT q.parent.id, big.s FROM q.parent JOIN q.big ON big.i = parent.id ORDER BY ALL;
c SELECT * FROM (SELECT id FROM q.parent) JOIN (SELECT 1 AS id) USING (id);
c USE q;
c SELECT current_database(), count(*) FROM parent;
c SHOW TABLES;
c USE q.nested.deep;
c SELECT * FROM leaf;
c USE memory;

== changes
c CREATE TABLE q.made(i INTEGER PRIMARY KEY, d DECIMAL(9, 2) DEFAULT 1.5, s VARCHAR NOT NULL);
c INSERT INTO q.made VALUES (1, 2.25, 'a'), (2, DEFAULT, 'b');
c INSERT INTO q.made (i, s) VALUES (3, 'c') RETURNING *;
c INSERT INTO q.made (i, s) VALUES (3, 'again');
c INSERT INTO q.made (i, s) VALUES (4, NULL);
c INSERT INTO q.made (i, s) VALUES (3, 'over') ON CONFLICT DO UPDATE SET s = excluded.s;
c UPDATE q.made SET s = s || '!' WHERE i < 3;
c UPDATE q.made SET s = 'z' WHERE i = 1 RETURNING i, s;
c DELETE FROM q.made WHERE i = 2 RETURNING *;
c MERGE INTO q.made USING (SELECT 1 AS i, 'merged' AS s) AS n ON made.i = n.i WHEN MATCHED THEN UPDATE SET s = n.s;
c SELECT * FROM q.made ORDER BY ALL;
c CREATE TABLE q.made(i INTEGER);
c CREATE TABLE IF NOT EXISTS q.made(i INTEGER);
c ALTER TABLE q.made ADD COLUMN n INTEGER;
c ALTER TABLE q.made RENAME TO renamed;
c SELECT * FROM q.renamed ORDER BY ALL;
c CREATE VIEW q.vv AS SELECT i, s FROM q.renamed;
c SELECT * FROM q.vv ORDER BY ALL;
c CREATE INDEX idx ON q.renamed(s);
c DROP VIEW q.vv;
c DROP TABLE q.renamed;
c DROP TABLE q.renamed;
c DROP TABLE IF EXISTS q.renamed;
c CREATE SCHEMA q.more;
c CREATE TABLE q.more.t AS SELECT 1 AS i;
c DROP SCHEMA q.more;
c DROP SCHEMA q.more CASCADE;
s SELECT table_name FROM duckdb_tables() ORDER BY ALL;

== rows of the client
c CREATE TABLE local AS SELECT i, i::VARCHAR AS s, CASE WHEN i % 3 = 0 THEN NULL ELSE i * 0.5 END AS d, [i, NULL] AS l, {'a': i, 'b': 'x' || i} AS st FROM range(250000) r(i);
c CREATE TABLE q.copied AS FROM local;
s SELECT count(*), sum(i), sum(d), max(s), sum(l[1]), max(st) FROM copied;
c INSERT INTO q.copied SELECT i + 1000000, s, d, l, st FROM local WHERE i < 100000;
s SELECT count(*), sum(i), sum(d), max(s), sum(l[1]), max(st) FROM copied;
c INSERT INTO q.copied (s, i) SELECT s, i FROM local LIMIT 5;
c INSERT INTO q.parent SELECT i, 'dup' FROM local WHERE i < 3;
c CREATE OR REPLACE TABLE q.types AS SELECT * EXCLUDE (small_enum, medium_enum, large_enum) FROM test_all_types();
s SELECT * FROM types;
c COPY q.parent TO '{scratch}/parent.csv';
c DELETE FROM q.child;
c DELETE FROM q.parent;
c COPY q.parent FROM '{scratch}/parent.csv';
c SELECT * FROM q.parent ORDER BY ALL;
c COPY FROM DATABASE q TO memory;

== transactions
c BEGIN;
c INSERT INTO q.parent VALUES (100, 'not kept');
c SELECT count(*) FROM q.parent;
d SELECT * FROM quack_query('{server}', 'SELECT count(*) FROM parent', token := 'secret');
c ROLLBACK;
c SELECT count(*) FROM q.parent;
c BEGIN;
c CREATE TABLE q.in_transaction AS SELECT 7 AS i;
c SELECT * FROM q.in_transaction;
c SELECT * FROM q.nothing_here;
c SELECT * FROM q.in_transaction;
c COMMIT;
c SELECT * FROM q.in_transaction;
c BEGIN;
c INSERT INTO q.parent SELECT i, 'kept' FROM local WHERE i BETWEEN 200 AND 202;
c COMMIT;
d SELECT * FROM quack_query('{server}', 'SELECT count(*) FROM parent', token := 'secret');

== prepared statements
c PREPARE query AS SELECT * FROM q.parent WHERE id >= $1 ORDER BY ALL;
c EXECUTE query(201);
c EXECUTE query(202);
c EXECUTE query('x');
c PREPARE change AS INSERT INTO q.parent VALUES ($1, $2);
c EXECUTE change(300, 'prepared');
c EXECUTE change(301, 'again');
c PREPARE once AS INSERT INTO q.parent VALUES (400, 'once');
c EXECUTE once;
c SELECT * FROM q.parent WHERE id >= 300 ORDER BY ALL;
c PREPARE raw AS SELECT * FROM quack_query('{server}', 'SELECT 5 AS i', token := 'secret');
c EXECUTE raw;

== what the server is sent
c EXPLAIN SELECT id FROM q.parent WHERE id = 1;
c EXPLAIN INSERT INTO q.parent SELECT i::INTEGER, s FROM local;
c SELECT * FROM q.query('SELECT current_database() IS NOT NULL AS known');
c SELECT * FROM quack_query_by_name('q', 'SELECT 1 AS one');
c SELECT * FROM quack_query_by_name('nobody', 'SELECT 1 AS one');
c SELECT * FROM quack_query_by_name('memory', 'SELECT 1 AS one');

== connected
c CONNECT q;
c SELECT 42 AS there;
c CREATE TABLE there(i INTEGER);
c INSERT INTO there VALUES (1), (2);
c SELECT count(*) FROM there;
c CREATE GRANT;
c SET VARIABLE kept = 5;
c SELECT getvariable('kept');
c DISCONNECT;
c SELECT getvariable('kept');
c DISCONNECT;
c CONNECT memory;
c CONNECT nobody;
c CONNECT '{server}' (TOKEN 'secret');
c SELECT count(*) FROM there;
c DROP TABLE there;
c DISCONNECT;

== functions and settings
c SELECT length(quack_connection_id('q'));
c SELECT quack_connection_id('memory');
c CALL quack_clear_cache();
c SELECT quack_uri_parser('quack:example.com:1234', true);
s SELECT * EXCLUDE (listen_uri, listen_url, port) FROM quack_server_list() ORDER BY ALL;
s SELECT client_id, state FROM quack_active_connections() ORDER BY ALL;
c SELECT * FROM quack_query('{server}', 'SELECT user, client_id FROM whoami()', token := 'secret', client_id := 'tester');
b SELECT name, CASE WHEN name IN ('quack_default_client_id', 'quack_loaded_at_us') THEN 'its own' ELSE value END, description, input_type, scope, aliases FROM duckdb_settings() WHERE name LIKE 'quack%' ORDER BY name;
b SELECT function_name, function_type, parameters, parameter_types, return_type, varargs, description FROM duckdb_functions() WHERE function_name LIKE '%quack%' OR function_name = 'whoami' ORDER BY ALL;
b SELECT extension_name, loaded, installed, description, aliases FROM duckdb_extensions() WHERE extension_name = 'quack';
b SET quack_default_heartbeat_timeout = 0;
b SET quack_fetch_batch_chunks = 0;
b SET GLOBAL quack_result_ttl = -1;
b SELECT unnest(logging_type_name) FROM (SELECT 'Quack' AS logging_type_name);

== secrets
c CREATE SECRET here (TYPE quack, TOKEN 'secret', SCOPE '{server}');
c SELECT name, type, provider, persistent, secret_string FROM duckdb_secrets();
c ATTACH '{server}' AS by_secret;
c SELECT count(*) FROM by_secret.parent;
c DETACH by_secret;
c ATTACH '{server}' AS named (SECRET here);
c DETACH named;
c ATTACH '{server}' AS named (SECRET nobody);
c ATTACH '{server}' AS named (SECRET here, TOKEN 'secret');
c DROP SECRET here;
c CREATE SECRET (TYPE quack, NONSENSE 'x');
c CREATE SECRET (TYPE quack);

== TLS
c SELECT * FROM quack_query('{https}', 'SELECT 1 AS over_tls', token := 'secret', ssl_fingerprint := '{fingerprint}');
c ATTACH '{https}' AS tls (TOKEN 'secret', SSL_FINGERPRINT '{fingerprint}');
c SELECT count(*), sum(i) FROM tls.big;
c CREATE TABLE tls.over_tls AS SELECT i, s FROM local;
c SELECT count(*), max(s) FROM tls.over_tls;
c DETACH tls;
c SELECT * FROM quack_query('{https}', 'SELECT 1', token := 'secret', ssl_fingerprint := '{other_fingerprint}');
c SELECT * FROM quack_query('{https}', 'SELECT 1', token := 'secret', ssl_fingerprint := 'xyz');

== results kept for reconnects
s SET GLOBAL quack_enable_reconnects = true;
c SELECT count(*), sum(i) FROM q.big;
s SELECT count(cached_rows) > 0 FROM quack_active_connections();
c SET quack_enable_reconnects = true;
c SELECT count(*), sum(i) FROM q.big;
s SELECT count(cached_rows) FROM quack_active_connections();
s SET GLOBAL quack_enable_reconnects = false;

== attaching
c ATTACH '{server}' AS a (TOKEN 'secret');
c ATTACH '{server}' AS a (TOKEN 'secret');
c ATTACH IF NOT EXISTS '{server}' AS a (TOKEN 'secret');
c ATTACH IF NOT EXISTS '{https}' AS a (TOKEN 'secret');
s SELECT count(*) FROM quack_active_connections();
c ATTACH OR REPLACE '{server}' AS a (TOKEN 'secret');
s SELECT count(*) FROM quack_active_connections();
c ATTACH OR REPLACE '{server}' AS a (TOKEN 'wrong');
c SELECT count(*) FROM a.parent;
c ATTACH OR REPLACE ':memory:' AS a;
s SELECT count(*) FROM quack_active_connections();
c ATTACH OR REPLACE '{server}' AS a (TOKEN 'secret', TYPE quack);
c ATTACH '{server}' AS a2 (TOKEN 'secret', TYPE duckdb);
c ATTACH 'nonsense' AS a2 (TOKEN 'secret', TYPE quack);
c SELECT database_name FROM duckdb_databases() WHERE NOT internal ORDER BY ALL;
c USE a;
c DETACH a;
c USE memory;
c DETACH a;
c ATTACH '{server}' AS a (TOKEN 'secret', CLIENT_ID NULL);
c ATTACH '{server}' AS a (TOKEN NULL);
c ATTACH '{server}' AS a (TOKEN 'secret', HEARTBEAT_TIMEOUT 0);
c ATTACH '{server}' AS a (TOKEN 'secret', HEARTBEAT_TIMEOUT 'x');
c ATTACH '{server}' AS a (TOKEN 'secret', HEARTBEAT_TIMEOUT 7, CLIENT_ID 'someone', DISABLE_SSL true);
c ALTER DATABASE a RENAME TO r;
c SELECT count(*) FROM r.parent;
c CHECKPOINT r;
c CHECKPOINT;
c FORCE CHECKPOINT r;
c VACUUM r.parent;
c ANALYZE r.parent;
c COMMENT ON DATABASE r IS 'x';
c EXPORT DATABASE r TO '{scratch}/ex';
c DETACH r;

== descriptions of a server
c SELECT count(*) FROM q.parent WHERE id > 1;
c SELECT * FROM pragma_metadata_info('q');
c PRAGMA table_info('q.parent');
c PRAGMA show('q.parent');
c DESCRIBE q.parent;
c SHOW TABLES FROM q;
c SUMMARIZE q.parent;
c FROM pragma_storage_info('q.parent');
c SELECT * FROM q.information_schema.tables;
c SELECT * FROM information_schema.columns WHERE table_name = 'parent' AND table_catalog = 'q';
c SELECT constraint_name, constraint_type, constraint_text, constraint_column_names, referenced_table, referenced_column_names FROM duckdb_constraints() WHERE database_name='q' ORDER BY ALL;

== more DDL
c CREATE TABLE q.t1(i INTEGER, j AS (i + 1), s VARCHAR DEFAULT 'a' || 'b', UNIQUE(i));
c INSERT INTO q.t1(i) VALUES (1), (2);
c FROM q.t1;
c SELECT sql FROM duckdb_tables() WHERE table_name='t1';
c ALTER TABLE q.t1 ADD COLUMN k INTEGER DEFAULT 5;
c ALTER TABLE q.t1 RENAME TO t2;
c ALTER TABLE q.t2 RENAME COLUMN k TO l;
c ALTER TABLE q.t2 ALTER l SET NOT NULL;
c ALTER TABLE q.t2 DROP l;
c FROM q.t2;
c CREATE INDEX ix ON q.t2(i);
c CREATE SEQUENCE q.sq;
c CREATE TYPE q.ty AS ENUM ('a');
c CREATE MACRO q.m(a) AS a + 1;
c CREATE OR REPLACE TABLE q.t2 AS SELECT 7 AS z;
c CREATE TABLE IF NOT EXISTS q.t2 AS SELECT 8 AS z;
c CREATE TABLE q.t2(i INTEGER);
c CREATE TEMP TABLE q.t9(i INTEGER);
c FROM q.t2;
c CREATE OR REPLACE VIEW q.vw AS SELECT * FROM q.t2;
c FROM q.vw;
c CREATE VIEW q.vw AS SELECT 1;
c DROP VIEW q.vw;
c DROP TABLE q.vw;
c DROP TABLE IF EXISTS q.vw;
c COMMENT ON TABLE q.t2 IS 'hello';
c SELECT comment FROM duckdb_tables() WHERE table_name='t2';
c CREATE SCHEMA q.sch;
c CREATE TABLE q.sch.a(i INTEGER);
c DROP SCHEMA q.sch;
c DROP SCHEMA q.sch CASCADE;
c DROP TABLE q.t2;
c TRUNCATE q.child;
c FROM q.nothing;
c SELECT nothing FROM q.parent;
c CREATE TRIGGER trg AFTER INSERT ON q.parent FOR EACH STATEMENT INSERT INTO q.child VALUES (1, 1);

== queries that go to the server whole or in part
c CREATE TABLE loc AS SELECT i::INTEGER AS id, 'l' || i AS name FROM range(5) r(i);
c EXPLAIN SELECT count(*) FROM q.parent;
c EXPLAIN SELECT p.name, sum(amount) FROM q.parent p JOIN q.child c USING (id) GROUP BY ALL ORDER BY ALL LIMIT 2;
c EXPLAIN SELECT * FROM q.parent p JOIN loc USING (id);
c SELECT * FROM q.parent p JOIN loc USING (id) ORDER BY ALL;
c EXPLAIN SELECT * FROM q.parent WHERE id IN (SELECT id FROM loc);
c SELECT * FROM q.parent WHERE id IN (SELECT id FROM loc) ORDER BY ALL;
c EXPLAIN SELECT random() < 2, * FROM q.parent;
c EXPLAIN SELECT now() IS NOT NULL, * FROM q.parent;
c EXPLAIN SELECT current_schema(), current_database(), * FROM q.parent;
c SELECT current_schema(), current_database(), * FROM q.parent ORDER BY ALL;
c EXPLAIN SELECT getvariable('x'), * FROM q.parent;
c SELECT getvariable('x'), * FROM q.parent ORDER BY ALL;
c CREATE MACRO plus(a) AS a + 1;
c EXPLAIN SELECT plus(id) FROM q.parent;
c SELECT plus(id) FROM q.parent ORDER BY ALL;
c CREATE FUNCTION tm(a) AS TABLE SELECT a AS b;
c SELECT * FROM q.parent, tm(1) ORDER BY ALL;
c EXPLAIN WITH x AS (SELECT * FROM q.parent) SELECT * FROM x a, x b WHERE a.id < b.id;
c WITH x AS (SELECT * FROM q.parent) SELECT * FROM x a, x b WHERE a.id < b.id ORDER BY ALL;
c WITH x AS MATERIALIZED (SELECT * FROM q.parent) SELECT * FROM x a, x b WHERE a.id < b.id ORDER BY ALL;
c WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 3) SELECT * FROM t, q.parent ORDER BY ALL;
c EXPLAIN SELECT id, row_number() OVER (ORDER BY id) FROM q.parent;
c SELECT id, row_number() OVER (ORDER BY id DESC) r FROM q.parent ORDER BY ALL;
c SELECT * FROM q.parent UNION ALL SELECT * FROM loc ORDER BY ALL;
c SELECT * FROM q.parent EXCEPT SELECT * FROM q.parent WHERE id = 1 ORDER BY ALL;
c EXPLAIN SELECT * FROM q.parent UNION ALL SELECT * FROM q.parent;
c SELECT (SELECT max(id) FROM q.parent) AS m, * FROM loc ORDER BY ALL;
c SELECT * FROM loc WHERE EXISTS (SELECT 1 FROM q.parent p WHERE p.id = loc.id) ORDER BY ALL;
c SELECT * FROM loc, LATERAL (SELECT p.name AS n FROM q.parent p WHERE p.id = loc.id) ORDER BY ALL;
c PIVOT q.parent ON id USING first(name);
c UNPIVOT (SELECT id, id + 1 AS j FROM q.parent) ON id, j;
c SELECT * FROM q.parent TABLESAMPLE 100%;
c SELECT count(*) FROM (SELECT * FROM q.parent USING SAMPLE 3 ROWS);
c SELECT list(id ORDER BY id DESC) FROM q.parent;
c SELECT * FROM q.parent ORDER BY id DESC LIMIT 1 OFFSET 1;
c SELECT DISTINCT ON (id % 2) id FROM q.parent ORDER BY id;
c SELECT id, name, COLUMNS('n.*') FROM q.parent ORDER BY ALL;
c SELECT q.parent.id, parent.name FROM q.parent ORDER BY ALL;
c SELECT q.main.parent.id FROM q.main.parent ORDER BY ALL;
c SELECT parent FROM q.parent ORDER BY ALL;
c SELECT rowid FROM q.parent;
c SELECT rowid, id FROM q.parent ORDER BY id;
c SELECT * FROM q.parent AS OF (VERSION => 1);
c SELECT ? + id FROM q.parent;
c SELECT id::VARCHAR || '{server}' = '' FROM q.parent;
c SELECT i, l[2] FROM q.big WHERE i BETWEEN 5 AND 7 ORDER BY i;
c SELECT quantile_cont(i, 0.5), approx_count_distinct(i) > 0 FROM q.big;
c SELECT sum(i) FROM q.big WHERE s LIKE 'row 1%';
c EXPLAIN (FORMAT json) SELECT id FROM q.parent WHERE id = 1;
c SELECT 'sq''uote' AS "we""ird", id FROM q.parent WHERE name = 'one';
c SELECT DATE '2020-01-01' + INTERVAL 1 DAY, TIMESTAMP '2020-01-01 01:02:03', [1,2], {'a': 1}, MAP {'k': 2}, 1.50, 1e10, 'x'::BLOB, id FROM q.parent WHERE id=1;

== changes from the client
c INSERT INTO q.parent BY NAME SELECT 'n' AS name, 50 AS id;
c INSERT INTO q.parent (id) VALUES (51);
c INSERT INTO q.parent VALUES (52, DEFAULT);
c INSERT INTO q.parent VALUES (1, 'dup');
c INSERT OR IGNORE INTO q.parent VALUES (1, 'dup');
c INSERT OR REPLACE INTO q.parent VALUES (50, 'replaced');
c INSERT INTO q.parent VALUES (50, 'c') ON CONFLICT (id) DO UPDATE SET name = excluded.name || 'x' RETURNING *;
c INSERT INTO q.parent SELECT id + 100, name FROM loc RETURNING id, name;
c INSERT INTO q.parent SELECT id + 200, name FROM loc;
c INSERT OR IGNORE INTO q.parent SELECT id + 200, name FROM loc;
c INSERT INTO q.parent SELECT id + 300, name FROM q.parent WHERE id < 3;
c INSERT INTO q.parent SELECT p.id + 400, loc.name FROM q.parent p JOIN loc USING (id);
c UPDATE q.parent SET name = 'u' WHERE id = 50 RETURNING *;
c UPDATE q.parent SET name = loc.name FROM loc WHERE loc.id = parent.id;
c DELETE FROM q.parent WHERE id = 50 RETURNING id;
c DELETE FROM q.parent USING loc WHERE loc.id + 200 = parent.id;
c DELETE FROM q.parent WHERE id IN (SELECT id + 100 FROM loc);
c MERGE INTO q.parent USING (SELECT 51 AS id, 'm' AS name) s ON s.id = parent.id WHEN MATCHED THEN UPDATE SET name = s.name WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.name) RETURNING merge_action, id, name;
c MERGE INTO q.parent USING loc s ON s.id = parent.id WHEN MATCHED THEN DELETE;
c SELECT * FROM q.parent ORDER BY ALL;
c WITH d AS (DELETE FROM q.parent WHERE id = 51 RETURNING id) SELECT * FROM d;
c INSERT INTO loc SELECT * FROM q.parent;
c UPDATE loc SET name = p.name FROM q.parent p WHERE p.id = loc.id;
c SELECT * FROM loc ORDER BY ALL;
c CREATE TABLE q.made AS SELECT * FROM loc;
c CREATE TABLE q.made2 AS SELECT * FROM q.made;
c CREATE TABLE made3 AS SELECT * FROM q.made2;
c SELECT (SELECT count(*) FROM q.made), (SELECT count(*) FROM q.made2), (SELECT count(*) FROM made3);
c COPY (SELECT * FROM q.made) TO '{scratch}/m.parquet';
c COPY q.made2 FROM '{scratch}/m.parquet';
c INSERT INTO q.made2 FROM '{scratch}/m.parquet';
c SELECT count(*) FROM q.made2;
c CREATE TABLE q.types AS SELECT * FROM test_all_types();
c SELECT count(*) FROM (FROM q.types EXCEPT ALL FROM test_all_types());

== conflicts and merges with local rows
c INSERT INTO q.parent SELECT id, name FROM loc ON CONFLICT (id) DO NOTHING;
c INSERT INTO q.parent SELECT id, name FROM loc ON CONFLICT (nope) DO NOTHING;
c INSERT INTO q.parent SELECT id, name FROM loc ON CONFLICT DO UPDATE SET name = 'x';
c INSERT INTO q.parent SELECT id, name FROM loc ON CONFLICT (id) DO UPDATE SET name = 'x';
c INSERT OR REPLACE INTO q.parent SELECT id, name FROM loc;
c INSERT OR IGNORE INTO q.big SELECT id, name, NULL, NULL FROM loc;
c MERGE INTO q.parent USING loc s ON s.id = parent.id WHEN MATCHED THEN UPDATE SET name = 'x';
c MERGE INTO q.parent USING loc s ON s.id = parent.id WHEN NOT MATCHED THEN INSERT;
c MERGE INTO q.parent USING loc s ON s.id = parent.id WHEN MATCHED THEN DO NOTHING;
c MERGE INTO q.parent USING loc s ON s.id = parent.id WHEN MATCHED THEN DELETE RETURNING *;
c UPDATE q.parent SET name = loc.name FROM loc WHERE loc.id = parent.id RETURNING *;
c DELETE FROM q.parent USING loc WHERE loc.id = parent.id RETURNING *;
c UPDATE q.v SET name = 'x' FROM loc;
c DELETE FROM q.v USING loc;
c INSERT INTO q.v SELECT * FROM loc;
c INSERT INTO q.v VALUES (1, 'x');
c EXPLAIN INSERT INTO q.parent SELECT id, name FROM loc ON CONFLICT (id) DO NOTHING;

== transactions of both sides
c BEGIN;
c INSERT INTO q.made VALUES (1000, 'tx');
c SELECT count(*) FROM q.made;
d SELECT 1;
s SELECT count(*) FROM made;
c INSERT INTO loc VALUES (1, 'both');
c ROLLBACK;
c SELECT count(*) FROM q.made;
c BEGIN;
c CREATE TABLE q.intx(i INTEGER);
c INSERT INTO q.intx VALUES (1);
c FROM q.intx;
c ROLLBACK;
c FROM q.intx;
c BEGIN;
c SELECT * FROM q.query('SELECT error(''boom'')');
c SELECT 1;
c ROLLBACK;
c BEGIN TRANSACTION READ ONLY;
c INSERT INTO q.made VALUES (1, 'x');
c ROLLBACK;
c BEGIN;
c INSERT INTO q.made VALUES (1000, 'tx');
c COMMIT;
s SELECT count(*) FROM made;
c BEGIN;
c INSERT INTO q.parent VALUES (77, 'a');
c INSERT INTO q.parent VALUES (77, 'b');
c COMMIT;
c SELECT count(*) FROM q.parent WHERE id = 77;

== the end
c DETACH q;
s SELECT count(*) FROM quack_active_connections();
s SELECT * FROM quack_stop('{server}');
s SELECT * FROM quack_stop('{server}');
c ATTACH '{server}' AS q (TOKEN 'secret');
"""

# What roastedDuck prints as a client where DuckDB does less. conformance/divergences.md has the
# reasons.
ON_PURPOSE = {
    # DuckDB lists views of a server but not their columns.
    "c SELECT column_name, data_type FROM duckdb_columns() WHERE database_name = 'q' AND table_name = 'v' "
    'ORDER BY column_index;': 'column_name|data_type\nid|INTEGER\nname|VARCHAR\n',
    # DuckDB has no plan for more than one scan of a server in a statement that writes.
    'c COPY FROM DATABASE q TO memory;': '',
}

SETUP = """
SET memory_limit = '2GB';
SET threads = 4;
CREATE TABLE big AS SELECT i, 'row ' || i AS s, ('b' || i)::BLOB AS b, [i, i + 1] AS l FROM range(100000) r(i);
CREATE TABLE all_types AS FROM test_all_types();
CREATE TABLE parent(id INTEGER PRIMARY KEY, name VARCHAR DEFAULT 'none');
INSERT INTO parent VALUES (1, 'one'), (2, 'two'), (3, NULL);
CREATE TABLE child(id INTEGER REFERENCES parent(id), amount DECIMAL(10, 2) CHECK (amount > 0));
INSERT INTO child VALUES (1, 10.5), (2, 0.25);
CREATE VIEW v AS SELECT id, name FROM parent WHERE id < 3;
CREATE SCHEMA nested;
CREATE SCHEMA nested.deep;
CREATE TABLE nested.deep.leaf AS SELECT 'green' AS colour;
"""

END = '---END---'


class Shell:
    """A shell that runs one statement at a time."""

    def __init__(self, engine, home):
        env = {**os.environ, 'HOME': str(home), 'TZ': 'UTC', 'NO_COLOR': '1'}
        self.process = subprocess.Popen(engine.command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=subprocess.STDOUT, env=env, text=True, encoding='utf-8')
        self.lines = queue.Queue()
        threading.Thread(target=self.read, daemon=True).start()
        self.run(engine.setup)

    def read(self):
        for line in self.process.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def run(self, sql, seconds=60):
        self.process.stdin.write(f'{sql}\n.print {END}\n')
        self.process.stdin.flush()
        printed = []
        while True:
            try:
                line = self.lines.get(timeout=seconds)
            except queue.Empty:
                self.process.kill()
                return ''.join(printed) + 'TIMEOUT'
            if line is None:
                return ''.join(printed) + 'THE SHELL ENDED'
            if line.rstrip('\n') == END:
                return ''.join(printed)
            printed.append(line)

    def close(self):
        self.process.stdin.close()
        try:
            return self.process.wait(timeout=20)
        except subprocess.TimeoutExpired:
            self.process.kill()
            return 'did not end'


class Engine:
    def __init__(self, name, command, setup):
        self.name = name
        self.command = command
        self.setup = setup


def quote(path):
    return "'" + str(path).replace("'", "''") + "'"


def serve(shell, options=''):
    shell.run(f"SET VARIABLE uri = (SELECT listen_uri FROM quack_serve('quack:127.0.0.1:0', token := 'secret'{options}));")
    return shell.run("SELECT getvariable('uri');").split('\n')[1]


def run_pairing(client, server, scratch):
    """The output of every statement."""
    scratch.mkdir()
    shells = {}
    try:
        shells = {name: Shell(engine, scratch) for name, engine in (('s', server), ('c', client), ('d', client))}
        problems = shells['s'].run(SETUP)
        names = {'server': serve(shells['s']), 'https': serve(shells['s'], ', disable_ssl := false'),
                 'scratch': str(scratch)}
        names['fingerprint'] = shells['s'].run(
            "SELECT info['ssl_fingerprint'] FROM quack_server_list() WHERE info['ssl'] = 'true';").split('\n')[1]
        names['other_fingerprint'] = ('1' if names['fingerprint'][0] == '0' else '0') + names['fingerprint'][1:]
        results = [('setup', problems)]
        section = ''
        for line in SCENARIO.strip().split('\n'):
            if line.startswith('=='):
                section = line[3:]
            elif line:
                who, sql = line.split(' ', 1)
                for name, value in names.items():
                    sql = sql.replace('{' + name + '}', value)
                # `b`: something the client and the server each know.
                outputs = [shells[name].run(sql) for name in ('cs' if who == 'b' else who)]
                results.append((f'{section}: {line}', normalize('\n'.join(outputs), names)))
        for name in 'cds':
            results.append((f'the end of {name}', str(shells.pop(name).close())))
        return results
    finally:
        for shell in shells.values():
            shell.process.kill()


def normalize(text, names):
    """Without what differs from run to run."""
    for name, value in names.items():
        text = text.replace(value.removeprefix('quack:'), f'<{name}>')
    text = re.sub(r'\b[0-9A-F]{32}\b', '<id>', text)
    return re.sub(r'__connect_[0-9a-f-]+', '__connect_<uuid>', text)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--rust', required=True, help="roastedDuck's shell")
    parser.add_argument('--cpp', required=True, help="DuckDB 2.0.1's shell")
    parser.add_argument('--cpp-extensions', required=True, help='the directory with its extensions')
    parser.add_argument('--out', type=Path, help='keep the output of every pairing in this directory')
    args = parser.parse_args()
    rust = Engine('roastedDuck', [args.rust, '-list'], "LOAD quack; SET memory_limit = '2GB'; SET threads = 4;")
    cpp = Engine('DuckDB', [args.cpp, '-unsigned', '-no-agent', '-list'],
                 f"SET extension_directories = [{quote(args.cpp_extensions)}]; LOAD quack; "
                 "SET memory_limit = '2GB'; SET threads = 4;")
    failures = 0
    with tempfile.TemporaryDirectory(prefix='quack-interop-') as directory:
        expected = None
        for number, (client, server) in enumerate([(cpp, cpp), (rust, cpp), (cpp, rust), (rust, rust)]):
            title = f'client {client.name}, server {server.name}'
            results = run_pairing(client, server, Path(directory) / str(number))
            if args.out:
                args.out.mkdir(parents=True, exist_ok=True)
                text = ''.join(f'### {statement}\n{output}\n' for statement, output in results)
                (args.out / f'{client.name}-{server.name}.txt').write_text(text)
            if expected is None:
                expected = results
                print(f'{title}: {len(results)} results to compare with')
                continue
            different = []
            for (statement, wanted), (_, got) in zip(expected, results, strict=True):
                if client is rust:
                    wanted = ON_PURPOSE.get(statement.partition(': ')[2], wanted)
                if got != wanted:
                    different.append((statement, wanted, got))
            failures += len(different)
            print(f'{title}: {len(results) - len(different)} of {len(results)} the same')
            for statement, wanted, got in different:
                print(f'\n  {statement}')
                for line in list(difflib.unified_diff(wanted.split('\n'), got.split('\n'), n=0))[2:]:
                    print('    ' + (line if len(line) < 300 else line[:300] + '...'))
    return 1 if failures else 0


if __name__ == '__main__':
    sys.exit(main())
