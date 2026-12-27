#!/usr/bin/env bash
set -euo pipefail

cargo test --locked --release
cargo test --locked --release --manifest-path gui/Cargo.toml
/usr/bin/python3 -B nautilus/test_status.py
/usr/bin/python3 -B tests/test_update.py
