# VSS: roastedDuck's compatible implementation

HNSW indexes for nearest-neighbor searches over `FLOAT[N]` columns. The feature is available in normal
builds, without a feature gate. No C/C++ code is linked and no C++ extension binary is loaded.

## Pinned contract

DuckDB **2.0.1** pins
[`duckdb-vss@3685131e`](https://github.com/duckdb/duckdb-vss/tree/3685131eacaf0d467d430be5c4e5e7d1d483437a), without patches. The
contract is that source, and the USearch 2.26.1 headers in it, in `src/include/usearch/`.
`crates/hnsw` is a port of the parts of USearch that the extension uses.

## SQL surface

| Surface | Contract |
| --- | --- |
| `CREATE INDEX i ON t USING HNSW (vector) WITH (...)` | One `FLOAT[N]` column, not unique. Options `metric` (`l2sq`, `cosine`, `ip`), `ef_construction` (128), `ef_search` (64), `M` (16) and `M0` (twice `M`). |
| `hnsw_ef_search` | BIGINT setting. A positive value replaces the `ef_search` of the index. |
| `hnsw_prefilter` | BOOLEAN setting, on by default: filters of the table choose the rows that the search may return. |
| `hnsw_enable_experimental_persistence` | BOOLEAN setting, off by default: allows an index in a database file. |
| `PRAGMA hnsw_compact_index('name')` | Removes the nodes of deleted rows. |
| `pragma_hnsw_index_info()` | Metric, dimensions, count, capacity, memory and levels of every index. |
| `vss_join`, `vss_match` | Table macros for nearest-neighbor joins. |

The optimizer uses an index for:

- `ORDER BY distance LIMIT k`, with `array_distance`, `array_cosine_distance` or
  `array_negative_inner_product` of the column and a constant, or `1 - array_cosine_similarity`. The
  operators `<->` and `<=>` take lists in DuckDB 2.0.1, so they do not use an index;
- `min_by(row, distance, k)` without groups;
- both of these with a filter that the scan can take, and with a longer `column IN (constants)`, when
  `hnsw_prefilter` is on;
- `LATERAL` joins whose inner side is one of these, and joins with a window or `arg_min` over the
  distance, partitioned or grouped by the vector that is searched for. The plan has the operator
  `HNSW_INDEX_JOIN`. With another partition or group, the nearest rows of a vector are not the
  answer, so the join computes all distances.

Rows whose vector is `NULL` are not in an index, as in DuckDB. A search or join that uses the index
leaves them out, also when fewer than `k` other rows exist. Without the index they come last.

## The graph

HNSW is an approximate method: which neighbors a search finds depends on the graph. One thread that
adds the same vectors builds the same graph as USearch, node for node. That needs its random
levels, the order in which it compares candidates, and distances with the same rounding as the official
extension for the platform. `CREATE INDEX` with several threads gives a different graph in every run, in
both engines.

A removed row leaves its node in the graph, because others are reached through it. The next new
vector takes the slot over. Compacting puts nodes that are visited together next to each other.

## Storage

The index is one stream of bytes, in a chain of blocks of a `FixedSizeAllocator`: a pointer to the next
block, then data. The stream is USearch's own format. The database file and the WAL store the
allocator's buffers, as for an ART. The blocks have a fixed size, so the database needs DuckDB's default
block size of 256 KiB. A changed index is written at the next checkpoint; until then,
the WAL has the changes of the table, and opening the database applies them to the index.

An index that was not needed yet stays unbound: its buffers are kept, and it is loaded when a query,
a change or a pragma uses it.

## Differences from DuckDB

They are listed in [divergences.md](../conformance/divergences.md#vector-search). In short, a query also
finds the rows that its own transaction added, or that others deleted after it started, and a join can
have a condition on the table it searches.

## What must hold

1. The extension's own tests pass, with DuckDB's runner as the reference.
2. A graph built, changed, saved and loaded by one thread is the same, byte for byte, as USearch's, and
   gives the same results.
3. Each engine opens an index of the other from a database file and from a WAL, searches it with the
   same results, and changes it.
4. Random vectors, filters and joins give the same results in both engines for the same graph
   (`scripts/vss-compatibility.py`).
5. Building and searching is as fast as in DuckDB.

The results are in [Extensions of DuckDB 2.0.1](v2.0-extensions.md#vss).
