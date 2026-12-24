#!/usr/bin/bash
# The checks of systemd.sh, run in the booted system.
word() { tr ' ' '\n' </proc/cmdline | sed -n "s/^$1=//p"; }
case=$(word case)
port=$(word port)
passed=1
retries=60
expect() { # what command...
  local what=$1
  shift
  # A manager can still be at it.
  for _ in $(seq "$retries"); do
    if "$@" >/dev/null 2>&1; then
      echo "ok   $what"
      return
    fi
    sleep 0.5
  done
  echo "FAIL $what: $*"
  passed=0
  retries=6 # the log is worth more than the wait
}
has() { [[ $(cat "$1" 2>/dev/null) == *"$2"* ]]; } # file text
sys() { [[ $(cat "/sys/class/net/$1" 2>/dev/null) == "$2" ]]; }
address() { ip -o address show dev "$1" | grep -qF " $2 "; }
no_address() { ! ip -o address show | grep -qF " $1 "; }
default_route() { ip route show default | grep -qE "^default via 10.0.2.2 dev $1 "; }
answers() { timeout 2 bash -c "exec 3<>/dev/tcp/10.0.2.2/$port"; }
succeeded() { [[ $(systemctl show -P Result "$1") == success && $(systemctl show -P ActiveState "$1") == active ]]; }
when() { systemctl show -P "$2" "$1"; }

if [[ $case == nm-* ]]; then
  manager=NetworkManager.service
  directory=/etc/NetworkManager/system-connections
  file=$directory/cloud-init-lan0.nmconnection
  [[ $case == *-http ]] || file=$directory/cloud-init-first.nmconnection
  mode=600
  resolver() { has /etc/resolv.conf "$1"; }
else
  manager=systemd-networkd.service
  file=/etc/systemd/network/10-cloud-init-lan0.network
  [[ $case == *-http ]] || file=/etc/systemd/network/10-cloud-init-first.network
  mode=644
  resolver() { networkctl status --all | grep -qF "$1"; }
fi

echo "-- $case"
expect "tinycloudinit-network.service" succeeded tinycloudinit-network.service
expect "tinycloudinit.service" succeeded tinycloudinit.service
expect "the manager runs" systemctl is-active "$manager"
expect "its file" test "$(stat -c %a:%u:%g "$file")" = "$mode:0:0"
expect "host name" has /proc/sys/kernel/hostname from-
expect "the user" grep -q ^core: /etc/passwd
expect "a name server" resolver 10.0.2.53
expect "a search domain" resolver boot.example

if [[ $case == *-cd ]]; then
  before=$(when tinycloudinit-network.service ExecMainExitTimestampMonotonic)
  after=$(when "$manager" ExecMainStartTimestampMonotonic)
  expect "the file came before the manager" test "$before" -lt "$after"
  expect "address" address lan0 10.0.2.20/24
  expect "IPv6 address" address lan0 fd00:1::20/64
  expect "no DHCP address" no_address 10.0.2.15/24
  expect "default route" default_route lan0
  expect "MTU" sys lan0/mtu 1400
  expect "the bond's mode" sys bond0/bonding/mode "active-backup 1"
  expect "the bond's monitor" sys bond0/bonding/miimon 100
  expect "the bond's member" sys bond0/bonding/slaves port0
  expect "the bond's primary" sys bond0/bonding/primary port0
  expect "the bridge's STP" sys br0/bridge/stp_state 0
  expect "the bridge's member" sys br0/brif/bond0/path_cost 50
  expect "the bridge's address" address br0 10.77.0.1/24
  expect "the VLAN" has /proc/net/vlan/br0.5 "VID: 5"
  expect "the VLAN's DHCPv6 address" address br0.5 fd00:5::77/128
  expect "DHCPv6's name server" resolver fd00:5::53
  sleep 25
  expect "the lease is renewed" address br0.5 fd00:5::77/128
else
  expect "address" address "$(basename "$(dirname "$(grep -l 52:54:00:00:00:01 /sys/class/net/e*/address)")")" 10.0.2.21/24
  expect "no DHCP address" no_address 10.0.2.15/24
  expect "default route" default_route 'e[a-z0-9]*'
  expect "the VLAN" has /proc/net/vlan/lan0.7 "VID: 7"
  expect "the VLAN's address" address lan0.7 10.7.0.1/24
  expect "the bond's mode" sys bond1/bonding/mode "active-backup 1"
  expect "the bond has a member" test -n "$(cat /sys/class/net/bond1/bonding/slaves)"
  expect "the bridge's member" test -e /sys/class/net/br1/brif/bond1
  expect "the bridge's address" address br1 10.78.0.1/24
  expect "a name for the next boot" grep -q Name=lan0 /etc/systemd/network/10-cloud-init-lan0.link
fi
expect "the host answers" answers

echo "-- the next run"
echo "# by hand" >>"$file"
systemctl restart tinycloudinit-network.service
expect "it succeeds" succeeded tinycloudinit-network.service
expect "a change by hand stays" grep -q "by hand" "$file"

if ((passed)); then
  echo "BOOT-TEST-PASSED $case"
else
  systemctl --no-pager --failed
  systemctl --no-pager --full status "$manager"
  journalctl -b --no-pager -p warning | tail -60
  ip address
  ip route
  networkctl --no-pager list
  journalctl -b --no-pager -o cat -u tinycloudinit-network -u tinycloudinit -u "$manager" | tail -120
  for each in /etc/NetworkManager/system-connections/* /etc/systemd/network/*; do
    echo "== $each"
    cat "$each"
  done
fi
sleep 1
