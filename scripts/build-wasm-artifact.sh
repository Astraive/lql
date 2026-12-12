#!/usr/bin/env bash
# Build the versioned LQL WASM bundle and generated language-catalog.json artifact.
#
# Usage:
#   bash scripts/build-wasm-artifact.sh [out_dir]
#
# Defaults to ./pkg if no output directory is provided.
set -euo pipefail

OUT_DIR="${1:-pkg}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

cd "$REPO_ROOT"

cargo build --target wasm32-unknown-unknown --release --lib
mkdir -p "$OUT_DIR"

wasm-bindgen \
  --target web \
  --out-dir "$OUT_DIR" \
  --out-name lql \
  target/wasm32-unknown-unknown/release/lql.wasm

cargo run --quiet --bin lql -- catalog > "$OUT_DIR/language-catalog.json"

echo "Built LQL WASM and catalog artifact in $OUT_DIR"
