---
template: home.html
hide:
  - toc
  - navigation
---

## Familiar interfaces. An independent implementation.

Run analytical SQL over local data, embed the engine in an application, or use
the selected Python, Go, and Swift clients. roastedDuck ports the engine to Rust
while targeting the SQL and storage behavior of **DuckDB 2.0.1**.

This is a **public preview**. The compatibility target has extensive recorded
differential testing, with known exceptions. It is independently maintained;
it is not an official DuckDB release or an endorsed replacement.

## Start with your workload

| Your starting point | Where to go |
| --- | --- |
| Explore a file or run SQL | [Install the shell](install.md), then [run a query](quickstart.md) |
| Work in a notebook or application | [Python](python.md) |
| Embed in a service | [Go](go.md) or [C API / ADBC](capi.md) |
| Build an Apple application | [Swift](swift.md) |
| Evaluate the tradeoffs | [Benchmarks](benchmarks.md) and [compatibility](compatibility.md) |

## Less memory on the measured workloads

On an Apple M4 Pro, roastedDuck 2.0.1 needs **55–77% less memory** than DuckDB 2.0.1 for the queries of
TPC-H SF10 and ClickBench, and takes **5–21% longer**. These are geometric means over the queries of each
suite, with 1 and 14 threads. Single queries differ a lot: one takes 2.9 times as long, and the
largest peak in ClickBench with one thread shrinks by only 11%.

The [benchmarks](benchmarks.md) show the averages, every query and the exceptions. There are no
measurements for Linux.

## Built on a substantial foundation

The work builds on DuckDB's algorithms, interfaces, tests, and community.
The Rust engine, shell, selected clients, and public evidence are available
under [MIT and retained third-party licenses](license.md).

The [architecture guide](architecture.md) explains the crate boundaries.
The [contributor guide](contributing.md) explains how to report a mismatch,
run focused tests, and improve the next release.
