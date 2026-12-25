#!/usr/bin/env bash
# Cross-engine file-format checks between C++ DuckDB 2.0.1 and roastedDuck.
#
# 1. Each engine runs write.sql, writing Parquet, CSV and JSON files into a directory of its own.
# 2. The files of the two writers are compared byte for byte (sha256); the script lists the files
#    that differ (expected only where a format embeds something engine-specific, e.g. the
#    `created_by` string of a Parquet footer).
# 3. Each engine runs read.sql on the files of each writer. Every output must equal C++ reading
#    its own files, so roastedDuck reads C++'s files like C++ does, C++ reads roastedDuck's files
#    like its own, and roastedDuck reads its own files like C++ reads its own.
#
# Usage: scripts/format-tests/run.sh [output directory]
# Env: CPP_CLI (default: the 2.0.1 release build next to the repository's reference sources),
#      RD_CLI (default: $CARGO_TARGET_DIR/release/roastedDuck), CPP_ARGS (default: -no-agent),
#      MEMORY_LIMIT (default: 3GB per process).
# Exits non-zero if an output differs. The engines run one after the other, never at once.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
CPP_CLI="${CPP_CLI:-/Users/amirbaron/conductor/workspaces/duckdb-rust/montreal/.context/artifacts/duckdb-src/duckdb-2.0.1/build/release/duckdb}"
RD_CLI="${RD_CLI:-$TARGET_DIR/release/roastedDuck}"
CPP_ARGS="${CPP_ARGS:--no-agent}"
MEMORY_LIMIT="${MEMORY_LIMIT:-3GB}"
OUT="${1:-$(mktemp -d)}"
mkdir -p "$OUT"

# The command line of each engine (the paths may contain spaces).
read -r -a CPP_EXTRA <<<"$CPP_ARGS"

# run_sql <engine> <sql file> <files directory> <output file>
run_sql() {
  local engine=$1 sql=$2 dir=$3 out=$4
  local tmp="$OUT/tmp-$engine"
  mkdir -p "$tmp"
  {
    echo "SET memory_limit = '$MEMORY_LIMIT';"
    echo "SET temp_directory = '$tmp';"
    echo "SET max_temp_directory_size = '20GB';"
    sed "s#@DIR@#$dir#g" "$sql"
  } | if [[ "$engine" == cpp ]]; then
    nice -n 19 "$CPP_CLI" ${CPP_EXTRA[@]+"${CPP_EXTRA[@]}"} -csv
  else
    nice -n 19 "$RD_CLI" -csv
  fi >"$out" 2>&1 || true
  rm -rf "$tmp"
}

failed=0
for writer in cpp rust; do
  rm -rf "$OUT/files-$writer"
  mkdir -p "$OUT/files-$writer"
  run_sql "$writer" "$HERE/write.sql" "$OUT/files-$writer" "$OUT/write-$writer.out"
  if [[ -s "$OUT/write-$writer.out" ]]; then
    echo "write $writer: unexpected output"
    sed 's/^/     /' "$OUT/write-$writer.out"
    failed=1
  fi
done

echo "== byte identity (sha256 of each file)"
identical=0
different=0
for file in $(cd "$OUT/files-cpp" && find . -type f | sort); do
  name="${file#./}"
  if [[ ! -f "$OUT/files-rust/$name" ]]; then
    echo "missing   $name (roastedDuck did not write it)"
    failed=1
    continue
  fi
  a="$(shasum -a 256 "$OUT/files-cpp/$name" | cut -d' ' -f1)"
  b="$(shasum -a 256 "$OUT/files-rust/$name" | cut -d' ' -f1)"
  if [[ "$a" == "$b" ]]; then
    echo "identical $name"
    identical=$((identical + 1))
  else
    echo "different $name ($(wc -c <"$OUT/files-cpp/$name" | tr -d ' ') vs $(wc -c <"$OUT/files-rust/$name" | tr -d ' ') bytes)"
    different=$((different + 1))
  fi
done
echo "identical: $identical, different: $different"

echo "== reads (each engine on each writer's files, against C++ reading its own)"
for writer in cpp rust; do
  for reader in cpp rust; do
    run_sql "$reader" "$HERE/read.sql" "$OUT/files-$writer" "$OUT/read-$writer-$reader.out"
    # the directory of the files appears in some outputs: make it the same for every writer
    sed -i.bak "s#$OUT/files-$writer#@DIR@#g" "$OUT/read-$writer-$reader.out"
    rm -f "$OUT/read-$writer-$reader.out.bak"
  done
done
for pair in cpp-rust rust-cpp rust-rust; do
  if diff -u "$OUT/read-cpp-cpp.out" "$OUT/read-$pair.out" >"$OUT/read-$pair.diff"; then
    echo "pass  writer>reader ${pair/-/>}"
  else
    echo "fail  writer>reader ${pair/-/>} (see $OUT/read-$pair.diff)"
    head -40 "$OUT/read-$pair.diff" | sed 's/^/     /'
    failed=1
  fi
done
if grep -qi "error" "$OUT/read-cpp-cpp.out"; then
  echo "note: the reference output has errors:"
  grep -i "error" "$OUT/read-cpp-cpp.out" | sed 's/^/     /'
fi
exit "$failed"
