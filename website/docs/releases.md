# Releases

Install Python from [PyPI](https://pypi.org/project/roastedduck/) with
`python -m pip install roastedduck`. Native SDKs, Swift packages, exact Python
files and verification receipts are on [GitHub Releases](https://github.com/amirbaron/roastedDuck/releases).

## 2.0.1

roastedDuck 2.0.1 follows DuckDB 2.0.1 "Cyanoptera", from the 1.5 line before. It has the
new SQL, the new storage format, the new shell and the new versions of the extensions.
[DuckDB's announcement](https://duckdb.org/2026/10/21/announcing-duckdb-200.html) describes what
2.0 brings.

- **Databases.** Files of 1.5 and older versions open as before. New files use the storage
  format of DuckDB 2.0, which 1.5 cannot read. `ATTACH 'x.duckdb' (STORAGE_VERSION 'v1.5.6')`
  creates one that it can. roastedDuck and DuckDB 2.0.1 open and change each other's files.
- **SQL.** Triggers, the new parser with better error messages, and the changed functions and
  defaults of DuckDB 2.0. `SET enable_legacy_parser = true` brings the parser of 1.5 back.
- **Quack.** `quack_serve` lets other processes and machines work with a database, and
  `ATTACH 'quack:...'` and `CONNECT` use one. DuckDB can be on either side.
- **Extensions.** `COPY ... TO` adds sheets to Excel workbooks. Full-text indexes keep themselves
  up to date and find similar words and phrases. HNSW indexes serve joins and filtered searches.
  Queries on PostgreSQL tables run at the server as a whole where possible. The AWS extension
  attaches RDS and Redshift. See the [extension guide](extensions.md).
- **Collations, time zones and calendars** no longer use the ICU library. Like DuckDB 2.0,
  roastedDuck has its own code and data for them.

These were removed in DuckDB 2.0 and are gone here, too: `postgres_scan`, `postgres_attach` and
`pg_clear_cache`; use `ATTACH` and `postgres_clear_cache`.

On Linux x86_64, roastedDuck now needs a processor with AVX2 and FMA (x86-64-v3), like DuckDB 2.0.

### Errors of 1.5.6.post6 that are fixed

**Two processes could write to the same database file.** roastedDuck 1.5.6.post6 does not lock its files, so
a second process could open a database that was in use, and the rows that one of them wrote were lost. In
2.0.1, the second process gets the same error as with DuckDB, whichever of the two engines has the file open.
With 1.5.6.post6, open a file for writing in one process at a time.

Also fixed:

- A query could miss rows that were committed just before a checkpoint it ran beside.
- Wrong rows could come from `STRUCT` columns after an `UPDATE`, or from `ORDER BY ... LIMIT` beside inserts
  or after deletes.
- Reading `GEOMETRY` columns with `NULL`s from Parquet files returned too many `NULL`s.

The [compatibility guide](compatibility.md) lists what differs from DuckDB.

- [GitHub release and SHA256SUMS](https://github.com/amirbaron/roastedDuck/releases/tag/v2.0.1).
- [Build and qualification of all packages](https://github.com/amirbaron/roastedDuck/actions/runs/51688214891).
- [Source checks on Linux x86_64 and arm64](https://github.com/amirbaron/roastedDuck/actions/runs/51541075810),
  with the same engine source.
- [Publication on PyPI and 15 installs from it](https://github.com/amirbaron/roastedDuck/actions/runs/51806967536),
  on three platforms with five versions of Python.
- [Install checks of the public SDKs and Python packages](https://github.com/amirbaron/roastedDuck/actions/runs/51806967425).
- [Homebrew bottle builds](https://github.com/amirbaron/homebrew-roastedduck/actions/runs/51807040904) and
  [installs of the public bottles](https://github.com/amirbaron/homebrew-roastedduck/actions/runs/51808640248)
  on macOS arm64 and Linux arm64 and x86_64.

The signed Apple archive passed 133 Swift tests on macOS and 133 on the iOS Simulator. The library for iOS
devices was compiled and signed, but not run on a device, and is not notarized.

## 1.5.6.post6

This release adds offline installation and loading for the bundled Avro and Excel
extensions. Use `read_avro` to read Avro files and `COPY ... TO (FORMAT AVRO)` to
write them. All 19 pinned Avro SQL test files passed on both engines, and each
engine read files written by the other. The [extension guide](extensions.md)
describes Avro and XLSX usage.

- [GitHub release and SHA256SUMS](https://github.com/amirbaron/roastedDuck/releases/tag/v1.5.6.post6).
- [Source and distribution qualification](https://github.com/amirbaron/roastedDuck/actions/runs/44736924418).
- [Trusted PyPI publication and 15 ordinary PyPI installs](https://github.com/amirbaron/roastedDuck/actions/runs/44779615685).
- [Public native SDK and Python install checks](https://github.com/amirbaron/roastedDuck/actions/runs/44779616451).
- [Homebrew bottle builds](https://github.com/amirbaron/homebrew-roastedduck/actions/runs/44780944143) and [public bottle installs](https://github.com/amirbaron/homebrew-roastedduck/actions/runs/44781994952) on macOS arm64 and Linux arm64/x86_64.

The first PyPI verification attempt resolved post4 in one Linux Python 3.12
cell during index propagation. The unchanged retry passed.

The signed Apple archive passed 133 Swift tests on macOS and 133 on the iOS
Simulator. The physical device slice passed compilation and signing checks.

## 1.5.6.post4

This release bundles roastedDuck's implementations of DuckDB's httpfs, aws, azure,
icu and postgres_scanner extensions next to FTS and VSS. They load by name, need no
download, and do not load C++ extension binaries; see the [extension guide](extensions.md).
Each extension's original SQL tests were run unchanged on DuckDB 1.5.6 and on
roastedDuck against local service fixtures: ICU 63/63, Azure 27/27, AWS 20/21,
PostgreSQL 145/152 and httpfs 116/132 pass on both engines, with every other file
accounted for in the [compatibility guide](compatibility.md#bundled-extensions).

It also fixes an intermittent internal error in HNSW queries run as pending
(streaming) queries, present since post3, and makes `PRAGMA enable_verification`
run DuckDB's SELECT verifiers.

- [Fresh source and distribution qualification](https://github.com/amirbaron/roastedDuck/actions/runs/44016875211).
- [Trusted PyPI publication and all 15 ordinary index installs](https://github.com/amirbaron/roastedDuck/actions/runs/44048510639).
- [Homebrew package/bottle tests](https://github.com/amirbaron/homebrew-roastedduck/actions/runs/44048570643) and [public bottle installs](https://github.com/amirbaron/homebrew-roastedduck/actions/runs/44050087459) on macOS ARM64 and Linux x86_64/ARM64.
- [Exact release files and SHA256SUMS](https://github.com/amirbaron/roastedDuck/releases/tag/v1.5.6.post4).

Two earlier qualification attempts did not produce a release. The first failed
when a third-party license download hit a GitHub API rate limit; the second found
the HNSW race above on Linux arm64. Both are fixed in the released commit, and
both runs remain in the workflow history. Full local SQL conformance on the
released commit: 4,845 passes, 33 skips and 19 documented failures, with zero
ratchet regressions. Apple simulator checks and device builds pass; physical-device
execution and notarization remain unverified.

## 1.5.6.post3

This release adds roastedDuck's compatible FTS and VSS implementations, offline
installation of the bundled names, and the [Homebrew tap](https://github.com/amirbaron/homebrew-roastedduck).
HNSW remains in-memory only. No C++ extension binary compatibility layer is introduced.

- [Fresh source and distribution qualification](https://github.com/amirbaron/roastedDuck/actions/runs/43584310679).
- [Trusted PyPI publication and all 15 ordinary index installs](https://github.com/amirbaron/roastedDuck/actions/runs/43604870953).
- [Homebrew package/bottle tests](https://github.com/amirbaron/homebrew-roastedduck/actions/runs/43604947328) and [public bottle installs](https://github.com/amirbaron/homebrew-roastedduck/actions/runs/43606039657) on macOS ARM64 and Linux x86_64/ARM64.
- [Exact release files and SHA256SUMS](https://github.com/amirbaron/roastedDuck/releases/tag/v1.5.6.post3).

The workflow's security job initially reported inconsistent terminal metadata.
Its check and aggregate acceptance were rerun successfully without changing the
built native images or Python distributions. Both attempts remain in the workflow history.

All 405 required finite VSS recall cells pass their 0.95 mean threshold; individual
query misses remain explicit. Full local SQL conformance retains 4,801 passes,
76 skips and 20 documented failures with zero ratchet regressions. The five HNSW
persistence files remain deferred. Apple simulator checks and device builds pass;
physical-device execution and notarization remain unverified. Earlier benchmark
results retain their original candidate/date scope.

## 1.5.6.post2

This branding and validation-tooling revision targets DuckDB 1.5.6. Rust crates
and modules use `roastedduck-*` and `roastedduck_*`; the public executable,
interactive banner and build commands use `roastedDuck`. DuckDB-compatible C,
Python and Swift interfaces retain their established names.

All native SDKs, Python distributions and Apple framework slices were built and
qualified against the renamed source. The Apple archive retains its actual build
commit and verifies that its complete engine inputs match the release source.
The source archive includes the corrected validation requirements. Complete resolved test environments are audited alongside
the release's Rust lockfile. Historical benchmark and corpus results retain their
original candidate/date scope.

The [PyPI publication and all 15 ordinary-index installations](https://github.com/amirbaron/roastedDuck/actions/runs/42785009114)
and [three-platform GitHub download checks](https://github.com/amirbaron/roastedDuck/actions/runs/42783959451)
passed. The release contains matching file digests, exact native identities and
raw qualification evidence, including explicit nonpasses.

The [initial installation run](https://github.com/amirbaron/roastedDuck/actions/runs/42783958634)
had four cells resolve the previous post1 release; those failures remain recorded.
The unchanged full rerun linked above verified post2 on all 15 cells.

| Asset | Contents |
| --- | --- |
| Native platform archive | Real `bin/roastedDuck` executable, shared/static libraries, C/ADBC headers, pinned Go source, notices |
| Python wheel / source archive | Source-built distribution; `roastedduck` package, `duckdb` import |
| Swift package archive | Apple XCFramework or extracted/relocated-tested Linux package |
| `SHA256SUMS` | Exact uploaded-file digests |
| `python-distributions.json` | Wheel/source identities and native image hashes |
| `apple-distribution.json` | Signed Apple archive, exact source and runtime evidence |
| `launch-acceptance.json` | Pre-publication artifact acceptance; subsequent publication is verified by the linked install runs |

`main` remains the integration branch and `v1.5-variegata` the maintenance
branch; this revision is tagged `v1.5.6.post2`. Public-preview status remains
explicit. Development signatures are not Apple notarization; physical iOS
execution remains unverified. No crates.io publication is claimed.

## 1.5.6.post1

The [first PyPI release](https://github.com/amirbaron/roastedDuck/releases/tag/v1.5.6.post1)
remains immutable. Its runtime dependency fixes and original installation proofs
are retained. Its source archive contains historical validation pins; developers
should use the current repository tooling to rerun tests.

## Historical previews

The [1.5.6 preview](https://github.com/amirbaron/roastedDuck/releases/tag/v1.5.6)
and [0.1.0-alpha.1 preview](https://github.com/amirbaron/roastedDuck/releases/tag/v0.1.0-alpha.1)
retain their original files and checksums. Their source2551 corpus and performance
results remain dated; use the current security revision for new installations.

See the [changelog](https://github.com/amirbaron/roastedDuck/blob/main/CHANGELOG.md),
[compatibility boundaries](compatibility.md), and [performance evidence](benchmarks.md).
