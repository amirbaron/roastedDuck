#!/usr/bin/env bash
# Runs roastedDuck's own sqllogictest regressions (conformance/regressions/*.test) on both
# engines: C++ DuckDB 2.0.1 through the oracle shim and roastedDuck. Their expectations are
# what C++ 2.0.1 gives, so every file must pass on both; the script fails otherwise.
#
# Usage: scripts/regressions.sh [test files...]   (default: every file in conformance/regressions)
# Env: REF (DuckDB 2.0.1 source root with its release build, as for scripts/conformance.sh),
#      SHIM (oracle shim library; default: $CARGO_TARGET_DIR/oracle-shim, else the repository's
#      target/oracle-shim), SLT (a built slt binary; default: build it),
#      ENGINES (default "cpp rust"; "rust" runs roastedDuck alone and needs no C++ build, as CI
#      does).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ENGINES="${ENGINES:-cpp rust}"
FILES=("$@")
if [[ ${#FILES[@]} -eq 0 ]]; then
  FILES=("$ROOT"/conformance/regressions/*.test)
fi
# The target directory, relative to the repository when CARGO_TARGET_DIR is relative.
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
if [[ "$TARGET_DIR" != /* ]]; then
  TARGET_DIR="$ROOT/$TARGET_DIR"
fi
if [[ -z "${SLT:-}" ]]; then
  (cd "$ROOT" && cargo build --release -p slt >/dev/null)
  SLT="$TARGET_DIR/release/slt"
  "$ROOT/scripts/sign.sh" "$SLT"
fi
SHIM_ARGS=()
if [[ " $ENGINES " == *" cpp "* ]]; then
  if [[ -z "${SHIM:-}" ]]; then
    if [[ "$(uname)" == "Darwin" ]]; then
      SHIM="$TARGET_DIR/oracle-shim/libslt_oracle.dylib"
    else
      SHIM="$TARGET_DIR/oracle-shim/libslt_oracle.so"
    fi
  fi
  SHIM_ARGS=(--shim "$SHIM")
fi
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT
if [[ " $ENGINES " == *" cpp "* ]]; then
  if [[ -z "${REF:-}" ]]; then
    REF="$ROOT/.context/artifacts/duckdb-src/duckdb-2.0.1"
    if [[ ! -d "$REF" ]]; then
      REF="/Users/amirbaron/conductor/workspaces/duckdb-rust/montreal/.context/artifacts/duckdb-src/duckdb-2.0.1"
    fi
  fi
else
  # roastedDuck alone reads no C++ test data: the runner's working root (where
  # `__TEST_DIR__` lives) is a scratch directory.
  REF="${REF:-$OUT/root}"
  mkdir -p "$REF"
fi
failed=0
for engine in $ENGINES; do
  "$SLT" run --engine "$engine" --root "$REF" ${SHIM_ARGS[@]+"${SHIM_ARGS[@]}"} --jobs 1 \
    --timeout-secs 300 --out "$OUT/$engine.jsonl" "${FILES[@]}" >/dev/null
  python3 - "$engine" "$OUT/$engine.jsonl" <<'PY' || failed=1
import json, sys
engine, path = sys.argv[1], sys.argv[2]
bad = 0
for line in open(path):
    if not line.strip():
        continue
    row = json.loads(line)
    status = row["status"]
    print(f"{engine:4} {status:5} {row['file']}")
    if status != "pass":
        bad += 1
        print("     " + (row.get("failure") or {}).get("message", "").replace("\n", "\n     "))
sys.exit(1 if bad else 0)
PY
done
exit "$failed"
