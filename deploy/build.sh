#!/usr/bin/env bash
# Build the static musl binaries and pack them for a release, into tmp/out:
#
#   bin/<arch>/tinycloudinit
#   tinycloudinit-v<version>-<arch>-linux-musl.tar.gz
#   SHA256SUMS                 of the archives and of the binaries in them
#
# Paths, owners and times are fixed, so that a commit and a compiler give one hash.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$PWD
out=$root/tmp/out
rm -rf "$out"
mkdir -p "$out"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
export SOURCE_DATE_EPOCH
target_dir=${CARGO_TARGET_DIR:-$root/target}
sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
# The toolchain's own linker does for both architectures.
linker=$sysroot/lib/rustlib/$host/bin/rust-lld
[[ -x $linker ]] || { echo "no rust-lld at $linker" >&2; exit 1; }
rustc --version

for arch in x86_64 aarch64; do
  target=$arch-unknown-linux-musl
  rustup target add "$target"
  RUSTFLAGS="-C target-feature=+crt-static -C linker=$linker -C linker-flavor=ld.lld \
    --remap-path-prefix=$root=/src --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo" \
    cargo build --locked --release --target "$target"
  binary=$out/bin/$arch/tinycloudinit
  install -D -m 755 "$target_dir/$target/release/tinycloudinit" "$binary"
  if readelf -lW "$binary" | grep -q INTERP; then
    echo "$binary is not static" >&2
    exit 1
  fi

  name=tinycloudinit-v$version-$arch-linux-musl
  stage=$(mktemp -d)
  install -m 755 "$binary" "$stage/tinycloudinit"
  install -m 644 systemd/tinycloudinit.service systemd/tinycloudinit-network.service README.md LICENSE docs/no-systemd.md "$stage/"
  tar -C "$stage" --sort=name --owner=0 --group=0 --numeric-owner --mtime="@$SOURCE_DATE_EPOCH" \
    -cf - . | gzip -n -9 >"$out/$name.tar.gz"
  rm -r "$stage"
done
(cd "$out" && sha256sum ./*.tar.gz bin/*/tinycloudinit | sed 's, \./, ,' | tee SHA256SUMS)
ls -l "$out"/bin/*/
