#!/usr/bin/env bash
# Clippy, then every test, then the console check, as CI runs them.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo clippy --workspace --all-targets
cargo test --workspace
bash scripts/console-check.sh
