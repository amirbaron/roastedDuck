#!/usr/bin/env bash
# Builds `records` (records.cpp) against DuckDB 2.0.1 and its release build, with the
# `legacy_parser` extension compiled in.
#
# Usage: tools/cpp-records/build.sh DUCKDB_SRC LEGACY_PARSER_SRC OUT_DIR
#   DUCKDB_SRC         DuckDB 2.0.1 source tree whose build/release has src/libduckdb.dylib (or .so)
#   LEGACY_PARSER_SRC  duckdb-legacy-parser at the commit 2.0.1 pins
#                      (.github/config/extensions/legacy_parser.cmake: bcdf2761)
#   OUT_DIR            where the objects and the `records` binary go
# Env: JOBS (parallel compiles, default 3).
set -euo pipefail
DUCKDB="$1"
LEGACY="$2"
OUT="$3"
JOBS="${JOBS:-3}"
HERE="$(cd "$(dirname "$0")" && pwd)"
LIB="$DUCKDB/build/release/src"
mkdir -p "$OUT/obj"

INCLUDES=(-I"$LEGACY/src/include" -I"$LEGACY/third_party/libpg_query/include" -I"$DUCKDB/src/include")
for dir in fsst fmt/include hyperloglog fastpforlib skiplist ska_sort fast_float re2 miniz utf8proc/include \
  concurrentqueue pcg pdqsort tdigest mbedtls/include httplib jaro_winkler vergesort yyjson/include zstd/include; do
  INCLUDES+=(-I"$DUCKDB/third_party/$dir")
done
FLAGS=(-std=c++17 -O1 -DNDEBUG -DDUCKDB_BUILD_LIBRARY -w)

# The libpg_query library (its CMakeLists.txt), the extension, and the generator.
SOURCES=()
for name in postgres_parser pg_functions src_backend_parser_parser src_backend_parser_gram src_backend_nodes_list \
  src_backend_parser_scansup src_backend_nodes_makefuncs src_backend_nodes_value src_backend_parser_scan \
  src_common_keywords; do
  SOURCES+=("$LEGACY/third_party/libpg_query/$name.cpp")
done
while IFS= read -r source; do SOURCES+=("$source"); done < <(find "$LEGACY/src" -name '*.cpp' | sort)
SOURCES+=("$HERE/records.cpp")

object_of() {
  echo "$OUT/obj/$(basename "$(dirname "$1")")_$(basename "$1" .cpp).o"
}
OBJECTS=()
PENDING=()
for source in "${SOURCES[@]}"; do
  object="$(object_of "$source")"
  OBJECTS+=("$object")
  if [[ ! -f "$object" || "$source" -nt "$object" ]]; then
    PENDING+=("$source")
  fi
done
compile_one() {
  c++ "${FLAGS[@]}" "${INCLUDES[@]}" -c "$1" -o "$(object_of "$1")"
}
# In batches of JOBS (bash 3.2 has no `wait -n`); a failed compile fails the build.
pids=()
for source in "${PENDING[@]+"${PENDING[@]}"}"; do
  compile_one "$source" &
  pids+=($!)
  if [[ ${#pids[@]} -ge $JOBS ]]; then
    for pid in "${pids[@]}"; do wait "$pid"; done
    pids=()
  fi
done
for pid in "${pids[@]+"${pids[@]}"}"; do wait "$pid"; done
c++ "${OBJECTS[@]}" -L"$LIB" -lduckdb -Wl,-rpath,"$LIB" -o "$OUT/records"
echo "$OUT/records"
