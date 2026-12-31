#!/usr/bin/env bash
# Real npm clients, disposable loopback registry and empty caches.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --locked -p onepack-server -p onepack-cli
exec python3 -B tests/conformance-npm/e2e.py "${CARGO_TARGET_DIR:-target}/debug"
