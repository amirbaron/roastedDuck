# roastedduck-tpcds

roastedduck links the TPC-DS extension statically. It provides `CALL dsdgen(sf = ...)`
with `catalog`, `schema`, `suffix`, `overwrite` and `keys`, plus `PRAGMA tpcds(n)`,
`tpcds_queries()` and `tpcds_answers()`.

## Generation

The generator follows DuckDB 2.0.1's `extension/tpcds/dsdgen`. Each worker starts
with its own random streams. After generating a parent row, `row_stop` advances the
parent and child streams to the minimum draw counts in `stream_draws.rs`, taken
from `streams.h`. The appender uses the generator's column numbers for the NULL
bitmap. Some generated columns occupy different positions in the SQL tables.

The `inventory` and `customer_demographics` jobs skip ahead in their fixed-draw
streams and append parts in order. The integration tests in
[`crates/roastedduck/tests/tpcds.rs`](../roastedduck/tests/tpcds.rs) compare counts
and order-sensitive fingerprints of all 24 tables at SF 0.01 against DuckDB 2.0.1.
The [Parquet and TPC-DS verification report](../../docs/v2.0-parquet-read-ahead.md)
records the corresponding check at SF 1. Other scale factors still require
separate verification.

For the distribution input, extract the initializer bytes of `tpcds_idx[]`
from `extension/tpcds/dsdgen/include/tpcds_idx.hpp`. DuckDB 2.0.1 compiles
that array in `dsdgen-c/dist.cpp`. The source tree also ships a standalone
`tpcds.idx` with different reason counts at eight scale slots and a duplicate
description for reason 31. The SHA-256 of the compiled distribution bytes
at `8d78114e` is
`19c11f3bc9745b342346ae3f5982f9fac33f8dcf0dd88f71db86f737489a2e5a`.

The `queries/` and `answers/` files preserve the exact embedded strings in
`tpcds_constants.hpp` for the 99 queries and answers at SF 0.01 and SF 1.
Line endings and whitespace can affect the returned strings.

Both engines reject NaN and scale factors above 100000. For very small scales,
roastedduck still reports an error when four years pass without a catalog
order instead of continuing the date search indefinitely.

## License

dsdgen, its distributions, the queries and the answers are part of the TPC-DS benchmark
specification. They carry the TPC's legal notice ([`LICENSE`](LICENSE)), not roastedduck's MIT
license, which is why this extension is a crate of its own: the rest of roastedduck does not
depend on TPC code. Review the TPC's terms before distributing a build that links it.
