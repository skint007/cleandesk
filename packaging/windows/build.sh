#!/bin/bash
# Builds the Windows programs into target/win/x86_64-pc-windows-gnu/release. Needs Docker.
# Arguments go to `cargo build`, for example: packaging/windows/build.sh -p cleandesk-agent
set -euo pipefail
cd "$(dirname "$0")/../.."
docker build -q -t cleandesk-windows packaging/windows >/dev/null
mkdir -p target/win "$HOME/.cargo/registry"
docker run --rm -v "$HOME/.cargo/registry:/usr/local/cargo/registry" -v "$PWD:/src" \
    -e CARGO_TARGET_DIR=/src/target/win cleandesk-windows cargo build --release "$@"
