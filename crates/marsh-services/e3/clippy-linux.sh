#!/usr/bin/env bash
# clippy for the Linux-only code paths (pins), in the guest toolchain.
set -euo pipefail
REPO=$(cd "$(dirname "$0")/../../.." && pwd)
docker run --rm -v "$REPO":/src:ro -v e3-target:/target \
  -v "$HOME/.cargo/registry":/usr/local/cargo/registry -v "$HOME/.cargo/config.toml":/usr/local/cargo/config.toml:ro \
  -w /src -e CARGO_TARGET_DIR=/target-clippy \
  rust:1.100.0-bookworm@sha256:75d26c23c24cc6ea1cdabf0714a6bff8fd7bf3248716043fd7ae86dac7f41b94 \
  sh -c 'rustup component add clippy >/dev/null 2>&1; cargo clippy --locked -p marsh-services --all-targets --features dev-harness,test-breaks -- -D warnings 2>&1 | tail -30; cargo test --locked -p marsh-services --lib 2>&1 | grep "test result"'
