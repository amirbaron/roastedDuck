# Extensions

!!! note "roastedDuck 2.0.1"
    This page describes release 2.0.1, which follows the extensions of DuckDB 2.0.1.
    Quack is new. Several options and functions of the others changed: see
    [what is new](releases.md#201).

## Bundled extensions

| Extension | Load with | Provides |
| --- | --- | --- |
| avro | `LOAD avro;` | `read_avro`, `avro_metadata` and Avro `COPY ... TO` |
| excel | `LOAD excel;` | XLSX import, export and number formatting |
| httpfs | `LOAD httpfs;` | HTTP(S), S3, R2, GCS and HuggingFace (`hf://`) reads; S3 writes and globbing; HTTP and S3 secrets; metadata and connection caching |
| aws | `LOAD aws;` | `PROVIDER credential_chain` for S3 secrets: environment, profiles, processes, SSO, STS assume-role, web identity, container and instance metadata; functions for S3 buckets, S3 Tables and CloudFormation stacks; `ATTACH` of RDS and Redshift databases |
| azure | `LOAD azure;` | `az://`, `azure://`, `abfs://` and `abfss://` reads, writes and globbing; connection strings, SAS, SharedKey and the Azure identity providers |
| icu | `LOAD icu;` | Collations such as `COLLATE de`, time zones, calendars and ICU date functions |
| postgres_scanner | `LOAD postgres;` | `ATTACH ... (TYPE postgres)`, `postgres_query`, `postgres_execute`, queries that run at the server, writes and DDL, pooling, RDS IAM and OAuth tokens |
| fts | `LOAD fts;` | Full-text indexes, BM25 ranking, and phrase, fuzzy, pattern and Boolean searches |
| vss | `LOAD vss;` | HNSW indexes for nearest-neighbor searches and joins |
| quack | `LOAD quack;` | DuckDB's client/server protocol: `quack_serve`, `ATTACH 'quack:...'` and `CONNECT` |

All of them are compiled into normal builds. No extra package, downloaded
extension binary, extension repository or writable extension cache is needed, and
official C++ extension binaries are not used. A fresh database starts with them
installed but not loaded; repeated `LOAD` is safe. Bare `INSTALL` and
`FORCE INSTALL` succeed offline for these names, and `FROM` or `VERSION`
overrides are rejected: upgrade roastedDuck to update them.

`LOAD` with the path of an official DuckDB 2.0.1 file, such as
`httpfs.duckdb_extension`, loads the bundled implementation of the same version.

With `SET autoload_known_extensions=true`, a query that uses a function, file
scheme, secret type or setting of one of these extensions loads it, as in DuckDB.
That includes `SET`, `RESET` and `current_setting()` on an extension setting.

## Avro

Install and load the bundled Avro extension without a download.

```sql
INSTALL avro;
LOAD avro;
COPY (SELECT 1 AS id, 'open' AS status) TO 'events.avro' (FORMAT AVRO);
SELECT * FROM read_avro('events.avro', filename=true);
```

`read_avro` takes a path, a glob or a list of paths. Load `httpfs` for HTTP and S3 paths.
The fields of a top-level record become columns. The first file gives the columns of the
result, and later files match them by name. `union_by_name`, `schema`, `filename`, Hive
partitions and `allow_empty` work as in the Parquet reader. Recursive schemas are not supported.

```sql
-- the schema and other metadata of a file
FROM avro_metadata('events.avro');

COPY events TO 'events.avro' (
    FORMAT avro,
    CODEC 'zstandard',
    ROOT_NAME 'event',
    METADATA {'origin': 'checkout'}
);
```

`COPY ... TO` writes uncompressed blocks unless `CODEC` is `deflate`, `snappy`, `bzip2`, `lzma`
or `zstandard`. The reader accepts all of them. Other options are `ROOT_NAME`, `FIELD_IDS`,
`METADATA`, `SANITIZE_FIELD_NAMES` and `PARTITION_BY`. `COPY ... FROM` does not read Avro: use
`INSERT INTO target SELECT * FROM read_avro(...)`.

[DuckDB's Avro documentation](https://duckdb.org/docs/current/core_extensions/avro).

## Excel workbooks

Load it with `LOAD excel;` or Python's `con.load_extension("excel")`.

```sql
LOAD excel;
COPY (SELECT 42 AS id, 'Paid' AS status)
    TO 'report.xlsx' (FORMAT XLSX, HEADER true, SHEET 'Orders');
SELECT * FROM read_xlsx('report.xlsx', sheet = 'Orders', range = 'A1:B2');
SELECT excel_text(1234.5, '$#,##0.00');
```

Use `FROM 'report.xlsx'` to read the first worksheet with inferred headers and
column types. Use `COPY target FROM 'report.xlsx' (FORMAT XLSX, HEADER true)`
to read into a table with a fixed schema. `read_xlsx` also accepts
`all_varchar`, `ignore_errors`, `empty_as_varchar`, `stop_at_empty` and
`normalize_names`. An explicit range includes blank rows by default. An inferred
range stops at the first empty row by default.

Export creates a workbook with one worksheet. Use `SHEET` to name it and
`SHEET_ROW_LIMIT` to control the row limit. `MODE 'append'` adds a sheet to an
existing workbook and `MODE 'replace'` replaces one; both keep the other sheets:

```sql
COPY refunds TO 'report.xlsx' (FORMAT XLSX, HEADER true, SHEET 'Refunds', MODE 'append');
```

Import supports Office Open XML (`.xlsx`) and uses the cached results of formulas.
`text` is an alias for `excel_text`. Both render numbers, dates and times by a
spreadsheet format code, like DuckDB.

## Remote files

```sql
LOAD httpfs;
SELECT count(*) FROM 'https://example.com/events.parquet';

LOAD aws;
CREATE SECRET s3 (TYPE s3, PROVIDER credential_chain);
SELECT count(*) FROM read_parquet('s3://my-bucket/events/*.parquet');
COPY (SELECT * FROM events) TO 's3://my-bucket/export/events.parquet';
```

Reads use range requests with an adaptive read buffer, and the external file cache
serves repeated reads of unchanged files. `SET force_download=true` downloads whole
files instead. HTTP and S3 errors carry the same text as DuckDB's, including the
region and credential hints for S3.

```sql
LOAD azure;
CREATE SECRET az (TYPE azure, CONNECTION_STRING 'DefaultEndpointsProtocol=https;AccountName=...;AccountKey=...');
SELECT count(*) FROM 'az://container/events/*.parquet';
```

Azure secrets also accept `PROVIDER credential_chain` (environment, workload
identity, managed identity and Azure CLI), `PROVIDER managed_identity`,
`PROVIDER service_principal` and `PROVIDER access_token`. `**` in a path matches any
number of directories, on `az://` and `abfss://` alike.

## PostgreSQL

```sql
LOAD postgres;
ATTACH 'host=localhost dbname=app user=reader' AS pg (TYPE postgres, READ_ONLY);
SELECT * FROM pg.public.orders WHERE created_at > now() - INTERVAL 1 DAY;
SELECT * FROM postgres_query('pg', 'SELECT version()');
```

A query on tables of one server runs there as a whole if it means the same in PostgreSQL's SQL,
so only its result travels. Other queries read the tables with the filters they have, and
run here. `EXPLAIN` shows which it is. `SET pg_enable_remote_pushdown = false` before `ATTACH`
keeps the work here.

```sql
-- runs at the server
SELECT status, count(*), avg(total) FROM pg.public.orders GROUP BY status ORDER BY status;

-- several statements over one connection, such as with a temporary table
SET VARIABLE conn = postgres_pin_connection('pg');
CALL postgres_execute('pg', 'CREATE TEMP TABLE picked AS SELECT 1 AS id', connection = getvariable('conn'));
FROM postgres_query('pg', 'SELECT * FROM picked WHERE id = $1', connection = getvariable('conn'), params := row(1));
SELECT postgres_close_pinned_connection('pg', getvariable('conn'));
```

`FROM postgres_configure_pool(...)` shows and changes the connection pool of an attached database.
`CONNECT pg;` sends every following statement to the server, until `DISCONNECT;`.

DuckDB 2.0 removed `postgres_scan`, `postgres_scan_pushdown`, `postgres_attach` and
`pg_clear_cache`. Use `ATTACH` and `postgres_clear_cache` instead.

The client speaks the PostgreSQL wire protocol in Rust, with TLS (including
`verify-full` and CRLs), SCRAM and channel binding; libpq is not used. Connection
strings, `PG*` environment variables, service and password files, `postgres`
secrets and the `pg_*` settings follow the pinned extension.

## Quack

Quack lets several processes work with one database. One of them serves it over HTTP, and the
others attach it. roastedDuck and DuckDB 2.0.1 can be mixed freely as client and server.

Start a server. It listens until `quack_stop`, or until its database closes:

```sql
CALL quack_serve('quack:localhost', token = 'a long secret');
CREATE TABLE orders AS SELECT 1 AS id, 'open' AS status;
```

Attach it in another process:

```sql
CREATE SECRET (TYPE quack, TOKEN 'a long secret');
ATTACH 'quack:localhost' AS shop;
SELECT * FROM shop.orders;
INSERT INTO shop.orders VALUES (2, 'paid');
```

Tables, views, schemas and transactions of the server work like those of an attached file. A
statement that only reads the server's tables runs there as a whole, so only its result travels.

- `CONNECT shop;` sends every following statement to the server, until `DISCONNECT;`.
- `FROM quack_query('quack:localhost', 'SELECT ...', token := '...')` runs one query without
  `ATTACH`.
- In the shell, `-serve` starts a server, and `-connect quack:localhost` works with one.

Without a `token`, `quack_serve` makes one up and returns it. Whoever has the token can do
everything that the serving process can, also with its files. `quack_authentication_function` and
`quack_authorization_function` name functions that decide for each client and statement.

A server only takes connections from its own machine, over plain HTTP. For others, set
`allow_other_hostname = true`. It then uses HTTPS, with your `ssl_cert_file` and `ssl_key_file`:

```sql
CALL quack_serve('quack:0.0.0.0', allow_other_hostname = true, token = 'a long secret',
    ssl_cert_file = 'server.pem', ssl_key_file = 'private_key.pem');
```

`CALL quack_generate_keys(directory = '.');` makes these two files and returns the certificate's
fingerprint. No authority vouches for the certificate, so clients name the fingerprint:
`ATTACH 'quack:db.example' AS shop (SSL_FINGERPRINT '...')`.

If the connection breaks while a statement runs, the statement fails, but may have run at the server.
It is not sent a second time.

Of two statements that run at the same time over one attached server, the second can end the first.
Attach the server once more for the second.

## Time zones and collations

```sql
LOAD icu;
SET TimeZone = 'Europe/Amsterdam';
SELECT now(), name FROM people ORDER BY name COLLATE de;
```

The ICU data is embedded in the binary.

## What was tested

The SQL tests of each extension, at the version DuckDB 2.0.1 uses, ran unchanged on DuckDB 2.0.1
with its official extension and on roastedDuck. Servers for S3, Azure, PostgreSQL 17 and the
AWS services ran on the same machine.

| Extension | Test files | Pass | Others |
| --- | ---: | ---: | --- |
| avro | 32 | 31 | one needs Linux and was not run |
| azure | 30 | 30 | |
| excel | 36 | 36 | |
| fts | 25 | 22 | two are skipped and one fails, on both engines |
| httpfs | 148 | 137 | nine fail and two are skipped, on both engines |
| postgres_scanner | 199 | 192 | seven are skipped on both engines: they need PostGIS, OAuth, RDS, Redshift or a special build |
| quack | 104 | 104 | |
| vss | 19 | 19 | |

The aws tests that need no account pass, apart from one that also fails with DuckDB. The tests of
icu are part of DuckDB's own SQL tests. Beyond these files, the requests, error messages and
written files of both engines were compared; the results are in the
[engineering record](https://github.com/amirbaron/roastedDuck/blob/main/docs/v2.0-extensions.md).

These are local fixtures, not live AWS, Azure, Google Cloud, Redshift or Aurora
accounts. The remaining differences are listed in the
[compatibility guide](compatibility.md#bundled-extensions).

## FTS and VSS

### Load FTS and VSS

```sql
LOAD fts;
LOAD vss;
```

Both are compiled into normal builds. No extra package, downloaded extension
binary, extension repository, or writable extension cache is needed. They are
installed but initially unloaded in a fresh database instance. Repeated `LOAD`
is safe; applications can execute it during connection initialization. Execute
`LOAD` as a separate startup statement before submitting a batch containing
extension pragmas (or call Python's `load_extension` first).

For scripts that already install first, `INSTALL fts; INSTALL vss;` is supported.
Plain `INSTALL` and `FORCE INSTALL` acknowledge the bundled implementations without
network access and do not load them. Run `LOAD` afterward. Update the engine to
update these implementations: `FROM` and `VERSION` overrides for their bundled
names are rejected with guidance. This bundled policy is intentional; it does not
change installation of other extensions or explicit file paths.

```sql
SELECT extension_name, installed, loaded, install_mode
FROM duckdb_extensions()
WHERE extension_name IN ('fts', 'vss');
```

`install_mode` is `STATICALLY_LINKED`. A fresh application process must load the
implementations again, even when opening an existing FTS database. Extension load
state is not saved into the database file. The same SQL works through the CLI,
Python, Go, Swift, C API, and ADBC when those clients are built with this engine.

Explicit loading is the recommended application startup path. FTS functions such
as `stem` can also autoload after `SET autoload_known_extensions=true`; the
existing global default is unchanged. VSS is outside the pinned autoload allowlist:
use `LOAD vss` explicitly before its functions, settings or HNSW index creation.

### Full-text search

Run this against a new database, either in memory or in a file:

```sql
-- Run against a new database. FTS data can be saved in a database file.
LOAD fts;
CREATE TABLE documents(id INTEGER PRIMARY KEY, body VARCHAR);
INSERT INTO documents VALUES
    (1, 'a red fox running through the forest'),
    (2, 'a blue bird above the ocean');
PRAGMA create_fts_index('documents', 'id', 'body', incremental=true);
SELECT id, body, score
FROM (SELECT *, fts_main_documents.match_bm25(id, 'fox') AS score FROM documents)
WHERE score IS NOT NULL
ORDER BY score DESC, id;
-- Without incremental=true the index is a snapshot, which this refreshes:
-- PRAGMA create_fts_index('documents', 'id', 'body', overwrite=true);
-- PRAGMA drop_fts_index('documents');
```

FTS indexing creates ordinary tables and macros in `fts_main_documents`.
`match_bm25` returns NULL for no match; filter those rows and order scores descending.

With `incremental=true`, triggers keep the index up to date after inserts and deletes. This needs an id
column that is `NOT NULL` or a primary key, and a database file with storage version v2.0.0 or newer.
An `UPDATE` does not change the index: delete the row and insert the new one instead. Other indexes are
a snapshot: rebuild them with `overwrite=true` after changes.

With `layered_search=true`, the index can also find similar words, prefixes, phrases, words near each
other, and patterns:

```sql
PRAGMA create_fts_index('documents', 'id', 'body', overwrite=true, layered_search=true);
FROM fts_main_documents.search_layered_bm25('forst');
FROM fts_main_documents.search_layered_bm25('red fox', query_mode := 'phrase');
FROM fts_main_documents.search_layered_bm25('for*', query_mode := 'wildcard');
LOAD json;
PRAGMA create_fts_boolean_query_macros('documents');
FROM fts_main_documents.search_layered_bm25_query(
    '{"must": [{"query": "fox"}], "must_not": [{"query": "ocean"}]}');
```

The options and macros are those of
[DuckDB's fts extension](https://github.com/duckdb/duckdb-fts/tree/623ee80e0bd5a771347f7dd320915cc3ef2fb965).
roastedDuck and DuckDB 2.0.1 can open, search and change each other's FTS databases.

### Vector search

Run this against a new database:

```sql
-- Run against a new database. A database file also needs:
-- SET hnsw_enable_experimental_persistence = true;
LOAD vss;
CREATE TABLE items(id INTEGER PRIMARY KEY, embedding FLOAT[3]);
INSERT INTO items VALUES (1, [1, 0, 0]), (2, [0, 1, 0]), (3, [0, 0, 1]);
CREATE INDEX items_hnsw ON items USING HNSW(embedding) WITH (metric='cosine');
SET hnsw_ef_search=200;
SELECT id, array_cosine_distance(embedding, [1, 0, 0]::FLOAT[3]) AS distance
FROM items
ORDER BY distance
LIMIT 1;
-- Inspect acceleration with EXPLAIN before the SELECT above.
-- SELECT * FROM pragma_hnsw_index_info();
-- PRAGMA hnsw_compact_index('items_hnsw');
-- DROP INDEX items_hnsw;
```

The column must have the type `FLOAT[N]`, not a list or `DOUBLE[N]`. The metrics are `l2sq` (the
default), `cosine` and `ip`. A query uses the index if it orders by the distance function of that metric
and has a `LIMIT`. HNSW is approximate: a higher `hnsw_ef_search` finds more of the true neighbors and
takes longer. It is a setting of the connection.

The index is also used for searches with a filter, for `min_by`, and for joins that look up the
neighbors of every row:

```sql
SELECT id FROM items WHERE id > 1 ORDER BY array_cosine_distance(embedding, [1, 0, 0]::FLOAT[3]) LIMIT 1;
SELECT min_by(id, array_cosine_distance(embedding, [1, 0, 0]::FLOAT[3]), 2) FROM items;
SELECT a.id, b.id FROM items a, LATERAL (
    SELECT id FROM items i ORDER BY array_cosine_distance(i.embedding, a.embedding) LIMIT 2) b;
```

Rows without a vector (`NULL`) are not in the index, so such a query does not return them.

`EXPLAIN` shows `Hnsw Index Scan` or `Hnsw Index Join` when the index is used. Rows that the transaction
itself added are not in the index yet; they are compared one by one. `pragma_hnsw_index_info()` describes
the indexes, and `PRAGMA hnsw_compact_index('name')` removes deleted rows from one. The macros `vss_join`
and `vss_match` are there too.

An index in a database file needs `SET hnsw_enable_experimental_persistence = true`, as in DuckDB.
roastedDuck and DuckDB 2.0.1 can open, search and change each other's indexes. The whole index is
loaded into memory when it is first used, and a changed index is written again as a whole at a checkpoint.

### Python application startup

```python
import duckdb

con = duckdb.connect(":memory:")
con.load_extension("fts")
con.load_extension("vss")
con.execute("SET hnsw_ef_search=200")
# Execute the SQL examples above through con.execute(...).
con.close()
```

No separate `pip install` for FTS or VSS is needed. Go, Swift, C API and ADBC
applications can execute the same `LOAD` statements as part of startup. These
examples share the engine's SQL contract; this page does not claim a new complete
qualification of every client package or platform.

### Troubleshooting

| Symptom | Action |
| --- | --- |
| Function or HNSW index type is missing | Run `LOAD fts` or `LOAD vss`; check the engine came from a source build containing these implementations. |
| `INSTALL ... FROM ...` or `VERSION ...` is rejected | Use the bundled name with `LOAD`; upgrade roastedDuck to update it. |
| Persistent HNSW creation is rejected | `SET hnsw_enable_experimental_persistence = true` first. |
| FTS results omit new documents | Create the index with `incremental=true`, or rebuild it with `overwrite=true`. |
| HNSW query does not use the index | Check fixed FLOAT dimension, matching distance metric, ORDER BY/LIMIT shape and EXPLAIN. |
| A `.duckdb_extension` file is rejected | Files of extensions that are not bundled, or of another version, contain C++ code for DuckDB itself, which roastedDuck cannot run. Extensions built with DuckDB's stable C API can be loaded. |

## Extension development

These implementations stay in the engine repository, with standalone Rust
algorithm crates and internal engine integration. A separate Git repository would
not create a compatible binary/plugin interface. Maintainers can change index
lifecycle, optimizer hooks and extension code in one reviewed change.

See the [extension inventory and contributor workflow](https://github.com/amirbaron/roastedDuck/tree/main/extensions),
[FTS contract](https://github.com/amirbaron/roastedDuck/blob/main/docs/fts-extension-spec.md),
[VSS contract](https://github.com/amirbaron/roastedDuck/blob/main/docs/vss-extension-spec.md),
and [runnable examples](https://github.com/amirbaron/roastedDuck/tree/main/examples/extensions).
