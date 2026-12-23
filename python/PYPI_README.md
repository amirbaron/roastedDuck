# roastedDuck

**An analytical SQL engine, ported to Rust.**

roastedDuck is an independently maintained, MIT-licensed Rust implementation
targeting DuckDB 2.0.1 compatibility. It provides the familiar `duckdb` Python
API backed by the Rust engine. This is a public preview with explicit
[compatibility boundaries](https://amirbaron.github.io/roastedDuck/compatibility/).

[Documentation](https://amirbaron.github.io/roastedDuck/) ·
[Source](https://github.com/amirbaron/roastedDuck) ·
[Issues](https://github.com/amirbaron/roastedDuck/issues) ·
[Benchmark evidence](https://amirbaron.github.io/roastedDuck/benchmarks/)

## Install

Use a fresh virtual environment:

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install roastedduck
```

The **distribution is `roastedduck`**, while the compatibility **import is
`duckdb`**. The official `duckdb` distribution owns the same import namespace;
install the two engines in separate environments. Keep optional packages such
as NumPy, pandas, and PyArrow in the environment where you use them.

## Run a query

```python
import duckdb

with duckdb.connect() as connection:
    result = connection.execute(
        "SELECT category, sum(amount) AS total "
        "FROM (VALUES ('books', 20), ('coffee', 8), ('books', 15)) "
        "AS sales(category, amount) GROUP BY category ORDER BY total DESC"
    ).fetchall()
    assert result == [("books", 35), ("coffee", 8)]
```

Pass a database filename to `duckdb.connect("example.duckdb")` for persistence.
Use parameterized SQL for application values:

```python
with duckdb.connect("example.duckdb") as connection:
    connection.execute("CREATE TABLE IF NOT EXISTS readings(value INTEGER)")
    connection.execute("INSERT INTO readings VALUES (?)", [42])
    print(connection.execute("SELECT sum(value) FROM readings").fetchall())
```

## Versions and platforms

The package follows **duckdb-python 2.0.1**: its Python files, on a native module written in Rust.
`duckdb.__version__` is the version of the installed distribution, `duckdb.__duckdb_version__` the version of
DuckDB it is compatible with, and `duckdb.version()` reports both.

Wheels support CPython **3.11 to 3.15** on **macOS arm64**, **Linux arm64** and **Linux x86_64**. Linux wheels
use the manylinux 2.28 baseline. Windows, Intel Macs, PyPy and free-threaded Python are outside this
preview's scope.

## Compatibility and safety

The recorded engine qualification includes differential SQL/client tests and
bidirectional persistence/WAL checks against the pinned reference. Known
failures, skips, shell differences, and performance outliers remain explicit
in the [compatibility guide](https://amirbaron.github.io/roastedDuck/compatibility/).
Use a copy of existing data when evaluating a different engine. SQL can access
files and configured network resources; it is not an isolation boundary for
untrusted code.

Historical native benchmarks describe their recorded binaries
and workloads; they are not a guarantee for every Python query or later build.

## License and credits

MIT licensed, with retained upstream and third-party notices. The work builds
on DuckDB's algorithms, interfaces, tests, and community engineering. Native
cryptography dependencies may contain non-Rust code.

DuckDB is a trademark of the DuckDB Foundation. roastedDuck is not affiliated
with or endorsed by the Foundation.

## Bundled extensions

roastedDuck ships Rust implementations of DuckDB's most used extensions in the
same wheel. They load by name, need no download, and do not load C++ extension
binaries:

| Extension | What it provides |
| --- | --- |
| `httpfs` | HTTP(S), S3, R2, GCS and HuggingFace reads, S3 writes and globbing, secrets |
| `aws` | AWS credential chains (environment, profiles, SSO, STS, web identity, container and instance metadata) |
| `azure` | Azure Blob and ADLS Gen2 reads, writes and globbing, Azure secrets and identity providers |
| `icu` | ICU collations, time zones and calendars |
| `postgres_scanner` | `ATTACH ... (TYPE postgres)`, `postgres_scan`, `postgres_query` and writes |
| `avro` | Read Avro files with `read_avro` and write them with `COPY ... TO` |
| `excel` | XLSX import and export, worksheet selection, and Excel-style number formatting |
| `fts`, `vss` | Full-text search (BM25) and HNSW vector indexes |
| `quack` | DuckDB's client/server protocol: serve a database over HTTP and attach it elsewhere |

```python
con = duckdb.connect(":memory:")
con.load_extension("httpfs")
con.execute("SELECT count(*) FROM 'https://example.com/data.parquet'")
```

With `autoload_known_extensions` enabled, using a function, file scheme or setting
of one of these extensions loads it. `INSTALL` succeeds offline for them, because
there is nothing to install. Extension compatibility details are listed in the
[compatibility guide](https://amirbaron.github.io/roastedDuck/compatibility/).

### Full-text and vector search

FTS and VSS need no separate packages either:

```python
con = duckdb.connect(":memory:")
con.load_extension("fts")
con.load_extension("vss")
```

Load implementations before executing batches containing their pragmas. FTS uses
ordinary persisted tables and BM25 macros; rebuild its snapshot after document
changes. An HNSW index in a database file needs
`SET hnsw_enable_experimental_persistence = true`, as in DuckDB. See the [extension guide](https://amirbaron.github.io/roastedDuck/extensions/).

### Excel workbooks

```python
con = duckdb.connect(":memory:")
con.load_extension("excel")
con.execute("COPY (SELECT 42 AS id) TO 'report.xlsx' (FORMAT XLSX, HEADER TRUE)")
assert con.execute("SELECT id FROM read_xlsx('report.xlsx')").fetchone() == (42,)
```
