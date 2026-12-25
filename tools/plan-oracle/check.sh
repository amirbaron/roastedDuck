#!/usr/bin/env bash
# Compare committed binary plans against an independently built DuckDB 2.0.1.
# REF points to the source tree. The C++ runner never executes a SQL statement.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
ref=${REF:-"$root/.context/artifacts/duckdb-src/duckdb-2.0.1"}
build=${DUCKDB_BUILD_DIR:-"$ref/build/release"}
out=${CARGO_TARGET_DIR:-"$root/target"}/plan-oracle
plans="$root/crates/planner/tests/plans"
mkdir -p "$out"
"${CXX:-c++}" -std=c++17 -DNDEBUG -O1 \
    -I"$ref/src/include" -I"$ref/third_party/fmt/include" \
    -I"$ref/third_party/re2" -I"$ref/third_party/fast_float" \
    -I"$ref/third_party/utf8proc/include" \
    "$root/tools/plan-oracle/main.cpp" -L"$build/src" -lduckdb \
    -Wl,-rpath,"$build/src" -o "$out/reference"
"$root/scripts/sign.sh" "$out/reference"
"$out/reference" < "$plans/cases.sql" > "$out/current.hex"
cmp "$plans/duckdb-2.0.1.hex" "$out/current.hex"
printf '%s binary plans matched DuckDB 2.0.1\n' "$(wc -l < "$out/current.hex" | tr -d ' ')"
"$out/reference" --optimize < "$plans/projected.sql" > "$out/projected.hex"
cmp "$plans/projected-2.0.1.hex" "$out/projected.hex"
printf '%s optimized plans matched DuckDB 2.0.1\n' "$(wc -l < "$out/projected.hex" | tr -d ' ')"
