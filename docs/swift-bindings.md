# Swift client parity

The Swift client is the one in DuckDB 2.0.1's source tree (`tools/swift/duckdb-swift`), pinned by
hash in [`swift/upstream.json`](../swift/upstream.json). On macOS arm64 all 133 cases pass with our
library and with DuckDB's (2026-12-22): DuckDB's 132 tests and one that checks which library is
loaded. On Linux x86-64 the suite and the package pass with our library (2026-12-24). Each release
candidate runs the suite on macOS and on Linux x86-64 and arm64, and the package on Linux.

The Apple package of 2.0.1 holds the library for macOS, iOS and the iOS simulator. All 133 cases pass
with it on macOS and in the simulator (iOS 26.5, 2026-12-24), as do encrypted databases with every cipher
and version, and exchanging files with DuckDB's library. For devices the package was only built, not run.

## What differs from DuckDB's sources

- Before it opens the first database, the client registers the extensions of its package. DuckDB's
  package generator writes that function in C. Our library already contains its extensions, so our
  package adds an empty one, [`StaticExtensions.swift`](../swift/sources/StaticExtensions.swift).
- On Linux, `Decimal` is made and read through its public interface
  ([patch](../swift/patches/linux-decimal-public-api.patch)). The code for Apple systems is unchanged.
- In the tests, only the directory of the database files is another one
  (`--dedicated-test-fixtures`). All assertions are DuckDB's.

DuckDB's package compiles the C++ engine. Ours has the library in a binary framework, or as a shared
library on Linux, behind the same `Cduckdb` module.

## Running the suite

`prepare.py` checks the hashes and writes a test package around one library. `build.py` builds and
signs it, and `test.py` runs it and checks that every case ran and which library was loaded.

    python3 scripts/swift-tests/prepare.py --source <DuckDB source> --library <libduckdb> \
        --engine rust --dedicated-test-fixtures --identity-test --out <package>
    python3 scripts/swift-tests/build.py --package <package> --out <build>
    python3 scripts/swift-tests/test.py --build <build> --storage-probe <probe> --out <run>

Use `--engine cpp` with DuckDB's library for the comparison. `StorageProbe.swift` is a small
program that tells whether the test files really go to the chosen directory; compile and sign it
once. No step overwrites earlier output.

`package-apple.py` and `package-linux.py` make the packages of a release, `consumer.py` and `deploy.py`
use one from a program elsewhere, and `interop.py` passes database files with and without a WAL
between this client and DuckDB. The [Apple](apple-swift-package.md) and
[Linux](linux-swift-client-parity.md) pages describe the packages.

## Limits

- The client gives warnings about `Sendable` and pointers. It is built in the Swift 5 language mode.
- Nothing has run on a physical iPhone or iPad.
