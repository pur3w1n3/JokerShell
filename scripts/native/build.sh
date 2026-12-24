#!/usr/bin/env bash
# Thin POSIX wrapper around scripts/native/build.py (cross-platform Python driver).
#
# Examples:
#   bash scripts/native/build.sh detect
#   bash scripts/native/build.sh check  --target x86_64-unknown-linux-gnu --locked --offline
#   bash scripts/native/build.sh build  --target aarch64-unknown-linux-gnu --locked --offline
#   bash scripts/native/build.sh deps-check --target x86_64-unknown-linux-gnu --offline
#   bash scripts/native/build.sh verify-binary --binary target/native/<triple>/release/JokerShell
#
# If desktop/Cargo.toml is missing, build.py prints a clear ERROR and exits 2.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if command -v python3 >/dev/null 2>&1; then
  PYTHON=python3
elif command -v python >/dev/null 2>&1; then
  PYTHON=python
else
  echo "ERROR: python3/python not found; Python 3.9+ is required for scripts/native/build.py" >&2
  exit 2
fi

exec "$PYTHON" "$SCRIPT_DIR/build.py" "$@"
