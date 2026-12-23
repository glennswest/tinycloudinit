#!/usr/bin/env bash
# Boot tinycloudinit in QEMU as StormCOS Lite runs it (docs/no-systemd.md): a
# static Rust init starts it, and the root has no systemd, no shadow-utils and
# no shell. Each case is one boot, with the seed on
#
#   cd     a `cidata` CD
#   http   ds=nocloud;s=<url> on the kernel command line, the network coming up
#          only after tinycloudinit has started
#
#   test/boot/run.sh BINARY       an x86_64 tinycloudinit
#
# The kernel is that of this machine. init.rs makes the checks.
set -euo pipefail
binary=$(realpath "$1")
cd "$(dirname "$0")"
repo=$(cd ../.. && pwd)
mkdir -p "$repo/tmp"
work=$(mktemp -d "$repo/tmp/boot.XXXXXX")
server=
trap '[[ -z $server ]] || kill "$server" 2>/dev/null || true; rm -rf "$work"' EXIT

release=$(uname -r)
kernel=/lib/modules/$release/vmlinuz
[[ -r $kernel ]] || kernel=/boot/vmlinuz-$release
for need in "$kernel" "/lib/modules/$release/modules.dep"; do
  [[ -r $need ]] || { echo "boot test: $need is missing" >&2; exit 1; }
done
for tool in qemu-system-x86_64 xorriso cpio python3; do
  command -v "$tool" >/dev/null || { echo "boot test: $tool is missing" >&2; exit 1; }
done
echo "== boot test on Linux $release =="

tree=$work/root
mkdir -p "$tree"/{etc,proc,sys,dev,run,root,modules,usr/sbin,var/lib}
rustc --edition=2021 -D warnings --target x86_64-unknown-linux-musl -C opt-level=2 -C panic=abort \
  -C target-feature=+crt-static -C linker-flavor=ld.lld \
  -C linker="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/rust-lld" \
  init.rs -o "$tree/init"
install -m 755 "$binary" "$tree/usr/sbin/tinycloudinit"
echo 'root:x:0:0:root:/root:/init' >"$tree/etc/passwd"
echo 'root:x:0:' >"$tree/etc/group"

# The drivers this machine's kernel has as modules, each after what it needs.
count=0
add_module() {
  local line file each
  line=$(grep -E "/$1\.ko[^:/]*:" "/lib/modules/$release/modules.dep") || return 0 # built in
  file=${line%%:*}
  for each in $(printf '%s\n' ${line#*:} | tac) "$file"; do
    grep -qxF "$each" "$work/added" 2>/dev/null && continue
    echo "$each" >>"$work/added"
    count=$((count + 1))
    case $each in
      *.xz) xz -dc "/lib/modules/$release/$each" ;;
      *.zst) zstd -qdc "/lib/modules/$release/$each" ;;
      *) cat "/lib/modules/$release/$each" ;;
    esac >"$tree/modules/$(printf %03d "$count").ko"
  done
}
for module in ahci sr_mod isofs e1000e; do add_module "$module"; done
(cd "$tree" && find . | cpio -o -H newc --quiet) | gzip -1 >"$work/initramfs"

key="ssh-ed25519 EXAMPLE$RANDOM$RANDOM boot-test"
seed() { # directory instance hostname
  mkdir -p "$1"
  printf 'instance-id: %s\nlocal-hostname: %s\n' "$2" "$3" >"$1/meta-data"
  cat >"$1/user-data" <<EOF
#cloud-config
users:
  - name: core
    gecos: Core User
    groups: [wheel]
    lock_passwd: false
    passwd: "\$6\$EXAMPLE\$hash"
    ssh_authorized_keys:
      - $key
ssh_authorized_keys:
  - $key
write_files:
  - path: /etc/boot-test
    content: written
    permissions: '0640'
    owner: core:wheel
runcmd:
  - [/init, ran]
EOF
}
seed "$work/cd" iid-cd from-cd
seed "$work/web/seed" iid-server from-server
xorriso -as mkisofs -quiet -V cidata -J -r -o "$work/cidata.iso" "$work/cd" 2>/dev/null
python3 -u -m http.server --bind 127.0.0.1 --directory "$work/web" 0 >"$work/http.log" 2>&1 &
server=$!
for _ in $(seq 50); do
  port=$(sed -n 's/.* port \([0-9]*\) .*/\1/p' "$work/http.log" | head -1)
  [[ -z $port ]] || break
  sleep 0.1
done
[[ -n $port ]] || { echo "boot test: no HTTP server" >&2; exit 1; }

failed=0
boot() { # case kernel-arguments qemu-arguments...
  local name=$1 append=$2
  shift 2
  echo "== boot test: $name =="
  timeout 180 qemu-system-x86_64 -machine q35,accel=kvm:tcg -cpu max -m 1024 -no-reboot \
    -display none -monitor none -serial stdio -kernel "$kernel" -initrd "$work/initramfs" \
    -append "console=ttyS0 quiet panic=-1 case=$name $append" "$@" </dev/null | tee "$work/$name.log" || true
  if grep -q "BOOT-TEST-PASSED $name" "$work/$name.log"; then
    echo "== boot test: $name passed =="
  else
    echo "== boot test: $name FAILED ==" >&2
    failed=1
  fi
}
nic=(-netdev user,id=net -device e1000e,netdev=net)
boot cd "ds=nocloud" -drive "file=$work/cidata.iso,media=cdrom,readonly=on,format=raw" -nic none
boot http "ds=nocloud;s=http://10.0.2.2:$port/seed;i=iid-cmdline" "${nic[@]}"
if ! grep -q 'GET /seed/user-data' "$work/http.log"; then
  echo "boot test: the seed was not fetched" >&2
  failed=1
fi
exit "$failed"
