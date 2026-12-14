#!/usr/bin/env bash
# Runs roastedDuck's own sqllogictest regressions (conformance/regressions/*.test) on both
# engines: C++ DuckDB 2.0.1 through the oracle shim and roastedDuck. Their expectations are
# what C++ 2.0.1 gives, so every file must pass on both; the script fails otherwise.
#
# Usage: scripts/regressions.sh [test files...]   (default: every file in conformance/regressions)
# Env: REF (DuckDB 2.0.1 source root with its release build, as for scripts/conformance.sh),
#      SHIM (oracle shim library; default: slt's), SLT (a built slt binary; default: build it).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [[ -z "${REF:-}" ]]; then
  REF="$ROOT/.context/artifacts/duckdb-src/duckdb-2.0.1"
  if [[ ! -d "$REF" ]]; then
    REF="/Users/amirbaron/conductor/workspaces/duckdb-rust/montreal/.context/artifacts/duckdb-src/duckdb-2.0.1"
  fi
fi
FILES=("$@")
if [[ ${#FILES[@]} -eq 0 ]]; then
  FILES=("$ROOT"/conformance/regressions/*.test)
fi
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
if [[ -z "${SLT:-}" ]]; then
  (cd "$ROOT" && cargo build --release -p slt >/dev/null)
  SLT="$TARGET_DIR/release/slt"
  "$ROOT/scripts/sign.sh" "$SLT"
fi
SHIM_ARGS=()
if [[ -n "${SHIM:-}" ]]; then
  SHIM_ARGS=(--shim "$SHIM")
fi
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT
failed=0
for engine in cpp rust; do
  "$SLT" run --engine "$engine" --root "$REF" "${SHIM_ARGS[@]}" --jobs 1 --timeout-secs 300 \
    --out "$OUT/$engine.jsonl" "${FILES[@]}" >/dev/null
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
