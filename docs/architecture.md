# roastedduck architecture and conventions

How the port is put together and the rules every change follows. The plan is in
[`porting-plan.md`](porting-plan.md), the move to DuckDB 2.0 in
[`v2.0-port-plan.md`](v2.0-port-plan.md).

## Crates

Dependencies point downwards only.

| Crate | Package | DuckDB counterpart |
|---|---|---|
| `crates/common` | `roastedduck-common` | `common/exception`, `ErrorData`, constants |
| `crates/types` | `roastedduck-types` | `common/types` (LogicalType, Value, Vector, DataChunk), vector kernels |
| `crates/serde` | `roastedduck-serde` | `common/serializer` (binary + JSON) |
| `crates/ast` | `roastedduck-ast` | `parser/*` node classes (generated from serialization specs) |
| `crates/pg-parser` | `roastedduck-pg-parser` | `third_party/libpg_query` |
| `crates/zstd` | `roastedduck-zstd` | `third_party/zstd` (zstd 1.5.6: the encoder, frame for frame, and the decoder) |
| `crates/crypto` | `roastedduck-crypto` | `common/encryption_*` (`EncryptionState`, `EncryptionKeyManager`, nonces, tags, key derivation) and the AES/SHA-256 part of `third_party/mbedtls`, on RustCrypto's `aes-gcm`, `ctr` and `sha2` |
| `crates/buffer` | `roastedduck-buffer` | `storage/buffer`, `StandardBufferManager`, temporary files, `TemporaryMemoryManager`, `ArenaAllocator` |
| `crates/row` | `roastedduck-row` | `common/types/row` (TupleDataCollection, partitioning, row matcher, row aggregates), `common/types/column` (ColumnDataCollection), `common/sort` |
| `crates/function` | `roastedduck-function` | `function/*` definitions (ScalarFunction, cast functions, ...) |
| `crates/functions` | `roastedduck-functions` | builtin function library (`function/scalar`, `core_functions`, ...) |
| `crates/catalog` | `roastedduck-catalog` | `catalog/*`, catalog part of `transaction/*` |
| `crates/storage` | `roastedduck-storage` | `storage/*`, the storage half of `transaction/*`, `execution/index` |
| `crates/parser` | `roastedduck-parser` | `parser/*` (the PEG parser and its transformer) |
| `crates/planner` | `roastedduck-planner` | `planner/*` (binder, bound expressions, logical operators) |
| `crates/optimizer` | `roastedduck-optimizer` | `optimizer/*` |
| `crates/execution` | `roastedduck-execution` | `execution/*` (physical operators, pipelines, executor) |
| `crates/arrow` | `roastedduck-arrow` | `common/arrow`, `function/table/arrow` |
| `crates/csv` | `roastedduck-csv` | `execution/operator/csv_scanner`, `function/table/copy_csv.cpp` |
| `crates/{json,parquet,icu,autocomplete,tpch,tpcds}` | `roastedduck-<name>` | `extension/<name>` |
| `crates/httpfs`, `crates/aws` | `roastedduck-httpfs`, `roastedduck-aws` | the httpfs, azure and aws extensions |
| `crates/postgres`, `crates/quack` | `roastedduck-postgres`, `roastedduck-quack` | the postgres_scanner and quack extensions |
| `crates/hnsw`, `crates/snowball` | `roastedduck-hnsw`, `roastedduck-snowball` | the graph of the vss extension, the stemmers of the fts extension |
| `crates/roastedduck` | `roastedduck` | `main/*` (DuckDB, Connection, ClientContext, results), and the SQL side of the avro, excel, fts and vss extensions |
| `crates/capi` | `roastedduck-capi` (`libduckdb`) | `main/capi` |
| `crates/shell` | `roastedduck-cli` (`roastedDuck` binary; internal `roastedduck_cli` library) | `tools/shell` |
| `tools/slt` | conformance runner | `test/sqlite` |
| `tools/bench` | benchmark harness | `benchmark/` |

A new subsystem gets its own crate, following the same table.

## Porting rules

- **Behaviour is defined by DuckDB 2.0.1.** Results, error text, file bytes and C API
  behaviour must match. When unsure, build the shell of the `v2.0.1` tag and compare.
  Where DuckDB crashes or returns a wrong result, ours is right, and
  [`divergences.md`](../conformance/divergences.md) says so.
- **Port the algorithm, not the syntax.** Keep DuckDB's structure (same operators, same
  phases, same names where they help navigation) but write idiomatic Rust: enums for
  closed sets, traits for open sets, `Result` instead of exceptions, ownership instead of
  raw pointers.
- **Error messages are copied verbatim**, including punctuation. `roastedduck_common::Error`
  renders `"<Kind> Error: <message>"` exactly like `ErrorData`.
- **Unimplemented is an error, never a crash or a wrong answer.** Return
  `Error::not_implemented(..)` for anything not ported yet.
- Generated code (from DuckDB's specs or tables) is checked in, marked as generated, and
  reproducible with a documented command.

## Code rules

- `cargo fmt --all` and `cargo clippy --workspace --all-targets` clean under the workspace
  lints (pedantic). No `unwrap`/`expect`/`panic!` in library code; tests may use them.
- `unsafe` only where the data layout requires it (vector buffers, `StringT`, the C API).
  Every block has a `// SAFETY:` comment. Wrap it in safe APIs inside the owning module.
- Public items have doc comments. Comments explain *why*; they don't narrate the code.
- The DuckDB engine is implemented in Rust. The owner explicitly permits
  third-party native crypto, including OpenSSL and ring (2026-11-01). Their native
  build dependencies are allowed; this does not permit linking the C++ DuckDB engine.

## Vectors and kernels

- `Vector` has DuckDB's representations: flat, constant, dictionary (child always flat),
  sequence, plus list/struct/array children and shared string heaps.
- Kernels read inputs through `Vector::unified::<T>()` and should use the helpers in
  `roastedduck_types::kernels` (or equivalent fast paths): constant inputs produce constant
  outputs, and flat inputs without NULLs take a tight loop. Never convert row by row
  through `Value` in hot paths.
- Strings returned by a kernel that point into an input's heap need
  `result.add_heap_references(input)`; otherwise copy them with `add_string`.

## Operators

- A physical operator implements `PhysicalOperator` plus one or more of the typed traits
  `Source`, `Operator`, `Sink`, each with `Global` (shared, `Sync`) and `Local`
  (per-thread) state types. The executor sees the type-erased versions.
- Pipelines break at sinks (`parallel::meta_pipeline`, DuckDB's `MetaPipeline` /
  `BuildPipelines`). A sink's finalized global state is passed to the same operator's
  source and operator roles.
- Execution follows DuckDB's `src/parallel`: every meta pipeline gets an event stack
  (initialize → pipeline → prepare finish → finish → complete) linked by the pipelines'
  dependencies; events queue tasks on the database's `TaskScheduler` (`SET threads`), and
  the thread running the query works on its own tasks until the query completes.
- An operator opts into parallelism with `parallel_source` / `parallel_operator` /
  `parallel_sink` (default: sequential) and states its row order with `source_order` /
  `operator_order` / `sink_order_dependent`. Sources that number their output in batches
  (`supports_batch_index`, `Source::batch_index`) let order-dependent sinks such as the
  batch result collector run in parallel and still keep the order. A sink with more
  parallel work after `finalize` schedules it in stages through `finalize_tasks` /
  `execute_finalize_task` (DuckDB's sink-specific finalize events).
- Operators must be correct when run on several threads with separate local states;
  merge in `combine`, finish in `finalize`. Results must not depend on the number of
  threads except where DuckDB's do not either (row order without `ORDER BY`).
- A sink that cannot take a chunk yet returns `SinkResult::Blocked` after keeping the
  task's `ExecutionContext::interrupt_state` (DuckDB's `InterruptState`); the task is
  descheduled with the chunk and rescheduled when the sink calls the state back. The
  streaming result collectors block this way once `streaming_buffer_size` bytes are
  buffered (`operators/buffered_data.rs`, DuckDB's `SimpleBufferedData` and
  `BatchedBufferedData`), and each fetch lets them go on until the buffer is full again.

## Testing

- **Unit tests** next to the code for invariants and edge cases.
- **Conformance**: `tools/slt` runs DuckDB's sqllogictest corpus against roastedduck and the C++
  oracle. `conformance/passing.txt` is a ratchet: a file that passes must keep passing.
  Run `scripts/conformance.sh [--update] [paths]` after every merge of engine work.
- **Oracle tests** for value-level behaviour (casts, formatting, functions): generate
  inputs, ask the reference CLI, and compare byte for byte.
- **Benchmarks**: `tools/bench` runs DuckDB's benchmark suites on both engines;
  `bench/baseline.json` is the performance and memory ratchet.

## Working in parallel

- Each change is scoped to one subsystem and the test directories that exercise it.
- Agents work in their own git worktree branches and start from the commit they are given.
  They don't edit crates owned by another running task; additive changes to shared crates
  (new modules, new enum variants) are kept minimal and rebased before handing over.
