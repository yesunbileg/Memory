#!/usr/bin/env bash
# Build the distributable Linux x86-64 wheel used by the normal install.
set -euo pipefail
if [[ $(uname -s) != Linux || $(uname -m) != x86_64 || $# -gt 1 ]]; then
    printf '%s\n' 'Usage on Linux x86-64: bash scripts/build_linux_wheel.sh [OUTPUT_DIR]' >&2
    exit 2
fi
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
out=${1:-"$repo/dist"}
mkdir -p -- "$out"
out=$(cd -- "$out" && pwd -P)
cd -- "$repo"
target=${CARGO_TARGET_DIR:-"$repo/rust-core/target"}
mkdir -p -- "$target"
export CARGO_TARGET_DIR=$(cd -- "$target" && pwd -P)
cargo build --locked --release --manifest-path rust-core/Cargo.toml --bins
cargo build --locked --release --manifest-path rust-core/inventory-ffi/Cargo.toml
bin=$CARGO_TARGET_DIR/release
AI_MEMORY_BUILD_NATIVE_COMMAND=1 \
AI_MEMORY_BUILD_NATIVE_CONNECT=1 \
AI_MEMORY_BUILD_NATIVE_MEM=1 \
AI_MEMORY_BUILD_SYNC_CLOCK="$bin/memory-rust-sync-clock" \
AI_MEMORY_BUILD_NATIVE_CODEX_FIRST="$bin/memory-rust-codex-first" \
AI_MEMORY_BUILD_NATIVE_CLI="$bin/memory-rust-cli" \
AI_MEMORY_BUILD_NATIVE_MCP="$bin/memory-rust-mcp" \
AI_MEMORY_BUILD_NATIVE_HOST="$bin/memory-rust-native-discovery" \
AI_MEMORY_BUILD_NATIVE_DOCS="$bin/memory-rust-docs" \
AI_MEMORY_BUILD_NATIVE_TERMINAL="$bin/memory-rust-terminal" \
AI_MEMORY_BUILD_NATIVE_NOTEBOOKLM="$bin/memory-rust-notebooklm" \
AI_MEMORY_BUILD_NATIVE_PROVIDER_ADAPTER="$bin/memory-rust-provider-adapter" \
AI_MEMORY_BUILD_NATIVE_INGEST="$bin/memory-rust-ingest" \
AI_MEMORY_BUILD_NATIVE_MAINTENANCE="$bin/memory-rust-maintenance" \
AI_MEMORY_BUILD_NATIVE_INVENTORY_LIB="$bin/libmemory_rust_inventory.so" \
uv build --wheel --out-dir "$out"
