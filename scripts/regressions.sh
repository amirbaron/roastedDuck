#!/usr/bin/env bash
# Runs roastedDuck's own sqllogictest regressions (conformance/regressions/*.test) on both
# engines: C++ DuckDB 2.0.1 through the oracle shim and roastedDuck. Their expectations are
# what C++ 2.0.1 gives, so every file must pass on both; the script fails otherwise.
#
# The cross-engine regressions (conformance/regressions/cross/<case>.write.test) check that each
# engine opens the files the other writes: every engine runs <case>.write.test, which writes
# its databases into $REGRESSION_CROSS_DIR (a scratch directory per writer), then every engine
# runs <case>.read.test on a copy of each writer's files. With DUCKDB_156_CLI (the official
# DuckDB 1.5.6 CLI), it also opens each writer's <case>_v1.5.0.db with <case>.v156.sql and must
# print <case>.v156.expected.
#
# Usage: scripts/regressions.sh [test files...]   (default: every file in conformance/regressions
#        and every case in conformance/regressions/cross)
# Env: REF (DuckDB 2.0.1 source root with its release build, as for scripts/conformance.sh),
#      SHIM (oracle shim library; default: $CARGO_TARGET_DIR/oracle-shim, else the repository's
#      target/oracle-shim), SLT (a built slt binary; default: build it), ENGINES (default
#      "cpp rust"; "rust" runs roastedDuck alone and needs no C++ build, as CI does),
#      DUCKDB_156_CLI (optional, see above).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ENGINES="${ENGINES:-cpp rust}"
FILES=()
CROSS=()
if [[ $# -eq 0 ]]; then
  FILES=("$ROOT"/conformance/regressions/*.test)
  CROSS=("$ROOT"/conformance/regressions/cross/*.write.test)
else
  for file in "$@"; do
    if [[ "$file" == *.write.test ]]; then
      CROSS+=("$(cd "$(dirname "$file")" && pwd)/$(basename "$file")")
    else
      FILES+=("$file")
    fi
  done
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
# macOS can choose the per-user system directory even when TMPDIR is set.
# Resolve relative paths before the runner switches to the reference root.
if [[ -n "${TMPDIR:-}" ]]; then
  scratch="$(cd "$TMPDIR" && pwd -P)"
  OUT="$(mktemp -d "$scratch/roastedduck-regressions.XXXXXXXX")"
else
  OUT="$(mktemp -d)"
fi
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

# run <engine> <label> <files...>: runs the files on the engine and prints one line per file;
# returns non-zero if one did not pass.
run() {
  local engine=$1 label=$2
  shift 2
  local out
  # Callers check run in an || list, which disables errexit inside the function.
  out="$(mktemp "$OUT/run.XXXXXX")" || return 1
  "$SLT" run --engine "$engine" --root "$REF" ${SHIM_ARGS[@]+"${SHIM_ARGS[@]}"} --jobs 1 \
    --timeout-secs 300 --out "$out" "$@" >/dev/null || return 1
  python3 - "$label" "$out" "$REF" "$@" <<'PY'
import json, sys
from pathlib import Path
label, path, root, *requested = sys.argv[1:]
root = Path(root).resolve()
expected = {(p if p.exists() else root / p).resolve() for p in map(Path, requested)}
bad = 0
seen = set()
for line in open(path):
    if not line.strip():
        continue
    row = json.loads(line)
    file = (root / row["file"]).resolve()
    if file in seen:
        sys.exit(f"{label}: duplicate result for {row['file']}")
    seen.add(file)
    status = row["status"]
    print(f"{label:4} {status:5} {row['file']}")
    if status != "pass":
        bad += 1
        detail = (row.get("failure") or {}).get("message") or row.get("reason") or "no diagnostic"
        print("     " + detail.replace("\n", "\n     "))
if not seen:
    sys.exit(f"{label}: runner returned no results")
if all(p.is_file() for p in expected) and seen != expected:
    sys.exit(f"{label}: missing results {expected - seen}, unexpected results {seen - expected}")
sys.exit(1 if bad else 0)
PY
}

failed=0
if [[ ${#FILES[@]} -gt 0 ]]; then
  for engine in $ENGINES; do
    run "$engine" "$engine" "${FILES[@]}" || failed=1
  done
fi
for write in ${CROSS[@]+"${CROSS[@]}"}; do
  case="${write%.write.test}"
  for writer in $ENGINES; do
    written="$OUT/cross-$writer"
    rm -rf "$written"
    mkdir -p "$written"
    REGRESSION_CROSS_DIR="$written" run "$writer" "$writer" "$write" || { failed=1; continue; }
    for reader in $ENGINES; do
      copy="$OUT/cross-$writer-$reader"
      rm -rf "$copy"
      cp -R "$written" "$copy"
      REGRESSION_CROSS_DIR="$copy" run "$reader" "$writer>$reader" "$case.read.test" || failed=1
    done
    if [[ -n "${DUCKDB_156_CLI:-}" && -f "$case.v156.sql" ]]; then
      name="$(basename "$case")"
      copy="$OUT/cross-$writer-v156"
      rm -rf "$copy"
      cp -R "$written" "$copy"
      actual="$OUT/$name.$writer.v156.out"
      (cd "$copy" && "$DUCKDB_156_CLI" -csv "${name}_v1.5.0.db" <"$case.v156.sql" >"$actual" 2>&1) || true
      if diff -u "$case.v156.expected" "$actual" >"$OUT/v156.diff"; then
        echo "$writer>1.5.6 pass  $case.v156.sql"
      else
        echo "$writer>1.5.6 fail  $case.v156.sql"
        sed 's/^/     /' "$OUT/v156.diff"
        failed=1
      fi
    fi
  done
done
exit "$failed"
