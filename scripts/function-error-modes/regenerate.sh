#!/usr/bin/env bash
# Regenerates the fixtures of roastedDuck's error-mode tests (system_functions.rs,
# `error_mode_tests`) from C++ DuckDB 2.0.1: the error mode of every scalar and aggregate
# overload of its catalog, and `BoundCastExpression::CastCanThrow` for every pair of the types
# in mk_cast_pairs.py. errmodes.cpp links against the release build's libduckdb.
#
# Usage: scripts/function-error-modes/regenerate.sh
# Env:   REF (DuckDB 2.0.1 source root with build/release; default: the montreal workspace's copy)
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
REF="${REF:-/Users/amirbaron/conductor/workspaces/duckdb-rust/montreal/.context/artifacts/duckdb-src/duckdb-2.0.1}"
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT
clang++ -std=c++17 -O1 -I"$REF/src/include" -I"$REF/third_party/fmt/include" -I"$REF/third_party/re2" \
  "$ROOT/scripts/function-error-modes/errmodes.cpp" -L"$REF/build/release/src" -lduckdb \
  -Wl,-rpath,"$REF/build/release/src" -o "$OUT/errmodes"
FIXTURES="$ROOT/crates/roastedduck/tests/fixtures"
"$OUT/errmodes" > "$FIXTURES/function_error_modes_2.0.1.tsv"
python3 "$ROOT/scripts/function-error-modes/mk_cast_pairs.py" "$OUT/pairs.tsv"
"$OUT/errmodes" casts "$OUT/pairs.tsv" > "$FIXTURES/cast_can_throw_2.0.1.tsv"
wc -l "$FIXTURES/function_error_modes_2.0.1.tsv" "$FIXTURES/cast_can_throw_2.0.1.tsv"
