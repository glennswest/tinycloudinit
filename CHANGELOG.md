# Changelog

## [Unreleased]

### 2026-12-24
- **docs:** README words the `ssh_keys` row so that secret scanners do not take a setting's name for a key (#10).

### 2026-12-23
- **feat:** `network-config` under systemd: written as files of NetworkManager or systemd-networkd, by the new unit `tinycloudinit-network.service` before the manager starts, or handed to the running manager when the seed comes from a server (#6). Images have to install and enable the new unit.
- **feat:** `network-config`: bonds, bridges and VLANs, made over rtnetlink with the settings of netplan and of version 1 (#5).
- **feat:** `network-config`: DHCPv6, with a client of its own that stays to renew the lease, and stateless DHCPv6 (#5).

## [v1.2.0] — 2026-12-23
- **feat:** `network-config` of a seed, versions 1 and 2, where systemd is not running: addresses, routes, DNS, DHCP, MTU, cards by MAC address, name or driver, and their names. Kept and applied at each boot; `--network` applies it before there is a network (#1).
- **feat:** `ssh_keys`, `ssh_deletekeys`, `ssh_genkeytypes`, `ssh_pwauth`, `disable_root` and `disable_root_opts`. An instance without an ed25519 host key gets one, without `ssh-keygen` (#1).
- **fix:** `Cargo.lock` has the crates for host keys, ed25519-dalek and sha2; without them every locked build failed (#4).

## [v1.1.0] — 2026-12-23

### Added
- **feat:** Runs on systems without shadow-utils: where `useradd`, `chpasswd` or `usermod` is absent, users, groups and password hashes are written to `/etc/passwd`, `/etc/shadow`, `/etc/group` and `/etc/gshadow` directly, by the rules of `/etc/login.defs`, `/etc/default/useradd` and `/etc/skel` (#1).
- **feat:** `ds=nocloud;s=<url>;i=<instance-id>;h=<hostname>` and `ds=nocloud-net` on the kernel command line: a seed over HTTP (retried for 30 s) or from a local directory (#1).
- **feat:** Runs as a step of any init: honours `/etc/tinycloudinit.disabled` itself, sets a `PATH` if it has none, and installs root's keys where `/etc/passwd` has no root (#1). See `docs/no-systemd.md`.
- **feat:** growpart and resize_rootfs: native GPT and MBR partition grow, kernel notification with BLKPG, filesystem resize, `--grow` CLI.

### Fixed
- **fix:** growpart says that there is nothing to grow on a root without a partition (overlay, tmpfs) instead of failing, takes the last mount at `/`, and finds the device of a btrfs root.
- **fix:** An HTTP answer that is shorter than its Content-Length is an error, and a server that keeps the connection open no longer times out.
- **fix:** growpart compiles, for glibc and for musl, and its sfdisk test reads padded columns (#2).

### Changed
- **build:** `deploy/check.sh` for `sc-build`: stub check, formatting, tests, clippy without warnings, static musl binaries for x86_64 and aarch64 with `SHA256SUMS`, and a QEMU boot without systemd, shadow-utils or a shell.

### Documentation
- **docs:** Sister-projects section (tinystorm, tztiny) with descriptions.

## [v1.0.0] — 2026-08-30

First stable release. The CLI (`--seed`, `--datasource`, `--state-dir`,
`--dry-run`, `--force`), the supported `#cloud-config` subset, and the
run-once-per-instance semantics are now covered by the semver contract.

### Documentation
- **docs:** README comparison section vs. cloud-init with footprint and boot-time measurements taken on the same Fedora VM.

## [v0.3.0] — 2026-08-30

### Changed
- **perf:** Auto datasource mode now probes NoCloud (device wait) and EC2 IMDS in parallel — the first seed found wins and the losing probe is cancelled. Worst-case discovery drops from ~15 s serial to 10 s, and each cloud's happy path is as fast as a dedicated mode.

## [v0.2.0] — 2026-08-30

### Added
- **feat:** EC2 IMDS datasource — IMDSv2 session token with IMDSv1 fallback, fetching `instance-id`, `local-hostname`, and `user-data` from `169.254.169.254`; built-in minimal HTTP/1.1 client (no new dependencies), Content-Length and chunked responses supported.
- **feat:** `--datasource auto|nocloud|ec2` CLI flag; auto order is seed dir → local seed → NoCloud device (immediate pass) → EC2 IMDS (~5 s) → NoCloud device wait (10 s).

### Changed
- **refactor:** systemd unit now waits for `network-online.target` (required for IMDS) and no longer orders before `network-pre.target`.

### Documentation
- **docs:** README updated with EC2 datasource, `--datasource` flag, and revised search order.

## [v0.1.0] — 2026-08-30

### Added
- **feat:** Initial implementation — NoCloud datasource (seed dir, `cidata`/`CIDATA` labeled block device, block-device scan with 10 s wait).
- **feat:** Run-once-per-instance semantics via `/var/lib/tinycloudinit/instance-id` (`--force` to override).
- **feat:** `#cloud-config` subset: `hostname`/`fqdn`, `manage_etc_hosts`, `users` (groups, sudo, passwd hash, ssh keys), top-level `ssh_authorized_keys` (root), `write_files` (plain/b64, permissions, owner, append), `runcmd`, `final_message`.
- **feat:** `#!` shell-script user-data support.
- **feat:** `--dry-run`, `--seed`, `--state-dir` CLI options.
- **feat:** systemd oneshot unit ordered before `sshd.service`.
- **docs:** README with seed ISO instructions and supported-keys table.
