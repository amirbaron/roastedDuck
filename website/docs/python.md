# Python

The `roastedduck` wheel provides the familiar `duckdb` import on the Rust engine.
[Install it from PyPI](install.md#python) in a fresh virtual environment with
`python -m pip install roastedduck`.

```python
import duckdb

with duckdb.connect("example.duckdb") as connection:
    connection.execute("CREATE TABLE IF NOT EXISTS readings(value INTEGER)")
    connection.execute("INSERT INTO readings VALUES (?)", [42])
    print(connection.execute("SELECT sum(value) FROM readings").fetchall())
```

This page describes version 2.0.1, which follows duckdb-python 2.0.1. Its
[release notes](https://github.com/duckdb/duckdb-python/releases) list what changed from 1.5 and which
names were removed.

## The same package on another engine

The Python files are those of duckdb-python 2.0.1: relations, expressions, the Spark API, the Polars
integration, type stubs and the ADBC driver `adbc_driver_duckdb`. Only the native module below them is
new. Do not install the official `duckdb` package in the same environment, because both provide
`import duckdb`.

## Versions

```python
from importlib.metadata import version
import duckdb

version("roastedduck")       # the installed distribution
duckdb.__version__           # the same
duckdb.__duckdb_version__    # the DuckDB version it is compatible with
duckdb.build_info()          # both, and the commit of the engine
```

## Supported Pythons and platforms

CPython 3.11 to 3.15 on macOS arm64 and on Linux arm64 and x86_64. One wheel serves Python 3.12 and every
later version (`cp312-abi3`), and one serves 3.11. Free-threaded builds of Python, PyPy and Windows are
not supported.

## Optional packages

Install NumPy, pandas, Polars, PyArrow or fsspec when your application uses them. `pip install
"roastedduck[all]"` installs those that the package can use.

## Bundled extensions

The [extensions](extensions.md) are part of the wheel. Load one with
`connection.load_extension("excel")` or with `LOAD excel` in SQL; there is nothing to download.

## Differences

The upstream tests give the same verdicts, except where they test a defect of DuckDB that roastedDuck does
not have or the internals of the C++ binding. The
[list of differences](https://github.com/amirbaron/roastedDuck/blob/main/conformance/divergences.md#python-client)
is complete.

## Build a wheel

From the repository root, with the pinned Rust toolchain:

```sh
python -m pip wheel --no-deps --wheel-dir /path/to/output .
```

The build needs several gigabytes. Point `CARGO_TARGET_DIR` to a disk that has them.
