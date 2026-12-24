# Benchmarks: inspect the tradeoff

roastedDuck uses much less memory than DuckDB on most queries, and takes a little longer on
most of them. This page has the averages, every query, and the cases where it does worse.

## Results of 2.0.1

roastedDuck 2.0.1 ran against DuckDB 2.0.1 on December 24, 2026, on an Apple M4 Pro with 48 GiB of
memory and macOS 27.0.1. The 22 queries of TPC-H (scale factor 10) and the 43 of ClickBench ran with
1 and with 14 threads, which makes **130 configurations**. Each had one warm-up and three timed runs
per engine, and both engines returned the same results. These are not audited TPC results.

| Suite / threads | Time, roastedDuck / DuckDB | Peak memory, roastedDuck / DuckDB | Total time, roastedDuck / DuckDB |
| --- | --- | --- | --- |
| TPC-H SF10 / 1 | 1.106 | 0.238 | 1.050 |
| TPC-H SF10 / 14 | 1.224 | 0.300 | 1.176 |
| ClickBench / 1 | 1.065 | 0.409 | 1.086 |
| ClickBench / 14 | 1.089 | 0.451 | 1.106 |

A time above 1 means slower, and memory below 1 means less. The first two columns are geometric means
over the queries, with the best of the three times. The last one compares the sums of the best times.

Memory is the peak of the whole process, including the Python program that runs the queries. It is
an average over queries, **not a promise for the largest one**. The downloads also have the
values without Python's share.

<div class="rd-benchmark" id="benchmark-explorer" data-source="../evidence/benchmark-results.json">
  <div class="rd-benchmark-controls">
    <label for="benchmark-suite">Workload</label>
    <select id="benchmark-suite"><option value="tpch10-1">TPC-H SF10 · 1 thread</option><option value="tpch10-14">TPC-H SF10 · 14 threads</option><option value="hits-1">ClickBench · 1 thread</option><option value="hits-14">ClickBench · 14 threads</option></select>
    <label for="benchmark-metric">Metric</label>
    <select id="benchmark-metric"><option value="memory">Peak RSS geometric mean</option><option value="time">Best-time geometric mean</option><option value="total">Summed best time</option></select>
  </div>
  <div aria-live="polite" id="benchmark-output">Loading recorded measurements. The table above and downloads below remain available without JavaScript.</div>
</div>

## Where the averages mislead

- **Slowest queries.** ClickBench query 19, which looks up one user, takes 54 instead of 19 ms with one
  thread (2.87×). The next ones are ClickBench 19 (1.68×) and 38 (1.58×) and TPC-H 19 (1.50×), each with 14
  threads and below 0.1 s.
- **Largest loss of time.** ClickBench query 28 takes 34.7 instead of 30.9 s with one thread.
- **Largest peak.** It hardly shrinks with one thread: 13.9 GB instead of 15.4 GB in ClickBench. With 14
  threads it is 8.0 instead of 11.7 GB.
- **More memory.** The smallest ClickBench queries take up to 8 MB more than in DuckDB.
- **Faster queries.** roastedDuck is faster in 28 of the 130 configurations.

Of the 130 configurations, 63 are marked in the data because they take over 1.25 times as long, or
save less than 40% of the memory.

### Writing Parquet with little memory

This writes 2 million rows with strings of 128 bytes, in their order. The values are medians of three runs.

| Threads / memory limit | Time, DuckDB / roastedDuck | Peak memory, DuckDB / roastedDuck |
| --- | --- | --- |
| 1 / 256 MB | 239 / 264 ms | 140 / 201 MB |
| 14 / 512 MB | 142 / 136 ms | 1,000 / 778 MB |
| 14 / 256 MB | runs out of memory / 257 ms | – / 690 MB |
| 14 / 256 MB, some strings 8 times as long | runs out of memory / 392 ms | – / 842 MB |

In both engines, the limit covers only a part of the memory that the process uses.

### Heavy tests

These are heavy files of DuckDB's own test suite: they write, checkpoint or read a lot. Times are
medians of three runs with a memory limit of 16 GB, and memory is the highest of the three peaks.

| Test | Time, DuckDB / roastedDuck | Peak memory, DuckDB / roastedDuck |
| --- | --- | --- |
| Many large compressed CSV files | 58.9 / 60.0 s | 3.76 / 2.69 GB |
| Reusing space after batch inserts | 18.5 / 16.3 s | 0.38 / 0.29 GB |
| Reusing space of a table with a primary key | 12.3 / 10.4 s | 0.23 / 0.25 GB |
| Writing and reading `VARIANT` columns | 8.5 / 6.2 s | 9.54 / 5.52 GB |
| Checkpoints beside inserts into an indexed table | 5.8 / 3.5 s | 1.40 / 0.85 GB |

### Known slow cases

These small queries were written to find weak spots. The values are CPU times with one thread.

| Query | DuckDB | roastedDuck |
| --- | --- | --- |
| `SELECT` of 5,000 expressions | 81 ms | 622 ms |
| `string_agg(s ORDER BY s)` in 50,000 groups | 235 ms | 1,048 ms |
| `list()` in many groups | 23 ms | 60 ms |
| Recursive CTE of 20,000 steps | 31 ms | 70 ms |
| `CUBE` of 10 columns | 392 ms | 785 ms |
| `string_agg` over window frames | 9 ms | 15 ms |
| `max(i, 3)` over window frames | 6 ms | 9 ms |
| Reading LZ4 Parquet files of random strings | 136 ms | 164 ms |
| `WHERE` with 5,000 `AND` terms | 4,881 ms | 204 ms |

## Download the evidence

- [Every query and all timed samples, JSON](evidence/benchmark-results.json)
- [All 130 configurations, CSV](evidence/all130-queries.csv)
- [Dataset and engine identities, JSON](evidence/benchmark-provenance.json)

The JSON file has the best and median times, the CPU time, the peak memory and each single run. The
hashes of the datasets tell which files were used; the files themselves are too large for the repository.

The [results of 1.5.6](https://github.com/amirbaron/roastedDuck/blob/v1.5.6.post6/website/docs/benchmarks.md)
remain in the repository. They compare with DuckDB 1.5.6, so the two pages do not show how much faster
2.0.1 is than 1.5.6.

## Reproduce and compare

The repository's `scripts/perf/bench.py`, `data.sh`, and `suites.sh` provide a
local comparison harness. Supply the source and a build of
DuckDB 2.0.1, and point the environment at your data and Rust library:

```sh
export DUCKDB_SRC=/absolute/path/to/duckdb-2.0.1
export ROASTEDDUCK_PERF_DIR=/absolute/path/to/benchmark-data
export RUST_LIB=/absolute/path/to/roastedduck/lib/libduckdb.dylib

# Prepare your TPC-H dataset with the reference engine.
scripts/perf/data.sh tpch 10
python3 scripts/perf/bench.py tpch10 --threads 1 --reps 3 --out tpch10-t1.json
python3 scripts/perf/bench.py tpch10 --threads 14 --reps 3 --out tpch10-t14.json
```

The harness defaults to macOS library paths; porting the harness or switching
platforms produces a new experiment. For ClickBench, `data.sh hits N` selects
how many source partitions to load. Do not compare a different dataset to the
published headline as though it were the same experiment. Verify file hashes
against the provenance record to establish exact input equality.

For a new result, publish machine/OS/toolchain details, dataset size and hashes,
query inputs, thread/memory settings, warmups, every timed sample, correctness
checks, and individual outliers. Never substitute a failed reference run's
duration for a successful baseline. Native Linux and physical iOS performance
are not established by these measurements.
