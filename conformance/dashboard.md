# roastedduck conformance dashboard

**6563 of 6919 C++ passes also pass on Rust.**

| Measure | Files |
|---|---:|
| C++ passes without a Rust pass | 356 |
| Rust passes | 6616 |
| Rust passes where C++ skipped | 53 |
| Rust passes where C++ failed or had no verdict | 0 |
| Both engines skipped for the same reason | 52 |
| Rust failures | 356 |
| Failures reporting an internal error | 0 |
| Failures reporting a caught task panic | 0 |
| Rust crashes | 0 |
| Rust timeouts | 0 |
| Missing Rust results | 0 |

The regression check counts Rust passes and matching skips together (6668 of 7024). The last column below uses this count.

| group | files | C++ pass | C++ skip | C++ fail | Rust passes + matching skips | both pass | Rust pass, C++ skip | both skip | Rust fail | Rust crash/timeout | Rust skip (C++ pass) | Passes + matching skips % |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| test/common | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/db-benchmark | 2 | 0 | 2 | 0 | 2 | 0 | 2 | 0 | 0 | 0 | 0 | 100.0% |
| test/extension | 41 | 29 | 12 | 0 | 18 | 6 | 1 | 11 | 23 | 0 | 0 | 43.9% |
| test/fuzzer | 4 | 4 | 0 | 0 | 4 | 4 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/fuzzer/afl | 15 | 15 | 0 | 0 | 15 | 15 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/fuzzer/duckfuzz | 78 | 78 | 0 | 0 | 73 | 73 | 0 | 0 | 5 | 0 | 0 | 93.6% |
| test/fuzzer/pedro | 133 | 133 | 0 | 0 | 131 | 131 | 0 | 0 | 2 | 0 | 0 | 98.5% |
| test/fuzzer/public | 22 | 22 | 0 | 0 | 20 | 20 | 0 | 0 | 2 | 0 | 0 | 90.9% |
| test/fuzzer/sqlsmith | 31 | 31 | 0 | 0 | 27 | 27 | 0 | 0 | 4 | 0 | 0 | 87.1% |
| test/geoparquet | 8 | 8 | 0 | 0 | 8 | 8 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/issues/fuzz | 12 | 12 | 0 | 0 | 12 | 12 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/issues/general | 133 | 132 | 1 | 0 | 123 | 122 | 0 | 1 | 10 | 0 | 0 | 92.5% |
| test/issues/internal | 4 | 4 | 0 | 0 | 3 | 3 | 0 | 0 | 1 | 0 | 0 | 75.0% |
| test/issues/monetdb | 12 | 12 | 0 | 0 | 12 | 12 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/issues/rigger | 96 | 96 | 0 | 0 | 96 | 96 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/ldbc | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/logging | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 0 | 0 | 0.0% |
| test/optimizer | 119 | 119 | 0 | 0 | 108 | 108 | 0 | 0 | 11 | 0 | 0 | 90.8% |
| test/optimizer/column_lifetime_analyzer | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/expression_rewriter | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/filter_pushdown | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/joins | 47 | 47 | 0 | 0 | 47 | 47 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/misc | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/pushdown | 47 | 47 | 0 | 0 | 46 | 46 | 0 | 0 | 1 | 0 | 0 | 97.9% |
| test/optimizer/reported_bugs | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/statistics | 51 | 51 | 0 | 0 | 51 | 51 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/topn | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/unused_columns | 3 | 3 | 0 | 0 | 2 | 2 | 0 | 0 | 1 | 0 | 0 | 66.7% |
| test/parquet | 54 | 53 | 1 | 0 | 54 | 53 | 1 | 0 | 0 | 0 | 0 | 100.0% |
| test/parquet/corrupt | 17 | 17 | 0 | 0 | 17 | 17 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/parquet/delta_encoding | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/parquet/variant | 46 | 46 | 0 | 0 | 46 | 46 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/planner | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sakila | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/aggregate | 247 | 246 | 1 | 0 | 227 | 226 | 0 | 1 | 20 | 0 | 0 | 91.9% |
| test/sql/alter | 135 | 135 | 0 | 0 | 135 | 135 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/aoc24 | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/append | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/attach | 116 | 106 | 10 | 0 | 116 | 106 | 6 | 4 | 0 | 0 | 0 | 100.0% |
| test/sql/binder | 44 | 44 | 0 | 0 | 42 | 42 | 0 | 0 | 2 | 0 | 0 | 95.5% |
| test/sql/cast | 53 | 53 | 0 | 0 | 44 | 44 | 0 | 0 | 9 | 0 | 0 | 83.0% |
| test/sql/catalog | 189 | 188 | 1 | 0 | 177 | 176 | 0 | 1 | 12 | 0 | 0 | 93.7% |
| test/sql/collate | 42 | 42 | 0 | 0 | 35 | 35 | 0 | 0 | 7 | 0 | 0 | 83.3% |
| test/sql/conjunction | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/connect | 7 | 2 | 5 | 0 | 7 | 2 | 0 | 5 | 0 | 0 | 0 | 100.0% |
| test/sql/constraints | 57 | 57 | 0 | 0 | 57 | 57 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/copy | 749 | 725 | 24 | 0 | 749 | 725 | 21 | 3 | 0 | 0 | 0 | 100.0% |
| test/sql/copy_database | 13 | 13 | 0 | 0 | 13 | 13 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/create | 18 | 18 | 0 | 0 | 17 | 17 | 0 | 0 | 1 | 0 | 0 | 94.4% |
| test/sql/cte | 107 | 107 | 0 | 0 | 107 | 107 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/delete | 25 | 25 | 0 | 0 | 25 | 25 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/detailed_profiler | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/error | 23 | 23 | 0 | 0 | 19 | 19 | 0 | 0 | 4 | 0 | 0 | 82.6% |
| test/sql/execution | 5 | 5 | 0 | 0 | 3 | 3 | 0 | 0 | 2 | 0 | 0 | 60.0% |
| test/sql/explain | 10 | 10 | 0 | 0 | 8 | 8 | 0 | 0 | 2 | 0 | 0 | 80.0% |
| test/sql/export | 27 | 27 | 0 | 0 | 26 | 26 | 0 | 0 | 1 | 0 | 0 | 96.3% |
| test/sql/extensions | 18 | 14 | 4 | 0 | 14 | 10 | 1 | 3 | 4 | 0 | 0 | 77.8% |
| test/sql/filter | 24 | 24 | 0 | 0 | 20 | 20 | 0 | 0 | 4 | 0 | 0 | 83.3% |
| test/sql/function | 505 | 503 | 2 | 0 | 466 | 464 | 0 | 2 | 39 | 0 | 0 | 92.3% |
| test/sql/generated_columns | 40 | 40 | 0 | 0 | 38 | 38 | 0 | 0 | 2 | 0 | 0 | 95.0% |
| test/sql/index | 169 | 169 | 0 | 0 | 169 | 169 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/insert | 19 | 19 | 0 | 0 | 19 | 19 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/join | 204 | 204 | 0 | 0 | 204 | 204 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/json | 157 | 156 | 1 | 0 | 157 | 156 | 1 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/keywords | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/limit | 12 | 12 | 0 | 0 | 12 | 12 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/logging | 26 | 24 | 2 | 0 | 26 | 24 | 2 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/merge | 29 | 29 | 0 | 0 | 27 | 27 | 0 | 0 | 2 | 0 | 0 | 93.1% |
| test/sql/multi_file | 4 | 4 | 0 | 0 | 4 | 4 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/optimizer | 154 | 154 | 0 | 0 | 107 | 107 | 0 | 0 | 47 | 0 | 0 | 69.5% |
| test/sql/order | 40 | 40 | 0 | 0 | 39 | 39 | 0 | 0 | 1 | 0 | 0 | 97.5% |
| test/sql/ordinality | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/outofcore | 11 | 11 | 0 | 0 | 11 | 11 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/overflow | 7 | 7 | 0 | 0 | 7 | 7 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/parallelism | 78 | 77 | 1 | 0 | 77 | 76 | 0 | 1 | 1 | 0 | 0 | 98.7% |
| test/sql/parser | 71 | 71 | 0 | 0 | 71 | 71 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/peg_parser | 88 | 88 | 0 | 0 | 88 | 88 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/pg_catalog | 18 | 18 | 0 | 0 | 17 | 17 | 0 | 0 | 1 | 0 | 0 | 94.4% |
| test/sql/pivot | 43 | 43 | 0 | 0 | 36 | 36 | 0 | 0 | 7 | 0 | 0 | 83.7% |
| test/sql/pragma | 64 | 63 | 1 | 0 | 52 | 51 | 0 | 1 | 12 | 0 | 0 | 81.2% |
| test/sql/prepared | 46 | 45 | 1 | 0 | 42 | 41 | 0 | 1 | 4 | 0 | 0 | 91.3% |
| test/sql/profiling | 3 | 3 | 0 | 0 | 1 | 1 | 0 | 0 | 2 | 0 | 0 | 33.3% |
| test/sql/progress | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/progress_bar | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/projection | 19 | 19 | 0 | 0 | 16 | 16 | 0 | 0 | 3 | 0 | 0 | 84.2% |
| test/sql/returning | 7 | 7 | 0 | 0 | 7 | 7 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/sample | 29 | 28 | 1 | 0 | 29 | 28 | 0 | 1 | 0 | 0 | 0 | 100.0% |
| test/sql/secrets | 19 | 17 | 2 | 0 | 19 | 17 | 1 | 1 | 0 | 0 | 0 | 100.0% |
| test/sql/select | 9 | 9 | 0 | 0 | 9 | 9 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/serialization | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/setops | 30 | 30 | 0 | 0 | 26 | 26 | 0 | 0 | 4 | 0 | 0 | 86.7% |
| test/sql/settings | 57 | 56 | 1 | 0 | 51 | 50 | 1 | 0 | 6 | 0 | 0 | 89.5% |
| test/sql/show_select | 14 | 14 | 0 | 0 | 14 | 14 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/sql_export | 98 | 98 | 0 | 0 | 72 | 72 | 0 | 0 | 26 | 0 | 0 | 73.5% |
| test/sql/storage | 845 | 822 | 23 | 0 | 845 | 822 | 15 | 8 | 0 | 0 | 0 | 100.0% |
| test/sql/storage_version | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/subquery | 125 | 125 | 0 | 0 | 125 | 125 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/table_function | 69 | 67 | 2 | 0 | 62 | 60 | 1 | 1 | 7 | 0 | 0 | 89.9% |
| test/sql/timezone | 24 | 24 | 0 | 0 | 14 | 14 | 0 | 0 | 10 | 0 | 0 | 58.3% |
| test/sql/topn | 24 | 24 | 0 | 0 | 23 | 23 | 0 | 0 | 1 | 0 | 0 | 95.8% |
| test/sql/tpcds | 13 | 13 | 0 | 0 | 13 | 13 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/tpch | 26 | 26 | 0 | 0 | 26 | 26 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/transactions | 84 | 84 | 0 | 0 | 84 | 84 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/trigger | 30 | 28 | 2 | 0 | 29 | 27 | 0 | 2 | 1 | 0 | 0 | 96.7% |
| test/sql/types | 572 | 571 | 1 | 0 | 525 | 524 | 0 | 1 | 47 | 0 | 0 | 91.8% |
| test/sql/unnest | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/update | 42 | 42 | 0 | 0 | 42 | 42 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/upsert | 50 | 50 | 0 | 0 | 48 | 48 | 0 | 0 | 2 | 0 | 0 | 96.0% |
| test/sql/vacuum | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/variables | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/variant | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/vector_types | 3 | 3 | 0 | 0 | 2 | 2 | 0 | 0 | 1 | 0 | 0 | 66.7% |
| test/sql/window | 105 | 105 | 0 | 0 | 105 | 105 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sqlite | 4 | 4 | 0 | 0 | 4 | 4 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sqlite/tags | 4 | 0 | 4 | 0 | 4 | 0 | 0 | 4 | 0 | 0 | 0 | 100.0% |
| test/sqlserver | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| **total** | 7024 | 6919 | 105 | 0 | 6668 | 6563 | 53 | 52 | 356 | 0 | 0 | 94.9% |
