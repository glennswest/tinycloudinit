# shellcheck shell=bash
# What the boot tests share. The one that sources this has set $work, a directory
# that is removed at the end.
server=
wire=
# shellcheck disable=SC2086 # two process ids, or none
trap '[[ -z $server$wire ]] || kill $server $wire 2>/dev/null || true; rm -rf "$work"' EXIT

release=$(uname -r)
kernel=/lib/modules/$release/vmlinuz
[[ -r $kernel ]] || kernel=/boot/vmlinuz-$release
for need in "$kernel" "/lib/modules/$release/modules.dep"; do
  [[ -r $need ]] || { echo "boot test: $need is missing" >&2; exit 1; }
done

need_tools() {
  local tool
  for tool in "$@"; do
    command -v "$tool" >/dev/null || { echo "boot test: $tool is missing" >&2; exit 1; }
  done
}

# The files of a module, each after what it needs; none if it is built in.
module_files() {
  local line
  line=$(grep -E "/$1\.ko[^:/]*:" "/lib/modules/$release/modules.dep") || return 0
  # shellcheck disable=SC2086 # a list
  printf '%s\n' ${line#*:} | tac
  echo "${line%%:*}"
}

# An HTTP server for $work/web on $port, and the DHCPv6 server at the end of the
# wire of a card on $wire_port and $qemu_port.
start_servers() {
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
}

failed=0
boot() { # initramfs case kernel-arguments qemu-arguments...
  local initramfs=$1 name=$2 append=$3
  shift 3
  echo "== boot test: $name =="
  timeout 300 qemu-system-x86_64 -machine q35,accel=kvm:tcg -cpu max -smp 2 -m "${memory:-1024}" \
    -no-reboot -display none -monitor none -serial stdio -kernel "$kernel" -initrd "$initramfs" \
    -append "console=ttyS0 quiet panic=-1 case=$name $append" "$@" </dev/null | tee "$work/$name.log" || true
  if grep -q "BOOT-TEST-PASSED $name" "$work/$name.log"; then
    echo "== boot test: $name passed =="
  else
    echo "== boot test: $name FAILED ==" >&2
    failed=1
  fi
}
