#!/usr/bin/env bash
# Runs DuckDB's sqllogictest corpus against roastedduck, compares with the C++ reference
# results, enforces the ratchet and refreshes the dashboard.
#
# Usage: scripts/conformance.sh [--update] [test paths...]   (default: the whole corpus)
#   --update   add newly passing files to conformance/passing.txt
# A targeted run checks only the selected files. Only a complete run refreshes
# rust.jsonl and the tracked dashboard. rust-run.jsonl contains the latest ordinary run.
# SLT_EXTRA_OPTIONS runs write rust-custom.jsonl and check the same ratchet, but
# cannot refresh the ordinary dashboard or promote configuration-specific passes.
# Env: REF (DuckDB 2.0.1 source root with its release build; default: the workspace's
#      .context/artifacts/duckdb-src/duckdb-2.0.1, else the shared montreal checkout),
#      JOBS (parallel workers, default 1).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [[ -z "${REF:-}" ]]; then
  REF="$ROOT/.context/artifacts/duckdb-src/duckdb-2.0.1"
  if [[ ! -d "$REF" ]]; then
    REF="/Users/amirbaron/conductor/workspaces/duckdb-rust/montreal/.context/artifacts/duckdb-src/duckdb-2.0.1"
  fi
fi
JOBS="${JOBS:-1}"
UPDATE=0
if [[ "${1:-}" == "--update" ]]; then UPDATE=1; shift; fi
if [[ -n "${SLT_EXTRA_OPTIONS:-}" && $UPDATE -eq 1 ]]; then
  echo "Cannot update ordinary conformance results with SLT_EXTRA_OPTIONS set. Unset it and rerun --update." >&2
  exit 2
fi
PATHS=("$@")
[[ ${#PATHS[@]} -eq 0 ]] && PATHS=(test)

cd "$ROOT"
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --locked --release -p slt -j "${CARGO_BUILD_JOBS:-$JOBS}" >/dev/null
CONFORMANCE_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
if [[ "$CONFORMANCE_TARGET_DIR" != /* ]]; then
  CONFORMANCE_TARGET_DIR="$ROOT/$CONFORMANCE_TARGET_DIR"
fi
"$ROOT/scripts/sign.sh" "$CONFORMANCE_TARGET_DIR/release/slt"
SLT="$CONFORMANCE_TARGET_DIR/release/slt"
OUT="$CONFORMANCE_TARGET_DIR/slt"
mkdir -p "$OUT"
RUN="$OUT/rust-run.jsonl"
if [[ -n "${SLT_EXTRA_OPTIONS:-}" ]]; then
  RUN="$OUT/rust-custom.jsonl"
  echo "Checking a custom configuration. Results will be written to $RUN."
fi

"$SLT" run --engine rust --root "$REF" --jobs "$JOBS" --timeout-secs 300 \
  --out "$RUN" "${PATHS[@]}" | sed -n '/^group/,$p'

# Never fill missing verdicts from an earlier build or a different reference.
SCOPE=--partial
if [[ ${#PATHS[@]} -eq 1 && "${PATHS[0]%/}" == test ]]; then SCOPE=--full; fi
"$SLT" ratchet check "$SCOPE" "$RUN"
if [[ "$SCOPE" == --full && -z "${SLT_EXTRA_OPTIONS:-}" ]]; then
  cp "$RUN" "$OUT/rust.jsonl"
  "$SLT" compare conformance/reference-cpp.jsonl "$OUT/rust.jsonl" --out conformance/dashboard.md
fi
if [[ $UPDATE -eq 1 ]]; then
  "$SLT" ratchet update "$SCOPE" "$RUN"
fi
echo "listed files: $(awk 'NF && $1 !~ /^#/ {n++} END {print n+0}' conformance/passing.txt)"
