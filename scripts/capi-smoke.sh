#!/usr/bin/env bash
# Builds roastedduck's libduckdb and runs C checks compiled against DuckDB's own duckdb.h.
# Dev-only: needs a C compiler and the reference DuckDB source tree (REF).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REF="${REF:-${DUCKDB_REF:-$ROOT/.context/artifacts/duckdb-src/duckdb-2.0.1}}"
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
cargo build --locked --release -p roastedduck-capi --manifest-path "$ROOT/Cargo.toml"
case "$(uname)" in
  Darwin) library=libduckdb.dylib ;;
  *) library=libduckdb.so ;;
esac
"$ROOT/scripts/sign.sh" "$TARGET/release/$library"
OUT="$TARGET/capi-smoke"
mkdir -p "$OUT"
tests=(smoke)
if [[ -d "$REF/test/api/capi/v1" ]]; then
  tests+=(dml_cte_stream profile_appender)
fi
for test in "${tests[@]}"; do
  cc -std=c11 -Wall -Werror -I "$REF/src/include" "$ROOT/crates/capi/tests/$test.c" \
    -L "$TARGET/release" -lduckdb -Wl,-rpath,"$TARGET/release" -o "$OUT/$test"
  "$ROOT/scripts/sign.sh" "$OUT/$test"
  "$OUT/$test"
done
