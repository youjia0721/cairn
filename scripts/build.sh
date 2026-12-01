#!/usr/bin/env bash
# Build Cairn, making sure GCC's helpers resolve to the MinGW-w64 toolchain.
set -euo pipefail
export PATH="/d/toolchain/mingw64/bin:$PATH"
cd "$(dirname "$0")/.."
cargo build "$@"
