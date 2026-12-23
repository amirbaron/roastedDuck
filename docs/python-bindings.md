# Python client

The Python client is duckdb-python 2.0.1, pinned in [`python/upstream.json`](../python/upstream.json). Its
Python files (`python/duckdb`, `python/_duckdb-stubs`, `python/adbc_driver_duckdb`) are upstream's, unchanged
except for the distribution's name in `_version.py`. `crates/python` is the native module `_duckdb` they
call, written with PyO3 on the Rust engine. It has the names, signatures, docstrings, `repr`, pickling and
errors of upstream's module.

## Design

In 2.0 relations and expressions are Python code that writes SQL. The native module keeps what needs the
engine: connections, results, conversions, scans of Python data, functions, `map`, file systems and types.

| Upstream | Here |
|---|---|
| `src/duckdb_python.cpp`, nanobind's `def` | `lib.rs`, `function.rs`, `class.rs` |
| `src/engine` | `engine/`: statements, results and shared tables, without anything of Python's |
| `src/pyconnection.cpp` | `connection/` |
| `src/pyconnection/seam.cpp` | `seam/`: what the relational layer asks of a connection |
| `src/pyresult.cpp`, `src/native/python_objects.cpp` | `result.rs`, `to_python.rs` |
| `src/native/python_conversion.cpp` | `from_python/` |
| `src/numpy`, `src/pandas` | `numpy/` for results, `scan/` for scans |
| `src/arrow` | `arrow/` |
| `src/python_udf.cpp`, `src/map.cpp`, `src/pyappender.cpp`, `src/pyfilesystem.cpp` | `python_udf/`, `map.rs`, `appender/`, `files/` |
| `src/typing` | `sqltype.rs` |

Upstream's rules for the interpreter lock (the GIL) hold here too:

1. A call releases the lock before it waits for the engine.
2. The threads of a query take the lock in one place, `gil.rs`, which refuses when the interpreter exits.
3. Python code inside a query cannot use that query's connection. A busy connection refuses a second
   call; it never waits.
4. A Python error becomes an engine error where it is raised, under the lock.
5. An exit hook ends every running result before the interpreter goes away (`shutdown.rs`).

`function.rs` binds functions itself instead of using PyO3's signatures, because the texts of wrong calls
and the docstrings are part of the interface and upstream's tests read them.

Results in Arrow's and NumPy's form are made by the threads of the query, which hand over finished batches
in order (`crates/execution/src/operators/result_unit.rs`).

## Wheels

CPython 3.12 and every later version share one wheel of the stable ABI (`cp312-abi3`), as upstream's do;
3.11 has its own. maturin cannot put a native module at the top level beside packages, so it builds
`duckdb/_duckdb` and `scripts/python-package/lift_module.py` moves it. The build backend of `pyproject.toml`
does this for `pip`, and `scripts/release/complete_wheels.py` for a release.

The stable ABI costs a few percent where many small Python objects are made and nothing elsewhere. Against a
wheel for 3.13 alone, `fetchall` of a million rows takes 8% longer, `df` and `append` 6 to 8%, `executemany`
6%; small queries, relation chains and Arrow stay within 5%. The wheels have the same size.

## What was checked

On 2026-12-23, macOS arm64, wheels built without LTO. "Reference" is the official 2.0.1 wheel.

| Upstream's tests, unmodified | Reference | Rust |
|---|---|---|
| `tests/fast`, Python 3.13 | 18,030 passed, 7 failed, 123 skipped, 165 xfailed | 18,059 passed, 17 failed, 91 skipped, 158 xfailed |
| `tests/fast`, 3.11 | 18,027 / 6 / 127 / 165 | 18,055 / 17 / 95 / 158 |
| `tests/fast`, 3.12 | 18,027 / 6 / 127 / 165 | 18,054 / 18 / 95 / 158 |
| `tests/fast`, 3.14 | 18,026 / 7 / 127 / 165 | 18,054 / 18 / 95 / 158 |
| `tests/fast`, 3.15 | 18,002 / 6 / 131 / 165 | 18,029 / 18 / 99 / 158 |
| `tests/slow`, `tests/coverage` | 90 passed, 2 skipped | the same |
| `tests/extensions` | 39 passed, 5 skipped | the same |

The verdicts differ for 43 of the 18,325 tests of `tests/fast`, the same ones on every version:

- 32 run here and are skipped in the reference: the TPC-H and TPC-DS translations need extensions that this
  engine has built in.
- 7 fail because they pass: upstream marks them `xfail(strict=True)` for defects of DuckDB.
- 4 fail because they read nanobind's leak report or a nanobind signature.

The other 6 failures are the reference's own.

One more, `test_joining_two_lazy_polars_frames_of_one_connection_settles`, is a race in both engines: it uses a
connection while a thread of Polars may still have it. Repeated alone it failed 9 of 30 times with the
reference and 27 of 30 here, where a refusal comes in 1 µs instead of 130.

`compare.py` finds 11 of 5,656 outcomes different, `surface.py` 48 of 578 names; all are kinds listed under
the differences. Databases, WALs and Parquet files written by one client read alike in the other.

Repeat them with two virtual environments, one with `duckdb==2.0.1` and one with our wheel, and the test
dependencies of upstream's `pyproject.toml` in both:

```sh
T=scripts/python-tests
python3 $T/run-upstream.py $CPP $CHECKOUT out/cpp
python3 $T/run-upstream.py $RUST $CHECKOUT out/rust --reference out/cpp/junit.xml
python3 $T/compare.py $CPP $RUST out/compare    # what upstream's tests leave open, 49 scripts
python3 $T/surface.py $CPP $RUST                # every name, docstring and type of the native module
python3 $T/cross-engine-files.py $CPP $RUST out/files
$RUST $T/adbc-package-journey.py --rust --work out/adbc
python3 $T/benchmark.py $CPP $RUST
python3 $T/memory.py $CPP $RUST
```

## Speed and memory

Same machine and wheels, Python 3.13, both clients in turn while other work ran on the machine; the released
profile has LTO, which was not measured. Times are Rust over C++.

- Upstream's 180 benchmarks: geometric mean 0.81.
- `fetchall` 0.49, small queries 0.57 to 0.74, relation chains 0.88 to 0.94, text filters over Arrow and
  Polars 0.72, `TIMETZ` rows about 0.2.
- `fetchnumpy`, `df`, `arrow`, `polars`, the appender, `append`, `repr`, number filters and grouping over
  frames: 0.94 to 1.13.
- Slower: strings in `object` columns 1.3 to 1.5 (they are copied out of Python), `LIMIT` of 100,000 rows 1.12
  to 1.14 (the join and the sort of the late materialization), `fetchone` in a loop 1.1 to 1.2.
- `executemany` of single rows is 0.5 to 0.7 when DuckDB has to bind again because a value is not of the type
  of its column, and 1.1 to 1.5 when it can keep the plan, which this engine makes anew each time.
- Import: 49 ms against 53 ms. Peak memory: 95 to 100% of DuckDB's for data frames and NumPy, 2 to 6% (3 to 6 MiB,
  24 MiB for `fetchall` of a million rows) more elsewhere.

The module is 119 MB on disk without LTO and the wheel 36 MB; the official module is 51 MB.

## Differences

[conformance/divergences.md](../conformance/divergences.md#python-client) lists every one.
