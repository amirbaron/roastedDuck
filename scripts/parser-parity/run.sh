#!/usr/bin/env bash
# Parse-tree parity of roastedDuck's parser with DuckDB 2.0.1 (milestone M2, see
# docs/v2.0-parser-port.md): json_serialize_sql of every statement of the corpus by the C++
# 2.0.1 CLI and by roastedDuck, compared after normalizing both to a common shape.
#
# Usage: scripts/parser-parity/run.sh [statements.jsonl]
#   statements.jsonl: `cargo run -p corpus -- extract --tests <2.0.1>/test` output
#   (default: $CARGO_TARGET_DIR/corpus/statements.jsonl)
# Env: DUCKDB_CLI (the C++ 2.0.1 CLI), CARGO_TARGET_DIR.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
STATEMENTS="${1:-$TARGET/corpus/statements.jsonl}"
OUT="$TARGET/parity"
mkdir -p "$OUT"
cd "$ROOT"
cargo build -p roastedduck-parser --example json_dump >/dev/null
if [[ ! -f "$OUT/cpp201.jsonl" ]]; then
  python3 "$ROOT/scripts/parser-parity/cpp_serialize.py" "$STATEMENTS" "$OUT/cpp201.jsonl"
fi
"$TARGET/debug/examples/json_dump" "$STATEMENTS" "$OUT/rust.jsonl"
python3 "$ROOT/scripts/parser-parity/compare.py" "$OUT/cpp201.jsonl" "$OUT/rust.jsonl" "$STATEMENTS" "$OUT/report.txt"
