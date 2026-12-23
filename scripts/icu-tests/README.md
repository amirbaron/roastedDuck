# ICU sort key control

`sort_key_control.py --cli ... --oracle ... --out ...` compares the exact sort keys of
roastedDuck and DuckDB for every collation the reference lists, plus keyword and BCP 47
forms. The Unicode fixture contains normalization variants, combining marks, scripts,
emoji, NUL and NULL. It records the raw CSV and hashes, and requires both runs to succeed
and to return the expected number of rows before it compares bytes.

The SQL files that need ICU are part of the corpus (`scripts/conformance.sh`), the public
C API's collation functions are checked by `scripts/capi-tests/collation-controls.py`, and
the calendars and time zones by the unit tests of `crates/icu`.
