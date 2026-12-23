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
# The CD's network-config (version 2) is applied by `--network` before anything
# else; the server's (version 1) comes over an address that it then replaces, and
# gives the two cards each other's names. `dhcp` is init.rs, which only records
# how it was called.
#
# The third card is wired to dhcpv6_server.py. On it the CD's configuration puts a
# bond, on that a bridge, and on that a VLAN with a DHCPv6 address; the server's
# puts a bridge that takes only name servers by DHCPv6, and a VLAN on eth1.
#
# The kernel is that of this machine. init.rs makes the checks.
set -euo pipefail
binary=$(realpath "$1")
cd "$(dirname "$0")"
repo=$(cd ../.. && pwd)
mkdir -p "$repo/tmp"
work=$(mktemp -d "$repo/tmp/boot.XXXXXX")
server=
wire=
trap '[[ -z $server$wire ]] || kill $server $wire 2>/dev/null || true; rm -rf "$work"' EXIT

release=$(uname -r)
kernel=/lib/modules/$release/vmlinuz
[[ -r $kernel ]] || kernel=/boot/vmlinuz-$release
for need in "$kernel" "/lib/modules/$release/modules.dep"; do
  [[ -r $need ]] || { echo "boot test: $need is missing" >&2; exit 1; }
done
for tool in qemu-system-x86_64 xorriso cpio python3 ssh-keygen; do
  command -v "$tool" >/dev/null || { echo "boot test: $tool is missing" >&2; exit 1; }
done
echo "== boot test on Linux $release =="

tree=$work/root
mkdir -p "$tree"/{etc,proc,sys,dev,run,root,modules,usr/bin,usr/sbin,var/lib}
rustc --edition=2021 -D warnings --target x86_64-unknown-linux-musl -C opt-level=2 -C panic=abort \
  -C target-feature=+crt-static -C linker-flavor=ld.lld \
  -C linker="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/rust-lld" \
  init.rs -o "$tree/init"
install -m 755 "$binary" "$tree/usr/sbin/tinycloudinit"
ln -s /init "$tree/usr/bin/dhcp"
ln -s ../run/resolv.conf "$tree/etc/resolv.conf"
# The host key of the http case, made for this run.
ssh-keygen -q -t ed25519 -N '' -C '' -f "$work/hostkey"
cut -d' ' -f1,2 "$work/hostkey.pub" >"$tree/expected-host-key"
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
for module in ahci sr_mod isofs e1000e bonding bridge 8021q; do add_module "$module"; done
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
echo 'ssh_pwauth: false' >>"$work/cd/user-data"
cat >"$work/cd/network-config" <<'EOF'
network:
  version: 2
  ethernets:
    first:
      match: {macaddress: "52:54:00:00:00:01"}
      set-name: lan0
      mtu: 1400
      addresses: [10.0.2.20/24, "fd00:1::20/64"]
      gateway4: 10.0.2.2
      nameservers: {addresses: [10.0.2.53], search: [boot.example]}
    third:
      match: {macaddress: "52:54:00:00:00:03"}
      set-name: port0
  vlans:
    br0.5: {id: 5, link: br0, dhcp6: true}
  bridges:
    br0:
      interfaces: [bond0]
      addresses: [10.77.0.1/24]
      parameters: {stp: false, forward-delay: 0, path-cost: {bond0: 50}}
  bonds:
    # The kernel's driver makes a bond of this name when it is loaded.
    bond0:
      interfaces: [third]
      parameters: {mode: active-backup, mii-monitor-interval: 100, primary: third}
EOF
seed "$work/web/seed" iid-server from-server
{
  echo 'disable_root: true'
  echo 'ssh_pwauth: "yes"'
  echo 'ssh_keys:'
  echo '  ed25519_private: |'
  sed 's/^/    /' "$work/hostkey"
} >>"$work/web/seed/user-data"
cat >"$work/web/seed/network-config" <<'EOF'
version: 1
config:
- type: physical
  name: eth1
  mac_address: "52:54:00:00:00:01"
  subnets:
  - type: static
    address: 10.0.2.21
    netmask: 255.255.255.0
    gateway: 10.0.2.2
    routes:
    - {destination: 192.0.2.0/24, gateway: 10.0.2.9}
- type: physical
  name: eth0
  mac_address: "52:54:00:00:00:02"
  subnets:
  - type: dhcp
- type: physical
  name: eth2
  mac_address: "52:54:00:00:00:03"
- type: bridge
  name: br1
  bridge_interfaces: [eth2]
  params: {bridge_stp: 'off', bridge_fd: 0}
  subnets:
  - type: ipv6_dhcpv6-stateless
- type: vlan
  name: eth1.7
  vlan_link: eth1
  vlan_id: 7
  mtu: 1400
  subnets:
  - {type: static, address: 10.7.0.1/24}
- type: nameserver
  address: 10.0.2.53
  search: boot.example
EOF
xorriso -as mkisofs -quiet -V cidata -J -r -o "$work/cidata.iso" "$work/cd" 2>/dev/null
python3 -u -m http.server --bind 127.0.0.1 --directory "$work/web" 0 >"$work/http.log" 2>&1 &
server=$!
for _ in $(seq 50); do
  port=$(sed -n 's/.* port \([0-9]*\) .*/\1/p' "$work/http.log" | head -1)
  [[ -z $port ]] || break
  sleep 0.1
done
[[ -n $port ]] || { echo "boot test: no HTTP server" >&2; exit 1; }

read -r wire_port qemu_port < <(python3 -c '
import socket
ends = [socket.socket(socket.AF_INET, socket.SOCK_DGRAM) for _ in range(2)]
for end in ends:
    end.bind(("127.0.0.1", 0))
print(*(end.getsockname()[1] for end in ends))')
python3 dhcpv6_server.py "$wire_port" >"$work/wire.log" 2>&1 &
wire=$!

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
nic=(-netdev user,id=a -device e1000e,netdev=a,mac=52:54:00:00:00:01
  -netdev user,id=b,restrict=on -device e1000e,netdev=b,mac=52:54:00:00:00:02
  -netdev socket,id=c,udp=127.0.0.1:$wire_port,localaddr=127.0.0.1:$qemu_port
  -device e1000e,netdev=c,mac=52:54:00:00:00:03)
boot cd "ds=nocloud port=$port" "${nic[@]}" \
  -drive "file=$work/cidata.iso,media=cdrom,readonly=on,format=raw"
# The host name that init.rs expects is only in the seed on the server.
boot http "ds=nocloud;s=http://10.0.2.2:$port/seed;i=iid-cmdline port=$port" "${nic[@]}"
echo "== asked of the DHCPv6 server =="
sort "$work/wire.log" | uniq -c
for asked in "solicit vlan=5" "request vlan=5" "renew vlan=5" "information-request vlan=0"; do
  grep -qxF "$asked" "$work/wire.log" || { echo "boot test: no $asked" >&2; failed=1; }
done
exit "$failed"
