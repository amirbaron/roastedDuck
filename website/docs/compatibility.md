# Compatibility and preview status

roastedDuck targets **DuckDB 2.0.1**, with matching version-family branch naming.
Release `2.0.1` is an experimental public preview. Evaluate your own workload and
retain backups before using it with important data.

A 2.0 release also opens the files of DuckDB 1.5 and older. See the
[release notes](releases.md#201) for what changed since 1.5.6.

## Supported scope

| Surface | What was tested | Boundary |
| --- | --- | --- |
| macOS arm64 | SQL, shell, C API, ADBC, Python, Go, Swift | Other Mac architectures are not supported |
| Linux arm64 | SQL, C API, ADBC, Python, Go, Swift | No published benchmark |
| Linux x86_64 | Same as Linux arm64 | Needs a CPU with AVX2 and FMA (x86-64-v3), like DuckDB 2.0 |
| Python | CPython 3.11 to 3.15 | Wheels are built from source and tested on each platform |
| iOS arm64 simulator | 133 Swift tests and encrypted databases, with 1.5.6 | Simulator only |
| iOS arm64 device | Signed build | Never run on a physical device |
| Windows, Intel Macs, other clients | Not tested | Not supported |

## Test results of 2.0.1

DuckDB's own tests ran on roastedDuck, on every platform.

| Tests | macOS arm64 | Linux arm64 and x86_64 |
| --- | --- | --- |
| DuckDB's SQL tests, 7,024 files | 6,953 pass, 42 skipped, 29 fail | 6,955 pass, 39 skipped, 30 fail |
| Python client, each of 5 versions | about 18,060 pass, 18 fail | the same |
| Go client | 1,007 pass | the same |
| Swift client | 133 pass | the same |
| ADBC | 105 pass | the same |

Of the SQL tests that fail, 26 load a C++ test extension, which roastedDuck cannot do. The others check
internals of the C++ engine, and one on Linux depends on the order of a sum. The Python tests have
43 or 44 results that differ from DuckDB's. Each is
[listed with its reason](https://github.com/amirbaron/roastedDuck/blob/main/python/test-differences.json).

The [release notes](releases.md) link to the runs.

## Bundled extensions

The [extension guide](extensions.md#what-was-tested) has the test results of each extension.
The main differences from DuckDB's:

- **Nothing is installed.** The extensions are part of the engine, so autoloading one works
  without a repository, where DuckDB would fail to install it.
- **Passwords are hidden.** `duckdb_databases()` and errors do not show the password of an attached
  PostgreSQL, RDS or Redshift database.
- **PostgreSQL queries give local results.** Where the server would compute something else, such
  as for `NaN`, infinite dates or the sign of zero, the query is not sent there.
- **Quack never sends a statement twice.** If the connection breaks before the answer, the
  statement fails and may have run. DuckDB can send it again, which adds the rows of an `INSERT` twice.
- **AWS:** `TYPE redshift`, `TYPE athena` and S3 Tables need extensions that roastedDuck does not have.
- **Cloud services** were tested with servers on the same machine, not with accounts at AWS, Azure,
  Google Cloud, Redshift or Aurora.

[All differences](https://github.com/amirbaron/roastedDuck/blob/main/conformance/divergences.md)
are listed in the repository, with their reasons.

## Known exceptions

- **C++ extensions** cannot be loaded. The bundled ones are part of the engine.
- **Shell:** some messages and stack traces differ, as does the handling of invalid UTF-8 in a few places.
- **Go:** build with the tags `duckdb_use_lib,duckdb_arrow` and roastedDuck's library. The client
  brings DuckDB's C++ engine otherwise.
- **Swift:** the client gives warnings about `Sendable` in Swift 6, as with DuckDB.
- **Performance:** some queries are slower than in DuckDB. The [benchmarks](benchmarks.md) show each one.
- **iOS:** never run on a physical device.

The [engineering report of 1.5.6](https://github.com/amirbaron/roastedDuck/blob/main/docs/release-known-exceptions.md)
has the results of the versions before.
