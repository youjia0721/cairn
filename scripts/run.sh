#!/usr/bin/env bash
set -euo pipefail
export PATH="/d/toolchain/mingw64/bin:$PATH"
cd "$(dirname "$0")/.."
cargo run -p cairn-app "$@"
