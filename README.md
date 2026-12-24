# tinycloudinit

A tiny cloud-init replacement in Rust for small Fedora (and other Linux)
images. Single static binary (musl), no Python, and nothing that the target
has to have: no systemd, no shadow-utils, and a shell only for what your seed
runs in one. Implements the NoCloud and EC2 (IMDS) datasources and the
most-used subset of `#cloud-config`.

## What it does

On boot (systemd oneshot, after `network-online.target`, before `sshd`; or a
step of any other init, see [docs/no-systemd.md](docs/no-systemd.md)):

1. **Finds a seed**, in order (`--datasource auto`, the default):
   - `--seed <dir>` on the command line
   - `ds=nocloud;s=<url>` on the **kernel command line** (below)
   - `/var/lib/tinycloudinit/seed/` on the local filesystem
   - a block device with filesystem label `cidata`/`CIDATA` (iso9660 or vfat),
     or any iso9660/vfat block device containing `meta-data`/`user-data`
     (one immediate pass)
   - **NoCloud device wait and EC2 IMDS probed in parallel** for up to 10 s —
     the first seed found wins and the other probe is cancelled. EC2 IMDS at
     `169.254.169.254` uses IMDSv2 (session token) with IMDSv1 fallback and
     fetches `instance-id`, `local-hostname`, and `user-data`.

   `--datasource nocloud` or `--datasource ec2` restricts the search (ec2
   retries the metadata service for up to 30 s).
2. **Checks the instance-id** from `meta-data` against
   `/var/lib/tinycloudinit/instance-id` — if unchanged, exits immediately
   (run-once-per-instance semantics; `--force` overrides).
3. **Applies the configuration** and records the instance-id.

### The kernel command line

Linux cloud-init's parameter, as one word, `ds=nocloud` or `ds=nocloud-net`:

```
ds=nocloud;s=http://forge.example/seeds/node1/;i=iid-node1-001;h=node1
```

| Part | Meaning |
|---|---|
| `s=`, `seedfrom=` | base of the seed: `meta-data` and `user-data` are fetched from below it. `http://`, or a local directory (`/dir/` or `file:///dir/`). A `%s` in it stands for the file name; with a query (`?file=`) the name is appended as it is |
| `i=`, `instance-id=` | wins over the seed's `instance-id`. An instance that is already initialized is then known without fetching the seed, so later boots do not need its server |
| `h=`, `local-hostname=` | wins over the seed's `local-hostname` |

- The server is retried for up to 30 s, so the network may still be coming up.
  A file that it answers with 404 is absent; any other failure is retried, and
  half a seed is never applied. Up to 5 redirects are followed.
- If the seed cannot be read, the local seed and `cidata` devices are tried,
  without `i=` and `h=`. Finding none of them is an error (exit status 1).
- `ds=nocloud` leaves EC2 out, with or without `s=`. `--datasource ec2` and
  `--seed` ignore the parameter.
- There is no TLS: `https://` is refused. Whoever controls the network path can
  change an `http://` seed, so use one on a network you trust.
- In a GRUB configuration quote the word for its `;`: `"ds=nocloud;s=…"`.

### Users without shadow-utils

Where `useradd` is absent, users are added to `/etc/passwd`, `/etc/shadow`,
`/etc/group` and (if there is one) `/etc/gshadow` directly, as `useradd -m`
would: a group of the user's own with the same number, ranges, ages and home
mode from `/etc/login.defs`, defaults from `/etc/default/useradd`, the home
from `/etc/skel`, the password locked. Two things differ: a group in `groups`
that does not exist is created, and without a default the shell is root's.
Password hashes are set in `/etc/shadow` the same way where `chpasswd` or
`usermod` is absent. Each file is replaced in one step under the lock that
shadow-utils uses, and the previous one is kept as `/etc/passwd-` and so on.

### Network configuration

A `network-config` file beside `meta-data`, version 1 (as Proxmox writes it) or
version 2 (netplan's form), with or without a `network:` key on top:

```yaml
version: 2
ethernets:
  lan:
    match: {macaddress: "52:54:00:12:34:56"}
    set-name: lan0
    addresses: [192.168.8.50/24, "fd00::50/64"]
    routes: [{to: default, via: 192.168.8.1}]
    nameservers: {addresses: [192.168.8.252], search: [g8.lo]}
```

| | |
|---|---|
| Which card | by name (`*` and `?` in version 2), MAC address, driver; renamed with `set-name`, or with a version 1 `mac_address` |
| Settings | IPv4 and IPv6 addresses, gateways, routes with `metric` and `on-link`, `mtu`, `macaddress`, name servers and search domains |
| Made here | bonds, bridges and VLANs, also on each other, with netplan's `parameters` or version 1's `params`. A version 2 bridge has STP on unless `stp: false`, as with netplan |
| DHCPv6 | an address and name servers, without systemd by a client of its own; version 1's `ipv6_dhcpv6-stateless` takes just the name servers |
| DHCP | IPv4, without systemd by running `dhcp -t 15 CARD` (stormshell's client), unless `/run/dhcp/CARD.lease` is there |
| Off | `config: disabled` |

**Under systemd** it is written for the network manager that is enabled, as
cloud-init does:

| | |
|---|---|
| NetworkManager | `/etc/NetworkManager/system-connections/cloud-init-ID.nmconnection` |
| systemd-networkd, if NetworkManager is not enabled | `/etc/systemd/network/10-cloud-init-ID.network` and `.netdev` |
| both | `/etc/systemd/network/10-cloud-init-ID.link`, for a card that gets a name by its MAC address |

- `tinycloudinit-network.service` writes them before the manager starts, from a
  seed on this machine. For a seed from a server they are written once it is
  there, and the manager is told to take them; new names of cards then wait for
  the next boot.
- They are written once for a configuration: what you change in them stays until
  the seed's `network-config` changes. A new instance without one removes them.
- DHCP, DHCPv6 and `resolv.conf` are the manager's. With NetworkManager, DHCPv6
  needs a router that announces it.
- `--dry-run` prints the files.

**Without systemd** the program applies it itself, over rtnetlink:

- It is kept in `/var/lib/tinycloudinit/network-config` and applied at each boot.
  `--network` does that before there is a network; see
  [docs/no-systemd.md](docs/no-systemd.md).
- A card with static addresses loses its other IPv4 addresses.
- DHCPv6 leaves a process, `tinycloudinit --dhcpv6 CARD`, that renews the lease
  and logs to the kernel's log. The address goes when the lease ends. The route
  is the router's (router advertisements), as always with DHCPv6. IPv4 leases are
  not renewed.
- With STP a bridge passes nothing for 30 s; DHCP on it waits for that.
- Wi-Fi, tunnels, VRFs, dummy devices and InfiniBand are named in the log and left
  out. A setting that fails is logged too, and the rest of the seed is applied.

## Supported user-data

`#cloud-config` (YAML) with this subset:

| Key | Notes |
|---|---|
| `hostname`, `fqdn` | writes `/etc/hostname` + `sethostname(2)` |
| `manage_etc_hosts` | `true` writes a minimal `/etc/hosts` with the fqdn |
| `users` | `name`, `gecos`, `shell`, `homedir`, `groups` (string or list), `sudo` (string or list), `passwd` (crypt hash), `lock_passwd`, `system`, `ssh_authorized_keys` |
| `ssh_authorized_keys` | top-level keys are installed for **root** |
| `ssh_keys` | the host keys to install as `ed25519_private`, `ed25519_public`, `ed25519_certificate` and the same for `ecdsa`, `rsa`, `dsa`, into `/etc/ssh/ssh_host_TYPE_key`. A missing public half is taken from the private one |
| `ssh_genkeytypes` | without `ssh_keys`, host keys that are missing are made: `[ed25519]` by default. Other types need `ssh-keygen` |
| `ssh_deletekeys` | `true` removes the image's host keys first. Off by default, unlike cloud-init: set it for images that were copied from a running system |
| `ssh_pwauth` | `true` or `false` sets sshd's `PasswordAuthentication`, in `/etc/ssh/sshd_config.d/50-cloud-init.conf` where that is included, else in `sshd_config`; `unchanged` or absent leaves it |
| `disable_root`, `disable_root_opts` | `true` puts options before root's keys that refuse the login and name the user to take. Off by default, unlike cloud-init |
| `write_files` | `path`, `content`, `encoding` (`plain`/`b64`), `permissions` (quote it: `'0644'`), `owner` (`user` or `user:group`), `append` |
| `runcmd` | string (run via `/bin/sh -c`) or argv list; failures are logged, not fatal |
| `growpart`, `resize_rootfs` | on by default for `/`; `mode: off` or `false` turns it off. A root that is on no partition, such as a live system's overlay, is left alone |
| `final_message` | printed at the end |

User-data starting with `#!` is executed as a script instead (once per
instance).

`meta-data` keys used: `instance-id`, `local-hostname`.

On EC2, user-data fetched from IMDS goes through the same paths: a
`#cloud-config` document is applied, a `#!` script is executed. Anything else
is ignored (multi-part MIME is not supported).

Left out, to keep it tiny: package installation, multi-part MIME, vendor-data.

## Comparison with cloud-init

Measured on the same Fedora VM (cloud-init 25.2, Python 3.14, tinycloudinit
v0.3.0):

| | tinycloudinit | cloud-init |
|---|---|---|
| Footprint | **705 KB** single static binary | 7.1 MB package + Python runtime (113 MB `/usr/lib/python3.14` incl. stdlib) |
| Runtime deps | none (`/bin/sh` for `runcmd` strings) | Python interpreter, PyYAML, Jinja2, … |
| Boot services | 1 oneshot | 4 stages / 5 services |
| Boot time (seed on cidata device) | **7 ms** | ~1.7 s total across services on the same VM |
| Boot time (EC2 IMDS) | 15 ms after network-online | similar staging plus per-module overhead |
| Datasources | NoCloud, EC2 IMDS | ~40 (all major clouds) |
| user-data | `#cloud-config` subset, `#!` scripts | full: MIME multi-part, jinja templates, vendor-data, … |
| Modules | hostname, hosts, users/sudo/ssh, network config, write_files, runcmd, growpart | 50+ (packages, disk setup, …) |

Timings above are from `systemd-analyze blame` and repeated runs of the
binary; cloud-init's numbers exclude its one-time package-install module.

Use real cloud-init when you need its datasource breadth, disk setup, or package installation. Use
tinycloudinit when the image is small, boots on NoCloud or EC2, and the goal
is an interpreter-free image that is ready milliseconds after the disks and
network are up.

## Example seed

```
meta-data:
    instance-id: iid-node1-001
    local-hostname: node1

user-data:
    #cloud-config
    fqdn: node1.g8.lo
    manage_etc_hosts: true
    users:
      - name: glenn
        groups: wheel
        shell: /bin/bash
        sudo: "ALL=(ALL) NOPASSWD:ALL"
        ssh_authorized_keys:
          - ssh-ed25519 AAAA... glenn
    runcmd:
      - systemctl enable --now chronyd
```

Build the seed ISO:

```bash
xorriso -as mkisofs -o seed.iso -volid cidata -joliet -rock user-data meta-data
# or: genisoimage -output seed.iso -volid cidata -joliet -rock user-data meta-data
```

Attach `seed.iso` as a CD-ROM (or a small vfat volume labeled `CIDATA`) to the
VM.

## Install into an image

```bash
install -m 0755 tinycloudinit /usr/local/sbin/tinycloudinit
install -m 0644 systemd/*.service /etc/systemd/system/
systemctl enable tinycloudinit.service tinycloudinit-network.service
```

To disable without uninstalling: `touch /etc/tinycloudinit.disabled`. The
binary honours the file itself, so it works without systemd too; `--force`,
`--dry-run` and `--seed` run all the same.

Without systemd: [docs/no-systemd.md](docs/no-systemd.md).

## CLI

```
tinycloudinit [--seed DIR] [--datasource auto|nocloud|ec2] [--state-dir DIR]
              [--grow TARGET] [--network] [--dry-run] [--force] [--version]
```

`--dry-run` prints what would be done without touching the system — useful for
validating a seed on a workstation:

```bash
tinycloudinit --seed ./myseed --dry-run
```

## Building

```bash
cargo test
deploy/build.sh          # static x86_64 and aarch64 binaries, archives and SHA256SUMS in tmp/out
test/boot/run.sh tmp/out/bin/x86_64/tinycloudinit    # boots it in QEMU
```

`deploy/check.sh` runs all of it. Prebuilt archives are attached to
[GitHub releases](https://github.com/glennswest/tinycloudinit/releases).
`SHA256SUMS` there names the archives and the binaries in them, so an image
build can pin either.

## Sister projects

- **[tinystorm](https://github.com/glennswest/tinystorm)** — the tiniest
  practical Fedora-based bootable cloud image (97 MB qcow2, 125 MiB rootfs).
  Its `tinycloudinit` profile uses this binary as the entire provisioning
  stack — no Python, no cloud-init.
- **[tztiny](https://github.com/glennswest/tztiny)** — a 463 KB static Rust
  binary embedding the whole IANA timezone database; gives tzdata-less
  minimal images (like tinystorm's) full timezone support by writing
  `/etc/localtime` directly.
