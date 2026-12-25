#!/usr/bin/env bash
# Rewrites the frozen C++ records of the native tests with DuckDB 2.0.1 (records.cpp). Each
# file keeps its inputs (its first columns); the outputs are what `records` writes for them.
#
# Usage: tools/cpp-records/regenerate.sh DUCKDB_SRC LEGACY_PARSER_SRC BUILD_DIR
#   (the arguments of build.sh; the records are written in this checkout)
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
RECORDS="$("$(dirname "$0")/build.sh" "$1" "$2" "$3" | tail -n 1)"
if [[ -x "$ROOT/scripts/sign.sh" ]]; then
  "$ROOT/scripts/sign.sh" "$RECORDS" > /dev/null
fi

# regenerate FILE COLUMNS MODE...: feed the FILE's input COLUMNS to `records MODE...`.
regenerate() {
  local file="$ROOT/$1" columns="$2"
  shift 2
  local output
  output="$(mktemp)"
  cut -f "$columns" "$file" | "$RECORDS" "$@" > "$output"
  mv "$output" "$file"
  echo "$1: $(wc -l < "$file" | tr -d ' ') records in ${file#"$ROOT"/}"
}

regenerate crates/function/tests/data/raw_cast_names_2.0.1.tsv 1,2 cast-names
regenerate crates/functions/tests/data/native_current_query_2.0.1.tsv 1 current-query
regenerate crates/roastedduck/tests/data/aggregate_identity_2.0.1.tsv 1,2 aggregate-identity
regenerate crates/parser/tests/fixtures/native_names_2.0.1.tsv 1,2 select legacy
regenerate crates/parser/tests/fixtures/native_names_peg_2.0.1.tsv 1,2 select peg
regenerate crates/parser/tests/fixtures/raw_queries_2.0.1.tsv 1,2 select legacy
regenerate crates/parser/tests/fixtures/raw_statements_2.0.1.tsv 1,2 statements
regenerate crates/parser/tests/fixtures/dml_names_2.0.1.tsv 1,2 dml-names
regenerate crates/parser/tests/fixtures/json_serialize_sql_2.0.1.tsv 1 json-serialize-sql
regenerate crates/common/tests/data/error_metadata_2.0.1.tsv 1,2 error-metadata
regenerate crates/ast/tests/data/unbound_show_names_2.0.1.tsv 1,2 unbound-show-names
regenerate crates/roastedduck/tests/data/json_copy_names_2.0.1.tsv 1,2 json-copy
