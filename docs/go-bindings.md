# Go client parity

The Go client of DuckDB 2.0.1 is duckdb-go `v2.20001.0` (commit
`89c10c4492f565539f007305ccd6fabda357bbbb`), pinned in
[`go/upstream.json`](../go/upstream.json). It is used unchanged: built with the `duckdb_use_lib`
tag, it links our C library instead of DuckDB's prebuilt one.

On macOS arm64 all 1,007 cases of its test suite, Arrow included, pass with our library and with
DuckDB's (2026-12-22), and on Linux x86-64 with ours (2026-12-24). Each release candidate runs the
suite on macOS and on Linux x86-64 and arm64. The suite found two bugs, now fixed: rows of a failed
appender flush were kept, and the warning about `logging_storage` went to the new log storage instead
of the old one.

    python3 scripts/go-tests/build.py --source <client> --go <go> --library <library> \
        --shared-cache <cache> --out <new directory>
    python3 scripts/go-tests/run.py --build <that directory> --go <go> --out <new directory>

`build.py` checks the pin, builds the test programs without running them and signs them. `run.py` checks
that each one links the chosen library, runs them, and fails if a test did not start or finish. To
compare, give DuckDB's `libduckdb` as the library.
