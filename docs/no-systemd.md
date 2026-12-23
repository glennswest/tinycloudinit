# Running without systemd

tinycloudinit is one static program that runs once and ends. Any init can start
it as a step; the systemd unit is only one way. This is how StormCOS Lite uses
it (stormcos-lite#39), whose init is a Rust program.

## The step

```
/usr/sbin/tinycloudinit
```

- **After** `/proc`, `/sys`, `/dev` and a writable `/run` are mounted, `/etc`,
  `/var/lib` and the homes are writable, and the drivers of disks, CD-ROMs, ISO
  9660 and vfat are loaded or can be.
- **After the network is started.** It need not be up: an HTTP seed is retried
  for 30 s and EC2 for 10 s.
- **Before the SSH daemon**, and wait for it to end, so that the daemon starts
  with the keys in place.
- Go on whatever its exit status is. 0: the seed was applied, was applied
  before, or there is none. 1: a seed was named or found and could not be read or
  applied; the reason is on stderr, and the next boot tries again. 2: bad
  arguments.

It needs no environment: without `PATH` it sets
`/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin` for itself and for
the commands of the seed. It writes its log to stdout and stderr.

With no seed at all, `--datasource auto` waits 10 s for a device or EC2. An image
that never runs on EC2 can use `--datasource nocloud`, which waits as long for a
device.

`/etc/tinycloudinit.disabled` turns it off.

## What it leaves

| | |
|---|---|
| `~/.ssh/authorized_keys` | the keys, for root (top-level `ssh_authorized_keys`) and for each user. An SSH daemon that reads its keys elsewhere has to be pointed here |
| `/etc/hostname` | the host name, which is also set in the kernel |
| `/etc/passwd`, `shadow`, `group` | the users, written without shadow-utils (see the README). Root needs no line there to get its keys |
| `/var/lib/tinycloudinit/instance-id` | the instance that was applied; delete it, or use `--force`, to apply a seed again |

On a live system all of it is in memory, and each boot applies the seed anew.

## Proof

`test/boot/run.sh` boots the release binary in QEMU on a root that holds only a
static Rust init, tinycloudinit, `/etc/passwd` with root, and `/etc/group`. It
takes the seed once from a `cidata` CD and once from an HTTP server on the kernel
command line, with the network coming up 3 s after tinycloudinit started, and
checks the users, passwords, keys, owners and modes, the host name, `write_files`
and `runcmd`, then the second run and the disabled one.
