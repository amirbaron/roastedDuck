# ICU: DuckDB 2.0.1 contract

Upstream: `extension/icu` of the engine at commit `8d78114e` (v2.0.1). DuckDB 2.0 no longer
contains the ICU library: collations and calendars are its own code, with data generated
from the Unicode Consortium's and the IANA time zone tables.

Implementation: `crates/icu`, a port of that code file by file, with the same data
(`crates/icu/data`; `scripts/icu-collation-data.py` converts DuckDB's collation tables).
It is linked into every build and loaded from the start; `LOAD icu` works and changes nothing.
No ICU library, in any language, is used.

Surface: collations and `icu_sort_key`, `TIMESTAMPTZ` and `TIMESTAMPTZ_NS` functions and
casts, the settings `TimeZone` and `Calendar`, `pg_timezone_names()`,
`icu_calendar_names()`, and `range`/`generate_series` over `TIMESTAMPTZ`.

Acceptance:

- The files of the SQL corpus that contain `require icu` give DuckDB's verdict. Of the 129,
  126 pass, `install_and_load.test` and `autoloading_types.test` need an extension
  repository and are skipped, and `duckdb_functions.test_slow` counts the placeholders of functions
  whose extension is not loaded yet, of which roastedDuck has none.
- `scripts/icu-tests/sort_key_control.py` compares the sort keys of every collation.
- Casts and `strftime` in every calendar and time zone give what DuckDB gives.

The last two comparisons covered 141 collations, 18 calendars and 10,041 time zone casts
without a difference (2026-12-22).
