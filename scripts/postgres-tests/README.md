# Tests against a disposable PostgreSQL server

Every script here starts a server of its own below `--out` and stops it at the end. None
connects to a server that already runs, to RDS, Redshift or an OAuth issuer, and none reads the
user's PostgreSQL or AWS configuration.

They need a Python with `cryptography` (for the certificates of the server), and `initdb`,
`pg_ctl` and `psql` of PostgreSQL 17 on the `PATH`. Put `--out` on a volume with space. Raw
results, server logs and the hashes of the inputs stay there, with a `verification.json`; the
exit code is not zero if something differs.

## The tests of the extension

`upstream.py` runs the SQL tests of the pinned `duckdb-postgres` commit as they are. The hashes
in `extensions/postgres_scanner/upstream.json` say which these are.

- `--source` is a checkout of the extension at that commit, without changes.
- `--slt`, `--shim` and `--oracle` are our test runner, the shim that lets it run DuckDB, and
  the DuckDB 2.0.1 shell. `--extension` is DuckDB's `postgres_scanner`, and
  `--dataset-extensions` the directory with its `tpch` and `tpcds`.
- `--engine cpp`, `rust` or `both`; `--file` (repeated) or `--all`.
- `--slow` runs what needs `POSTGRES_TEST_SLOW`; `--all` does so, too.
- `--duckdb-source` is the source of DuckDB 2.0.1, for the answers of TPC-H and TPC-DS.
- `--locale` is that of the databases. What is pushed down depends on it: `C` orders strings as
  DuckDB does, `C.UTF-8` also has the lower case of all letters, `en_US.UTF-8` has another
  order. `remote_pushdown_functions_string.test` and `remote_pushdown_types.test` expect a
  database that knows the lower case of all letters, so they fail with `C` in both engines.

Before each file the database is restored from a template, so no test sees what another left.
The tests run as the owner of the database, who is no superuser. Only
`postgres_binary.test` may read files of the server, and only while it runs. Tests of URIs with
`localhost:5432` need this port to be free.

Tests that need PostGIS, RDS, Redshift or an OAuth issuer are skipped in both engines.

## Comparisons of the two engines

These take `--cli` (our shell), `--oracle`, `--extension` and `--out`, unless it says otherwise.

| Script | What it compares |
| --- | --- |
| `oracle_control.py` | reads, writes, rollback and a join; with `--rust-cli` for our shell |
| `attach_control.py` | attached databases: queries, DDL, COPY, transactions, permissions; `--case NAME` picks one |
| `mutation_control.py` | UPDATE, DELETE, MERGE, ON CONFLICT and ALTER |
| `ddl_control.py`, `metadata_control.py`, `cache_control.py` | indexes and views, metadata, the catalog cache |
| `codec_control.py` | values and types of columns, from tables and queries, in the binary and the text format |
| `scan_control.py`, `unified_scan_control.py`, `parallel_control.py`, `early_scan_control.py` | scans: results, the statements that the server gets, parallel tasks, stopping early |
| `binary_control.py`, `binary_io_control.py`, `hstore_control.py` | binary COPY files and `hstore` |
| `pool_control.py`, `secret_control.py`, `debug_control.py` | the connection pool, secrets, the log of statements |
| `version_control.py` | servers that say they are another version or Redshift, through functions of the test |
| `crl_control.py`, `sasl_control.py`, `oauth_control.py` | certificates and revocation lists, SASL mechanisms, OAuth with a given token |
| `rds_control.py`, `rds_sql_control.py` | IAM tokens at an endpoint of the test |

`sasl_control.py` requires the same mechanism and the same error, apart from the password, which only
roastedDuck hides. It also records how often each engine tries to connect: DuckDB twice, roastedDuck once.

`oauth_control.py` runs `attach_oauth_token.test` of the extension as well with `--slt`,
`--shim` and `--source`.

## Our own parts

| Script | What it tests |
| --- | --- |
| `wire_control.py --probe` | the protocol, with the example `wire_probe` of `crates/postgres`, over TLS |
| `pool_backend_control.py --probe` | the pool, with the example `pool_probe` of `crates/postgres` |
| `interrupt_control.py --probe` | interrupting reads and writes while the server sleeps, with the example `postgres_interrupt_probe` of `crates/roastedduck` |

`crates/roastedduck/tests/postgres.rs` starts a server, too, and compares queries that the
server runs with the same queries on local tables.
