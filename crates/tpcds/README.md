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
Other scale factors require separate verification for this release.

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
