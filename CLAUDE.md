# tinycloudinit — Project Context

Tiny cloud-init replacement in Rust for small Fedora images. NoCloud
datasource + `#cloud-config` subset. Single static musl binary.

## Version

- Current: **1.2.0** (stable — full semver contract applies)
- Version locations: `Cargo.toml` and its entry in `Cargo.lock` (binary reports it via `CARGO_PKG_VERSION`).

## Build & Release

Builds run on a fresh build VM with `sc-build`, after `git push`. dev.g8.lo is
retired. A plain `sc-build` runs `deploy/check.sh`:

1. `deploy/check-stubs.sh`, `cargo fmt --check`, `cargo test`, clippy (warnings fail).
2. `deploy/build.sh`: the static musl binaries for x86_64 and aarch64, packed
   with a fixed order, owner and time into `tmp/out/`, with `SHA256SUMS`.
3. `test/boot/run.sh`: boots the x86_64 binary in QEMU on a root with no
   systemd, shadow-utils or shell (docs/no-systemd.md).
4. `test/boot/systemd.sh`: boots it on a Fedora root with NetworkManager and with
   systemd-networkd.

**A dependency change and its `Cargo.lock` go to main in one push** (#4): a stale
lock blocks every locked build. The sessions' machine has no cargo, so push the
change to a `wip/` branch, build the lock there, and carry it back:
`SC_BUILD_OUT=Cargo.lock SC_BUILD_OUT_TO=tmp/Cargo.lock sc-build --wait 'cargo metadata --format-version 1 >/dev/null'`.

Release process:
1. Bump version in `Cargo.toml` and `Cargo.lock`, update `CHANGELOG.md`, commit `chore(release): vX.Y.Z`, push.
2. `SC_BUILD_OUT=tmp/release.tar SC_BUILD_OUT_TO=tmp/release.tar sc-build --wait 'deploy/check.sh && tar -C tmp/out -cf tmp/release.tar .'`
3. `gh release create vX.Y.Z <tarballs> SHA256SUMS --title vX.Y.Z --notes ...` at that commit (creates the tag).

## Architecture

- `src/main.rs` — CLI, instance-id gate, orchestration.
- `src/datasource.rs` — seed discovery and `--datasource` mode ordering; linux-only mount(2) code behind `cfg(target_os = "linux")`.
- `src/cmdline.rs` — `ds=nocloud;s=…;i=…;h=…` from `/proc/cmdline`.
- `src/http.rs` — minimal HTTP/1.1 client (no TLS) for IMDS and HTTP seeds.
- `src/ec2.rs` — EC2 IMDS datasource (IMDSv2 + v1 fallback).
- `src/accounts.rs` — passwd/shadow/group/gshadow: lookups, and useradd/chpasswd in Rust.
- `src/network.rs` — `network-config` v1/v2: parsing, keeping, applying. `src/netlink.rs` — rtnetlink and interface ioctls.
- `src/network/managers.rs` — the same configuration as files of NetworkManager or systemd-networkd, under systemd.
- `src/links.rs` — bond, bridge and VLAN settings as netlink attributes. `src/dhcpv6.rs` — DHCPv6 client, a process per card.
- `src/sshd.rs` — host keys and sshd settings in `/etc/ssh`.
- `src/growpart.rs` — partition and filesystem grow.
- `src/config.rs` — serde structs for meta-data and cloud-config; parsing helpers + tests.
- `src/apply.rs` — modules: hostname, /etc/hosts, users, sudoers, ssh keys, write_files, runcmd, user scripts.
- `systemd/tinycloudinit.service` — oneshot, before sshd. `systemd/tinycloudinit-network.service` — `--network`, before the network managers.

- `test/boot/` — QEMU boot tests: `run.sh` and its PID 1, `init.rs`, without systemd; `systemd.sh` and `check-systemd.sh`, a Fedora root from its mirrors with each network manager. `lib.sh`, `dhcpv6_server.py` and `network-v2.yaml` are for both.

External tools on the target, all optional: `useradd`, `usermod`, `chpasswd`
(used when present, else `accounts.rs`), `/bin/sh` for `runcmd` strings,
`resize2fs`/`xfs_growfs`/`btrfs` for the filesystem resize.

## Work Plan

- [x] v0.1.0: initial implementation, tests, systemd unit, README
- [x] Build + test on dev.g8.lo
- [x] GitHub release with binary assets
- [x] v0.2.0: EC2 IMDS datasource (IMDSv2 + v1 fallback, built-in HTTP client, `--datasource` flag, unit waits for network-online)
- [x] v0.3.0: parallel datasource probing in auto mode (NoCloud + EC2 race, first seed wins, loser cancelled)
- [ ] v1.1.0, #1: StormCOS Lite (stormcos-lite#39). Released 2026-12-23; the last step waits for Lite to carry it
  - [x] run with no systemd: honour `/etc/tinycloudinit.disabled`, set `PATH`, skip growpart on an overlay root
  - [x] users, groups and passwords without shadow-utils (`src/accounts.rs`), used when `useradd`/`chpasswd` are absent
  - [x] `ds=nocloud[-net];s=<url>;i=<id>;h=<name>` from `/proc/cmdline`, HTTP seed with retry
  - [x] static musl build with `SHA256SUMS`, QEMU boot test without systemd, shadow-utils or shell
  - [ ] proof on Lite's live ISO on StormKernel: `cidata` CD and HTTP seed (stormcos-lite#39)
- [ ] v1.2.0, #1 (owner, 2026-12-23: cloud-init provides the SSH details):
  - [x] `network-config` v1 and v2 (`src/network.rs`, `src/netlink.rs`): static, routes, DNS, DHCP, match by MAC; kept and applied at each boot; `--network` for an init to run before its own DHCP. Not under systemd, where a network manager owns the cards
  - [x] `ssh_keys`, `ssh_pwauth`, `disable_root` and generated host keys (`src/sshd.rs`), in OpenSSH's places (stormshell-admin#61 reads them there)
  - [x] #4: `Cargo.lock` with ed25519-dalek and sha2, made by the build of c7ce412
  - [x] boot test of both
  - [x] release v1.2.0
  - [ ] the proof on Lite, once it carries v1.2.0 (stormcos-lite#39)
- [x] #10: secret scan, a false alarm on a setting's name in the README
- [x] #6, for the next minor release: `network-config` under systemd
  - [x] files for NetworkManager and systemd-networkd (`src/network/managers.rs`), `tinycloudinit-network.service`
  - [x] boot test of a Fedora root with each manager, CD and HTTP seed (`test/boot/systemd.sh`)
- [x] #5, for the next minor release:
  - [x] bonds, bridges and VLANs (`src/links.rs`, `src/netlink.rs`)
  - [x] DHCPv6 client that renews (`src/dhcpv6.rs`)
  - [x] boot test of both, with `test/boot/dhcpv6_server.py`
- [x] v1.1.0: growpart + resize_rootfs — native GPT/MBR partition grow (no cloud-utils/sgdisk), BLKPG kernel notify, resize2fs/xfs_growfs/btrfs; on by default for "/" like cloud-init; `--grow` standalone CLI; sfdisk-verified integration tests
- [ ] Ideas / not planned: package module
