#!/usr/bin/env bash
# What a plain `sc-build` runs: the source checks, the release binaries, and a
# boot of the x86_64 one on a system without systemd, shadow-utils or a shell.
set -euo pipefail
cd "$(dirname "$0")/.."

deploy/check-stubs.sh
cargo fmt --all --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
deploy/build.sh
test/boot/run.sh tmp/out/bin/x86_64/tinycloudinit
