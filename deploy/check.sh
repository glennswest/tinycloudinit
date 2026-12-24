#!/usr/bin/env bash
# What a plain `sc-build` runs: the source checks, the release binaries, and a
# boots of the x86_64 one: without systemd, shadow-utils or a shell, and on Fedora.
set -euo pipefail
cd "$(dirname "$0")/.."

deploy/check-stubs.sh
cargo fmt --all --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
deploy/build.sh
test/boot/run.sh tmp/out/bin/x86_64/tinycloudinit
test/boot/systemd.sh tmp/out/bin/x86_64/tinycloudinit
