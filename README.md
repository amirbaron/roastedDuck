<p align="center"><img src="website/docs/assets/roastedduck.svg" width="96" height="96" alt="roastedDuck"></p>

# roastedDuck

**An analytical SQL engine, ported to Rust.**

roastedDuck is an independent Rust implementation targeting the DuckDB 2.0.1
SQL, storage, and selected client contracts. It is an in-process engine, with
a command-line shell, Python, Go, Swift, C API, and ADBC support. The engine is
Rust; some third-party cryptography dependencies contain native code.

**Public preview.** Compatibility has extensive differential test coverage,
with [explicit exceptions](https://amirbaron.github.io/roastedDuck/compatibility/).
This project is independently maintained and is not an official DuckDB release.

[Documentation](https://amirbaron.github.io/roastedDuck/) ·
[Downloads](https://github.com/amirbaron/roastedDuck/releases) ·
[Benchmarks](https://amirbaron.github.io/roastedDuck/benchmarks/) ·
[Contributing](CONTRIBUTING.md)

## Try it

Install the CLI through the [Homebrew tap](https://github.com/amirbaron/homebrew-roastedduck):

```sh
brew install amirbaron/roastedduck/roastedduck
roastedduck
```


Download the native archive for your platform from
[Releases](https://github.com/amirbaron/roastedDuck/releases), verify its SHA-256
against `SHA256SUMS`, extract it, and run:

```sh
./bin/roastedDuck -c "SELECT 'hello from roastedDuck' AS greeting, sum(i) FROM range(10) t(i);"
./bin/roastedDuck example.duckdb
```

Python wheels are distributed as **`roastedduck`**, while the compatibility
import remains **`duckdb`**. Use a separate virtual environment; the official
`duckdb` distribution and roastedDuck own the same import namespace.

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install roastedduck
python -c "import duckdb; print(duckdb.sql('SELECT 42').fetchall())"
```

See the [installation guide](https://amirbaron.github.io/roastedDuck/install/)
for exact platform names, verification, Go linkage, and Swift packages. Packages
are available through GitHub Releases and [PyPI](https://pypi.org/project/roastedduck/).
No crates.io publication is claimed.

## What is verified

roastedDuck 2.0.1 is tested against DuckDB 2.0.1 on macOS arm64, Linux arm64 and Linux x86_64:

- **SQL:** all 7,024 of DuckDB's SQL test files. On macOS 6,953 pass, 42 are skipped and 29 fail. On Linux
  one more fails. Each failure is known; 26 of them load a C++ test extension.
- **Clients:** the original tests of the Python, Go and Swift clients, the C API and ADBC. The Python
  tests run with CPython 3.11 to 3.15.
- **Files:** each engine opens and changes databases of the other, also encrypted ones and
  ones that were not closed cleanly.
- **Extensions:** the original tests of each bundled extension, against servers on the same machine. The
  [extension guide](website/docs/extensions.md) has the results.

Where roastedDuck gives another result than DuckDB on purpose, the
[list of differences](conformance/divergences.md) says why. The
[release notes](https://amirbaron.github.io/roastedDuck/releases/) link to the test runs, and the
[compatibility guide](https://amirbaron.github.io/roastedDuck/compatibility/) has the exceptions.

**It has never run on a physical iOS device**; the iOS simulator was tested with 1.5.6. Windows, Intel
Macs and other clients are not supported.

## The memory tradeoff

On an Apple M4 Pro, roastedDuck 2.0.1 needs **55–77% less memory** than DuckDB 2.0.1 for the queries of
TPC-H SF10 and ClickBench, and takes **5–21% longer**. These are geometric means over the queries of each
suite, with 1 and 14 threads, not a promise for each query: one takes 2.9 times as long, and the
largest peak in ClickBench with one thread shrinks by only 11%.

Much of the difference comes from table data: DuckDB keeps the blocks it has read in memory,
and roastedDuck reads them again. The [benchmarks](https://amirbaron.github.io/roastedDuck/benchmarks/)
have every query and the exceptions.

## Build and contribute

```sh
git clone https://github.com/amirbaron/roastedDuck.git
cd roastedDuck
cargo build --locked --release --bin roastedDuck -j 1
./target/release/roastedDuck -c 'SELECT 42;'
```

The repository pins Rust 1.99.0. The CLI package is `roastedduck-cli` and its
executable is `roastedDuck`. Rust crates and modules use `roastedduck-*` and
`roastedduck_*` names; DuckDB-compatible native APIs and Python imports remain stable.
Public release versions follow the targeted DuckDB version. Preview status
is recorded separately from version compatibility. See [CONTRIBUTING.md](CONTRIBUTING.md)
for prerequisites, tests, and the existing branch workflow.

## Bundled extensions

All extensions are part of the engine and need no download. Enable one with `LOAD`.

```sql
LOAD httpfs;   -- HTTP(S), S3, R2, GCS and HuggingFace files
LOAD aws;      -- AWS credential chains for S3 secrets
LOAD azure;    -- Azure Blob and ADLS Gen2
LOAD icu;      -- collations, time zones and calendars
LOAD postgres; -- ATTACH PostgreSQL databases
LOAD avro;     -- read_avro and COPY to Avro
LOAD excel;    -- XLSX import, export and formatting
LOAD fts;      -- full-text search
LOAD vss;      -- HNSW indexes for vector search
LOAD quack;    -- DuckDB's client/server protocol
```

They follow the versions that DuckDB 2.0.1 uses. Their own SQL tests ran on both engines. The [extension guide](website/docs/extensions.md#what-was-tested) has the numbers and the
[compatibility guide](website/docs/compatibility.md#bundled-extensions) the differences. No libpq, AWS
SDK for C++ or Azure SDK for C++ is linked, and official C++ extension binaries are not loaded.

### FTS and VSS

FTS provides BM25 ranking, incremental indexes, and phrase, typo-tolerant, pattern and Boolean
searches. VSS provides HNSW indexes for nearest-neighbor searches and joins. DuckDB 2.0.1 can use
the indexes of both in the same database file, and roastedDuck those of DuckDB.

See the [loading and application guide](website/docs/extensions.md),
[runnable examples](examples/extensions), and
[extension contributor workflow](extensions/README.md).

See the [FTS](docs/fts-extension-spec.md) and [VSS](docs/vss-extension-spec.md)
verification records, and the per-extension specifications under
[extensions/](extensions/README.md). Earlier releases remain unchanged.

## License and acknowledgements

[MIT](LICENSE), with upstream and third-party notices retained in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). This work builds on the algorithms,
interfaces, tests, and extensive engineering of the DuckDB community. DuckDB is
a trademark of the DuckDB Foundation. This project is not affiliated with or
endorsed by the Foundation.
