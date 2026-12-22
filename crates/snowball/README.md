# Snowball for roastedDuck's compatible FTS implementation

The stemmers of Snowball 3.0.0 in pure Rust: 36 algorithms with 115 names, and `none`. Names are
case-sensitive, and nothing is lowercased, normalized or trimmed: that is the job of the FTS analyzer.

DuckDB's fts extension bundles the C code that Snowball generates.
`scripts/snowball-generate.py` translates exactly that code to Rust, so the algorithms are the ones
DuckDB runs. It parses the few kinds of statements Snowball writes, and fails on anything else.
`src/runtime.rs` is a port of Snowball's runtime. `provenance.json` has the extension's commit, the hashes
of its C files, and the hashes of the Rust files made from them.

```sh
python3 scripts/snowball-generate.py --fts /path/to/duckdb-fts           # write the files
python3 scripts/snowball-generate.py --fts /path/to/duckdb-fts --check   # compare them
```

No Cargo build runs the script, and no C code is linked. The generated code and the runtime keep
Snowball's BSD-3-Clause license, in `LICENSE`.

`scripts/snowball-differential.py` compares `stem` with DuckDB and its official extension, for all
names. The words are made of the strings in the tables of each algorithm, words from a dictionary and random
letters.
