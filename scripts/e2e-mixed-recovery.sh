#!/usr/bin/env bash
# Exercise a real schema-5 origin and an isolated Linux restore target.
set -euo pipefail
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
ulimit -c 0
unset ONEPACK_FAULT_ABORT_AFTER_BLOB_PERSIST ONEPACK_TOKEN ONEPACK_DATA_DIR
ref=01a4049a205469bdc93c4589af76d12659624771
target=${CARGO_TARGET_DIR:-target}
if [[ -z ${ONEPACK_V1_BIN_DIR:-} ]]; then
  git archive "$ref" | tar -xf - -C "$work"
  cargo build --locked --manifest-path "$work/Cargo.toml" --target-dir "$work/target" \
    -p onepack-server -p onepack-cli
  ONEPACK_V1_BIN_DIR="$work/target/debug"
fi
# Never replace a normal developer binary with a fault-injection build.
cargo build --locked --target-dir "$target/mixed-recovery" -p onepack-server -p onepack-cli \
  --features onepack-server/fault-injection
image=$(docker build -q -f tests/mixed-recovery/Containerfile .)
python3 -B tests/mixed-recovery/e2e.py "$ONEPACK_V1_BIN_DIR" "$target/mixed-recovery/debug" "$image"
