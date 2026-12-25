#!/usr/bin/env bash
# Runs DuckDB's shell tests (tools/shell/tests, pytest) against a shell binary.
#
# Usage: scripts/shell-tests.sh [--binary rust|cpp|PATH] [--no-build] [pytest arguments...]
#   --binary rust  roastedDuck at target/release/roastedDuck (default; built and signed first)
#   --binary cpp   the reference C++ CLI, to get the baseline
#   --binary PATH  any shell binary
#   --no-build     skip `cargo build` (rust only)
# Extra arguments go to pytest (e.g. `-k test_dump` or a test file of tools/shell/tests).
# Env: REF (DuckDB 2.0.1 source root), PYTEST (default: a venv in $TMP_ROOT/shell-venv,
# created on first use), TMP_ROOT (where the venv and the run directory live).
#
# The tests run from a scratch directory with `data` and `test` linking to the DuckDB
# tree, as they read files such as data/csv/... and test/storage/bc/... by relative path,
# and write a few files of their own there.
#
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REF="${REF:-$ROOT/.context/artifacts/duckdb-src/duckdb-2.0.1}"
REF="$(cd "$REF" && pwd)"
if [[ -z "${TMP_ROOT:-}" ]]; then
  if [[ "${CONDUCTOR_IS_LOCAL:-}" == 1 ]]; then
    [[ -d "$ROOT/.context/artifacts" ]] || { echo "Missing workspace artifact storage" >&2; exit 1; }
    TMP_ROOT="$ROOT/.context/artifacts/shell-tests"
  else
    TMP_ROOT="${CARGO_TARGET_DIR:-$ROOT/target}/shell-tests"
  fi
fi
mkdir -p "$TMP_ROOT"
TMP_ROOT="$(cd "$TMP_ROOT" && pwd)"
export PATH="$HOME/.cargo/bin:$PATH"
export PYTHONDONTWRITEBYTECODE=1
# The upstream highlighting tests explicitly opt in to ANSI output. A
# parent runner's NO_COLOR would override that choice on both binaries.
unset NO_COLOR
BINARY=rust
BUILD=1
PYTEST_ARGS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --binary) BINARY="$2"; shift 2 ;;
    --no-build) BUILD=0; shift ;;
    *.py*)
      if [[ -f "${1%%::*}" ]]; then
        PYTEST_ARGS+=("$(cd "$(dirname "${1%%::*}")" && pwd)/$(basename "$1")")
      elif [[ -f "$REF/tools/shell/tests/${1%%::*}" ]]; then
        PYTEST_ARGS+=("$REF/tools/shell/tests/$1")
      else
        PYTEST_ARGS+=("$1")
      fi
      shift ;;
    *) PYTEST_ARGS+=("$1"); shift ;;
  esac
done

case "$BINARY" in
  rust)
    TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
    if [[ "$TARGET" != /* ]]; then TARGET="$PWD/$TARGET"; fi
    if [[ $BUILD -eq 1 ]]; then
      cargo build --locked --release -p roastedduck-cli --manifest-path "$ROOT/Cargo.toml"
      "$ROOT/scripts/sign.sh" "$TARGET/release/roastedDuck"
    fi
    SHELL_BINARY="$TARGET/release/roastedDuck"
    ;;
  cpp) SHELL_BINARY="$REF/build/release/duckdb" ;;
  *) SHELL_BINARY="$(cd "$(dirname "$BINARY")" && pwd)/$(basename "$BINARY")" ;;
esac

if [[ -z "${PYTEST:-}" ]]; then
  VENV="$TMP_ROOT/shell-venv"
  if [[ ! -x "$VENV/bin/pytest" ]]; then
    python3 -m venv "$VENV"
    "$VENV/bin/pip" install --disable-pip-version-check --no-cache-dir --quiet pytest
  fi
  PYTEST="$VENV/bin/pytest"
fi

RUN_DIR="$(mktemp -d "$TMP_ROOT/run-$(basename "$SHELL_BINARY").XXXXXXXX")"
trap 'rm -rf "$RUN_DIR"' EXIT
ln -sfn "$REF/data" "$RUN_DIR/data"
ln -sfn "$REF/test" "$RUN_DIR/test"
# Test files or ids given replace the whole directory.
TESTS=("$REF/tools/shell/tests")
for arg in "${PYTEST_ARGS[@]+"${PYTEST_ARGS[@]}"}"; do
  [[ "$arg" == *.py* ]] && TESTS=()
done
# Upstream dot commands embed unquoted paths. Keep the lexical workspace
# path even when the artifact symlink resolves to a volume containing spaces.
if [[ -z "${SHELL_TEST_TMP_ALIAS:-}" && "$RUN_DIR" != *[[:space:]]* && "$(cd "$RUN_DIR" && pwd -P)" == *[[:space:]]* ]]; then
  export SHELL_TEST_TMP_ALIAS="$RUN_DIR/pytest"
  PYTEST_ARGS+=("-p" "shell_ssd_tmp_path" "--basetemp=$SHELL_TEST_TMP_ALIAS")
fi
# Neither binary should load a developer's init file or append to their history.
mkdir -p "$RUN_DIR/home" "$RUN_DIR/tmp"
export HOME="$RUN_DIR/home" TMPDIR="$RUN_DIR/tmp"
unset DUCKDB_HISTORY
cd "$RUN_DIR"
# The tests import their conftest as `tools.shell.tests.conftest`.
PYTHONPATH="$ROOT/scripts:$REF${PYTHONPATH:+:$PYTHONPATH}" "$PYTEST" -p no:cacheprovider -q -rfEs \
  "${PYTEST_ARGS[@]+"${PYTEST_ARGS[@]}"}" "${TESTS[@]+"${TESTS[@]}"}" --shell-binary "$SHELL_BINARY"
