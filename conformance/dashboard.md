# roastedduck conformance dashboard

**5827 of 6919 C++ passes also pass on Rust.**

| Measure | Files |
|---|---:|
| C++ passes without a Rust pass | 1092 |
| Rust passes | 5870 |
| Rust passes where C++ skipped | 43 |
| Rust passes where C++ failed or had no verdict | 0 |
| Both engines skipped for the same reason | 52 |
| Rust failures | 1097 |
| Failures reporting a caught task panic | 4 |
| Rust crashes | 2 |
| Rust timeouts | 1 |
| Missing Rust results | 0 |

The regression check counts Rust passes and matching skips together (5922 of 7024). The last column below uses this count.

| group | files | C++ pass | C++ skip | C++ fail | Rust passes + matching skips | both pass | Rust pass, C++ skip | both skip | Rust fail | Rust crash/timeout | Rust skip (C++ pass) | Passes + matching skips % |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| test/common | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/db-benchmark | 2 | 0 | 2 | 0 | 2 | 0 | 2 | 0 | 0 | 0 | 0 | 100.0% |
| test/extension | 41 | 29 | 12 | 0 | 16 | 4 | 1 | 11 | 25 | 0 | 0 | 39.0% |
| test/fuzzer | 4 | 4 | 0 | 0 | 4 | 4 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/fuzzer/afl | 15 | 15 | 0 | 0 | 15 | 15 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/fuzzer/duckfuzz | 78 | 78 | 0 | 0 | 72 | 72 | 0 | 0 | 6 | 0 | 0 | 92.3% |
| test/fuzzer/pedro | 133 | 133 | 0 | 0 | 129 | 129 | 0 | 0 | 4 | 0 | 0 | 97.0% |
| test/fuzzer/public | 22 | 22 | 0 | 0 | 20 | 20 | 0 | 0 | 2 | 0 | 0 | 90.9% |
| test/fuzzer/sqlsmith | 31 | 31 | 0 | 0 | 26 | 26 | 0 | 0 | 5 | 0 | 0 | 83.9% |
| test/geoparquet | 8 | 8 | 0 | 0 | 8 | 8 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/issues/fuzz | 12 | 12 | 0 | 0 | 12 | 12 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/issues/general | 133 | 132 | 1 | 0 | 119 | 118 | 0 | 1 | 14 | 0 | 0 | 89.5% |
| test/issues/internal | 4 | 4 | 0 | 0 | 3 | 3 | 0 | 0 | 1 | 0 | 0 | 75.0% |
| test/issues/monetdb | 12 | 12 | 0 | 0 | 12 | 12 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/issues/rigger | 96 | 96 | 0 | 0 | 96 | 96 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/ldbc | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/logging | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 0 | 0 | 0.0% |
| test/optimizer | 119 | 119 | 0 | 0 | 78 | 78 | 0 | 0 | 41 | 0 | 0 | 65.5% |
| test/optimizer/column_lifetime_analyzer | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/expression_rewriter | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/filter_pushdown | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/joins | 47 | 47 | 0 | 0 | 40 | 40 | 0 | 0 | 7 | 0 | 0 | 85.1% |
| test/optimizer/misc | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/pushdown | 47 | 47 | 0 | 0 | 32 | 32 | 0 | 0 | 15 | 0 | 0 | 68.1% |
| test/optimizer/reported_bugs | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/statistics | 51 | 51 | 0 | 0 | 24 | 24 | 0 | 0 | 27 | 0 | 0 | 47.1% |
| test/optimizer/topn | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/optimizer/unused_columns | 3 | 3 | 0 | 0 | 2 | 2 | 0 | 0 | 1 | 0 | 0 | 66.7% |
| test/parquet | 54 | 53 | 1 | 0 | 40 | 39 | 1 | 0 | 14 | 0 | 0 | 74.1% |
| test/parquet/corrupt | 17 | 17 | 0 | 0 | 17 | 17 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/parquet/delta_encoding | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/parquet/variant | 46 | 46 | 0 | 0 | 34 | 34 | 0 | 0 | 12 | 0 | 0 | 73.9% |
| test/planner | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sakila | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/aggregate | 247 | 246 | 1 | 0 | 214 | 213 | 0 | 1 | 33 | 0 | 0 | 86.6% |
| test/sql/alter | 135 | 135 | 0 | 0 | 110 | 110 | 0 | 0 | 25 | 0 | 0 | 81.5% |
| test/sql/aoc24 | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/append | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/attach | 116 | 106 | 10 | 0 | 109 | 100 | 5 | 4 | 7 | 0 | 0 | 94.0% |
| test/sql/binder | 44 | 44 | 0 | 0 | 39 | 39 | 0 | 0 | 5 | 0 | 0 | 88.6% |
| test/sql/cast | 53 | 53 | 0 | 0 | 38 | 38 | 0 | 0 | 15 | 0 | 0 | 71.7% |
| test/sql/catalog | 189 | 188 | 1 | 0 | 174 | 173 | 0 | 1 | 15 | 0 | 0 | 92.1% |
| test/sql/collate | 42 | 42 | 0 | 0 | 26 | 26 | 0 | 0 | 16 | 0 | 0 | 61.9% |
| test/sql/conjunction | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/connect | 7 | 2 | 5 | 0 | 5 | 0 | 0 | 5 | 2 | 0 | 0 | 71.4% |
| test/sql/constraints | 57 | 57 | 0 | 0 | 51 | 51 | 0 | 0 | 6 | 0 | 0 | 89.5% |
| test/sql/copy | 749 | 725 | 24 | 0 | 647 | 628 | 16 | 3 | 100 | 1 | 1 | 86.4% |
| test/sql/copy_database | 13 | 13 | 0 | 0 | 10 | 10 | 0 | 0 | 3 | 0 | 0 | 76.9% |
| test/sql/create | 18 | 18 | 0 | 0 | 15 | 15 | 0 | 0 | 3 | 0 | 0 | 83.3% |
| test/sql/cte | 107 | 107 | 0 | 0 | 79 | 79 | 0 | 0 | 28 | 0 | 0 | 73.8% |
| test/sql/delete | 25 | 25 | 0 | 0 | 25 | 25 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/detailed_profiler | 3 | 3 | 0 | 0 | 1 | 1 | 0 | 0 | 2 | 0 | 0 | 33.3% |
| test/sql/error | 23 | 23 | 0 | 0 | 15 | 15 | 0 | 0 | 8 | 0 | 0 | 65.2% |
| test/sql/execution | 5 | 5 | 0 | 0 | 1 | 1 | 0 | 0 | 4 | 0 | 0 | 20.0% |
| test/sql/explain | 10 | 10 | 0 | 0 | 8 | 8 | 0 | 0 | 2 | 0 | 0 | 80.0% |
| test/sql/export | 27 | 27 | 0 | 0 | 23 | 23 | 0 | 0 | 4 | 0 | 0 | 85.2% |
| test/sql/extensions | 18 | 14 | 4 | 0 | 14 | 10 | 1 | 3 | 4 | 0 | 0 | 77.8% |
| test/sql/filter | 24 | 24 | 0 | 0 | 20 | 20 | 0 | 0 | 4 | 0 | 0 | 83.3% |
| test/sql/function | 505 | 503 | 2 | 0 | 428 | 426 | 0 | 2 | 77 | 0 | 0 | 84.8% |
| test/sql/generated_columns | 40 | 40 | 0 | 0 | 38 | 38 | 0 | 0 | 2 | 0 | 0 | 95.0% |
| test/sql/index | 169 | 169 | 0 | 0 | 158 | 158 | 0 | 0 | 11 | 0 | 0 | 93.5% |
| test/sql/insert | 19 | 19 | 0 | 0 | 19 | 19 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/join | 204 | 204 | 0 | 0 | 176 | 176 | 0 | 0 | 28 | 0 | 0 | 86.3% |
| test/sql/json | 157 | 156 | 1 | 0 | 107 | 106 | 1 | 0 | 49 | 1 | 0 | 68.2% |
| test/sql/keywords | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/limit | 12 | 12 | 0 | 0 | 12 | 12 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/logging | 26 | 24 | 2 | 0 | 10 | 10 | 0 | 0 | 16 | 0 | 0 | 38.5% |
| test/sql/merge | 29 | 29 | 0 | 0 | 27 | 27 | 0 | 0 | 2 | 0 | 0 | 93.1% |
| test/sql/multi_file | 4 | 4 | 0 | 0 | 1 | 1 | 0 | 0 | 3 | 0 | 0 | 25.0% |
| test/sql/optimizer | 154 | 154 | 0 | 0 | 80 | 80 | 0 | 0 | 74 | 0 | 0 | 51.9% |
| test/sql/order | 40 | 40 | 0 | 0 | 39 | 39 | 0 | 0 | 1 | 0 | 0 | 97.5% |
| test/sql/ordinality | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/outofcore | 11 | 11 | 0 | 0 | 5 | 5 | 0 | 0 | 6 | 0 | 0 | 45.5% |
| test/sql/overflow | 7 | 7 | 0 | 0 | 7 | 7 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/parallelism | 78 | 77 | 1 | 0 | 74 | 73 | 0 | 1 | 4 | 0 | 0 | 94.9% |
| test/sql/parser | 71 | 71 | 0 | 0 | 64 | 64 | 0 | 0 | 7 | 0 | 0 | 90.1% |
| test/sql/peg_parser | 88 | 88 | 0 | 0 | 87 | 87 | 0 | 0 | 1 | 0 | 0 | 98.9% |
| test/sql/pg_catalog | 18 | 18 | 0 | 0 | 17 | 17 | 0 | 0 | 1 | 0 | 0 | 94.4% |
| test/sql/pivot | 43 | 43 | 0 | 0 | 35 | 35 | 0 | 0 | 8 | 0 | 0 | 81.4% |
| test/sql/pragma | 64 | 63 | 1 | 0 | 50 | 49 | 0 | 1 | 14 | 0 | 0 | 78.1% |
| test/sql/prepared | 46 | 45 | 1 | 0 | 41 | 40 | 0 | 1 | 5 | 0 | 0 | 89.1% |
| test/sql/profiling | 3 | 3 | 0 | 0 | 1 | 1 | 0 | 0 | 2 | 0 | 0 | 33.3% |
| test/sql/progress | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 0 | 0 | 0.0% |
| test/sql/progress_bar | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/projection | 19 | 19 | 0 | 0 | 16 | 16 | 0 | 0 | 3 | 0 | 0 | 84.2% |
| test/sql/returning | 7 | 7 | 0 | 0 | 7 | 7 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/sample | 29 | 28 | 1 | 0 | 25 | 24 | 0 | 1 | 4 | 0 | 0 | 86.2% |
| test/sql/secrets | 19 | 17 | 2 | 0 | 8 | 6 | 1 | 1 | 11 | 0 | 0 | 42.1% |
| test/sql/select | 9 | 9 | 0 | 0 | 8 | 8 | 0 | 0 | 1 | 0 | 0 | 88.9% |
| test/sql/serialization | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 0 | 3 | 0 | 0 | 0.0% |
| test/sql/setops | 30 | 30 | 0 | 0 | 26 | 26 | 0 | 0 | 4 | 0 | 0 | 86.7% |
| test/sql/settings | 57 | 56 | 1 | 0 | 48 | 47 | 1 | 0 | 9 | 0 | 0 | 84.2% |
| test/sql/show_select | 14 | 14 | 0 | 0 | 14 | 14 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/sql_export | 98 | 98 | 0 | 0 | 37 | 37 | 0 | 0 | 61 | 0 | 0 | 37.8% |
| test/sql/storage | 845 | 822 | 23 | 0 | 796 | 775 | 13 | 8 | 48 | 0 | 1 | 94.2% |
| test/sql/storage_version | 3 | 3 | 0 | 0 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/subquery | 125 | 125 | 0 | 0 | 109 | 109 | 0 | 0 | 16 | 0 | 0 | 87.2% |
| test/sql/table_function | 69 | 67 | 2 | 0 | 60 | 58 | 1 | 1 | 9 | 0 | 0 | 87.0% |
| test/sql/timezone | 24 | 24 | 0 | 0 | 14 | 14 | 0 | 0 | 10 | 0 | 0 | 58.3% |
| test/sql/topn | 24 | 24 | 0 | 0 | 22 | 22 | 0 | 0 | 2 | 0 | 0 | 91.7% |
| test/sql/tpcds | 13 | 13 | 0 | 0 | 6 | 6 | 0 | 0 | 7 | 0 | 0 | 46.2% |
| test/sql/tpch | 26 | 26 | 0 | 0 | 12 | 12 | 0 | 0 | 14 | 0 | 0 | 46.2% |
| test/sql/transactions | 84 | 84 | 0 | 0 | 77 | 77 | 0 | 0 | 7 | 0 | 0 | 91.7% |
| test/sql/trigger | 30 | 28 | 2 | 0 | 29 | 27 | 0 | 2 | 1 | 0 | 0 | 96.7% |
| test/sql/types | 572 | 571 | 1 | 0 | 486 | 485 | 0 | 1 | 85 | 1 | 0 | 85.0% |
| test/sql/unnest | 1 | 1 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/update | 42 | 42 | 0 | 0 | 42 | 42 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/upsert | 50 | 50 | 0 | 0 | 48 | 48 | 0 | 0 | 2 | 0 | 0 | 96.0% |
| test/sql/vacuum | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/variables | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/variant | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sql/vector_types | 3 | 3 | 0 | 0 | 2 | 2 | 0 | 0 | 1 | 0 | 0 | 66.7% |
| test/sql/window | 105 | 105 | 0 | 0 | 80 | 80 | 0 | 0 | 25 | 0 | 0 | 76.2% |
| test/sqlite | 4 | 4 | 0 | 0 | 4 | 4 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| test/sqlite/tags | 4 | 0 | 4 | 0 | 4 | 0 | 0 | 4 | 0 | 0 | 0 | 100.0% |
| test/sqlserver | 2 | 2 | 0 | 0 | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| **total** | 7024 | 6919 | 105 | 0 | 5922 | 5827 | 43 | 52 | 1097 | 3 | 2 | 84.3% |
