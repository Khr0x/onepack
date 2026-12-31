#!/usr/bin/env bash
# Run with the conformance virtual environment on PATH.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --locked -p onepack-server -p onepack-cli
exec python3 -B tests/conformance-pypi/e2e.py "${CARGO_TARGET_DIR:-target}/debug"
