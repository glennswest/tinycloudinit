#!/usr/bin/env bash
# Boot a Fedora system in QEMU with the two units of tinycloudinit, once for each
# network manager and seed: NetworkManager (nm) and systemd-networkd (networkd),
#
#   *-cd     the seed on a `cidata` CD, whose network-config is there before the
#            manager starts
#   *-http   the seed on a server, reached over DHCP; the manager gets the
#            configuration while it runs
#
#   test/boot/systemd.sh BINARY       an x86_64 tinycloudinit
#
# The system is made of this machine's Fedora release, from its package mirrors,
# without root. check-systemd.sh makes the checks in it.
set -euo pipefail
# The build user's own (077) would close the system's directories to its services.
umask 022
binary=$(realpath "$1")
cd "$(dirname "$0")"
repo=$(cd ../.. && pwd)
mkdir -p "$repo/tmp"
work=$(mktemp -d "$repo/tmp/systemd.XXXXXX")
source ./lib.sh
need_tools qemu-system-x86_64 xorriso cpio python3 dnf rpm2cpio systemd-sysusers depmod
echo "== boot test with systemd on Linux $release =="

packages=(systemd systemd-udev systemd-networkd NetworkManager dbus-broker fedora-release
  bash coreutils grep sed gawk iproute kmod util-linux shadow-utils)
mkdir -p "$work/rpms"
dnf -y -q --setopt=install_weak_deps=False --setopt=cachedir="$work/dnf" \
  download --resolve --alldeps --arch x86_64 --arch noarch --destdir "$work/rpms" "${packages[@]}"

tree=$work/root
mkdir -p "$tree"/{boot,dev,etc,home,mnt,opt,proc,root,run,srv,sys,tmp,usr/{bin,lib,lib64,share,local/sbin},var/{lib,log,tmp}}
ln -s usr/bin "$tree/bin"
ln -s usr/bin "$tree/sbin"
ln -s usr/lib "$tree/lib"
ln -s usr/lib64 "$tree/lib64"
ln -s bin "$tree/usr/sbin"
ln -s ../run "$tree/var/run"
for rpm in "$work"/rpms/*.rpm; do
  case ${rpm##*/} in filesystem-*) continue ;; esac # it is the lines above
  # Not a pipe: cpio can end before rpm2cpio has written the padding.
  rpm2cpio "$rpm" >"$work/cpio"
  (cd "$tree" && cpio -idmu --quiet --no-absolute-filenames <"$work/cpio")
done
chmod -R u+rwX "$tree"
rm -rf "$tree"/usr/share/{doc,man,locale,licenses} "$tree"/usr/lib/locale "$tree/boot"/*
systemd-sysusers --root="$tree"
echo 0123456789abcdef0123456789abcdef >"$tree/etc/machine-id"
: >"$tree/etc/fstab"

for module in ahci sr_mod isofs e1000e bonding bridge 8021q ipv6 af_packet; do module_files "$module"; done |
  sort -u | while read -r each; do
  [[ -n $each ]] || continue
  install -D -m 644 "/lib/modules/$release/$each" "$tree/usr/lib/modules/$release/$each"
done
cp "/lib/modules/$release"/modules.{order,builtin,builtin.modinfo} "$tree/usr/lib/modules/$release/"
depmod -b "$tree/usr" "$release" 2>/dev/null || depmod -b "$tree" "$release"

install -m 755 "$binary" "$tree/usr/local/sbin/tinycloudinit"
units=$tree/etc/systemd/system
install -D -m 644 -t "$units" ../../systemd/tinycloudinit.service ../../systemd/tinycloudinit-network.service
install -m 755 check-systemd.sh "$tree/check"
# A root file system of its own, as an installed system has.
cat >"$tree/init" <<'INIT'
#!/usr/bin/bash
export PATH=/usr/bin
mkdir /sysroot
mount -t tmpfs -o size=2G,mode=755 root /sysroot
cp -ax / /sysroot
rm -rf /sysroot/sysroot
exec switch_root /sysroot /usr/lib/systemd/systemd
INIT
chmod 755 "$tree/init"
cat >"$units/boot-test.service" <<'UNIT'
[Unit]
Description=Checks of the boot test
After=tinycloudinit.service NetworkManager.service systemd-networkd.service
FailureAction=poweroff-force
SuccessAction=poweroff-force

[Service]
Type=oneshot
ExecStart=/usr/bin/bash /check
StandardOutput=tty
StandardError=tty
TTYPath=/dev/console

[Install]
WantedBy=multi-user.target
UNIT
# What networkd does for a card without a configuration, as NetworkManager does.
mkdir -p "$tree/etc/systemd/network"
printf '[Match]\nType=ether\nKind=!*\n[Network]\nDHCP=yes\n' >"$tree/etc/systemd/network/80-dhcp.network"
# Nobody answers DHCP there, and networkd would wait 120 s for it to be online.
printf '[Match]\nPermanentMACAddress=52:54:00:00:00:03\n[Link]\nRequiredForOnline=no\n[Network]\nDHCP=yes\n' \
  >"$tree/etc/systemd/network/70-third.network"

pack() { cpio -o -H newc -R 0:0 --quiet | gzip -1; }
systemctl --root="$tree" preset-all 2>/dev/null
systemctl --root="$tree" enable tinycloudinit.service tinycloudinit-network.service boot-test.service
# The enabled units differ, and are an archive after the common one.
(cd "$tree" && find . -path ./etc/systemd/system -prune -o -print | pack) >"$work/common"
for manager in nm networkd; do
  on=NetworkManager.service off=systemd-networkd.service
  [[ $manager == nm ]] || { on=systemd-networkd.service off=NetworkManager.service; }
  systemctl --root="$tree" disable "$off"
  systemctl --root="$tree" enable "$on"
  { cat "$work/common"; (cd "$tree" && find ./etc/systemd/system | pack); } >"$work/$manager"
done
ls -lh "$work/common"

seed() { # directory instance hostname
  mkdir -p "$1"
  printf 'instance-id: %s\nlocal-hostname: %s\n' "$2" "$3" >"$1/meta-data"
  printf '#cloud-config\nusers:\n  - name: core\n' >"$1/user-data"
}
seed "$work/cd" iid-cd from-cd
cp network-v2.yaml "$work/cd/network-config"
seed "$work/web/seed" iid-server from-server
cat >"$work/web/seed/network-config" <<'EOC'
version: 1
config:
- type: physical
  name: lan0
  mac_address: "52:54:00:00:00:01"
  subnets:
  - {type: static, address: 10.0.2.21/24, gateway: 10.0.2.2}
- type: bridge
  name: br1
  bridge_interfaces: [bond1]
  params: {bridge_stp: 'off', bridge_fd: 0}
  subnets:
  - {type: static, address: 10.78.0.1/24}
- type: bond
  name: bond1
  bond_interfaces: [port1]
  params: {bond-mode: active-backup, bond-miimon: 100}
- type: physical
  name: port1
  mac_address: "52:54:00:00:00:03"
- type: vlan
  name: lan0.7
  vlan_link: lan0
  vlan_id: 7
  subnets:
  - {type: static, address: 10.7.0.1/24}
- type: nameserver
  address: 10.0.2.53
  search: boot.example
EOC
xorriso -as mkisofs -quiet -V cidata -J -r -o "$work/cidata.iso" "$work/cd" 2>/dev/null
start_servers

memory=4096
card=(-netdev user,id=a -device e1000e,netdev=a,mac=52:54:00:00:00:01)
third=(-netdev "socket,id=c,udp=127.0.0.1:$wire_port,localaddr=127.0.0.1:$qemu_port"
  -device e1000e,netdev=c,mac=52:54:00:00:00:03)
for manager in nm networkd; do
  arguments="selinux=0 systemd.show_status=false port=$port"
  : >"$work/wire.log"
  boot "$work/$manager" "$manager-cd" "$arguments ds=nocloud" "${card[@]}" "${third[@]}" \
    -drive "file=$work/cidata.iso,media=cdrom,readonly=on,format=raw"
  echo "== asked of the DHCPv6 server =="
  tr -d '\0' <"$work/wire.log" | sort | uniq -c
  boot "$work/$manager" "$manager-http" "$arguments ds=nocloud;s=http://10.0.2.2:$port/seed" "${card[@]}" "${third[@]}"
done
exit "$failed"
