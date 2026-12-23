//! PID 1 of the boot test (run.sh). It does what StormCOS Lite's init does
//! around tinycloudinit, with an empty environment, and checks what came of it.
//! `/init ran` is the command that the seed's runcmd names. As `dhcp` it records
//! how tinycloudinit calls a DHCP client.

use std::ffi::{c_char, c_long, c_ulong, c_void, CString};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use std::time::{Duration, Instant};

extern "C" {
    fn mount(
        source: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> i32;
    fn syscall(number: c_long, ...) -> c_long;
    fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
    fn ioctl(fd: i32, request: i32, ...) -> i32;
    fn reboot(command: i32) -> i32;
}

const FINIT_MODULE: c_long = 313;
const FIRST_CARD: &str = "52:54:00:00:00:01";
const POWER_OFF: i32 = 0x4321_fedc;
const TINYCLOUDINIT: &str = "/usr/sbin/tinycloudinit";

fn error() -> std::io::Error {
    std::io::Error::last_os_error()
}

fn mount_fs(fstype: &str, target: &str) {
    let (f, t) = (CString::new(fstype).unwrap(), CString::new(target).unwrap());
    if unsafe { mount(f.as_ptr(), t.as_ptr(), f.as_ptr(), 0, std::ptr::null()) } != 0 {
        println!("mount {target}: {}", error());
    }
}

fn load_modules() {
    let mut files: Vec<_> = fs::read_dir("/modules")
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    for path in files {
        let file = fs::File::open(&path).unwrap();
        if unsafe { syscall(FINIT_MODULE, file.as_raw_fd(), c"".as_ptr(), 0) } != 0 {
            println!("load {}: {}", path.display(), error());
        }
    }
}

/// Give the network card 10.0.2.15/24, which is QEMU's user network.
fn network() {
    let start = Instant::now();
    let card = loop {
        let card = fs::read_dir("/sys/class/net")
            .unwrap()
            .flatten()
            .find(|card| {
                let mac = fs::read_to_string(card.path().join("address"));
                mac.is_ok_and(|mac| mac.trim() == FIRST_CARD)
            });
        match card {
            Some(card) => break card.file_name().into_string().unwrap(),
            None if start.elapsed() > Duration::from_secs(20) => {
                println!("no network card");
                return;
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let set = |request: i32, value: &[u8]| {
        let mut ifreq = [0u8; 40];
        ifreq[..card.len()].copy_from_slice(card.as_bytes());
        ifreq[16..16 + value.len()].copy_from_slice(value);
        let fd = unsafe { socket(2, 2, 0) };
        if unsafe { ioctl(fd, request, ifreq.as_mut_ptr()) } != 0 {
            println!("network {request:#x}: {}", error());
        }
    };
    set(0x8916, &[2, 0, 0, 0, 10, 0, 2, 15]); // SIOCSIFADDR
    set(0x891c, &[2, 0, 0, 0, 255, 255, 255, 0]); // SIOCSIFNETMASK
    set(0x8914, &[0x41, 0]); // SIOCSIFFLAGS: up, running
    println!("network: {card} is up");
}

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| format!("({path}: {e})"))
}

/// Run tinycloudinit as an init without an environment would.
fn run() -> (bool, String, Duration) {
    let start = Instant::now();
    let (status, text) = run_with(&[]);
    (status == Some(0), text, start.elapsed())
}

fn run_with(arguments: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(TINYCLOUDINIT)
        .args(arguments)
        .env_clear()
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
    print!("{text}");
    (output.status.code(), text)
}

/// The host's HTTP server answers a connection, once the link is up.
fn host_answers(port: u16) -> bool {
    let host = std::net::SocketAddr::from(([10, 0, 2, 2], port));
    (0..20).any(|_| {
        std::thread::sleep(Duration::from_millis(500));
        std::net::TcpStream::connect_timeout(&host, Duration::from_secs(1)).is_ok()
    })
}

/// Whether /proc/net/route has this line; the addresses are as printed there.
fn has_route(card: &str, to: &str, gateway: &str) -> bool {
    read("/proc/net/route").lines().any(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        fields.len() > 3 && fields[..3] == [card, to, gateway]
    })
}

/// The CD's bond, bridge and VLAN, with what the seed set.
fn links_are_made() -> bool {
    let net = |file: &str| read(&format!("/sys/class/net/{file}")).trim().to_string();
    let found = [
        net("bond0/bonding/mode"),
        net("bond0/bonding/miimon"),
        net("bond0/bonding/slaves"),
        net("bond0/bonding/primary"),
        net("br0/bridge/stp_state"),
        net("br0/bridge/forward_delay"),
        net("br0/brif/bond0/path_cost"),
        read("/proc/net/vlan/config").lines().last().unwrap_or("").replace(' ', ""),
    ];
    let wanted = ["active-backup 1", "100", "port0", "port0", "0", "0", "50", "br0.5|5|br0"];
    let made = found == wanted && has_lease() && read("/proc/net/fib_trie").contains("10.77.0.1");
    if !made {
        println!("{found:?}\n{}", read("/proc/net/if_inet6"));
    }
    made
}

/// The server's address is on the VLAN.
fn has_lease() -> bool {
    read("/proc/net/if_inet6")
        .lines()
        .any(|line| line.starts_with("fd000005000000000000000000000077") && line.ends_with(" br0.5"))
}

/// As after a reboot: nothing in /run, and the first card without addresses.
fn forget_network(card: &str) {
    fs::remove_file("/run/tinycloudinit/network-config").unwrap();
    let mut ifreq = [0u8; 40];
    ifreq[..card.len()].copy_from_slice(card.as_bytes());
    ifreq[16] = 2;
    let fd = unsafe { socket(2, 2, 0) };
    if unsafe { ioctl(fd, 0x8916, ifreq.as_mut_ptr()) } != 0 {
        println!("forget {card}: {}", error());
    }
}

fn check(case: &str, port: u16) -> bool {
    let mut passed = true;
    let mut expect = |what: &str, ok: bool| {
        println!("{} {what}", if ok { "ok  " } else { "FAIL" });
        passed &= ok;
    };
    for absent in ["/bin/sh", "/usr/sbin/useradd", "/usr/sbin/chpasswd"] {
        expect(&format!("no {absent}"), !fs::exists(absent).unwrap());
    }
    let http = case == "http";
    let (card, address) = if http { ("eth1", "10.0.2.21") } else { ("lan0", "10.0.2.20") };
    for _ in 0..50 {
        if http || fs::read_to_string("/sys/class/block/sr0/size").is_ok_and(|s| s.trim() != "0") {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let (status, text) = run_with(&["--network"]);
    if http {
        expect("--network has nothing before the first seed", status == Some(3));
    } else {
        expect("--network takes the CD's configuration", status == Some(0));
        expect("without an error", !text.contains("network-config:"));
        expect("the host answers", host_answers(port));
        expect("MTU", read("/sys/class/net/lan0/mtu").trim() == "1400");
        expect(
            "IPv6 address",
            read("/proc/net/if_inet6").contains("fd000001000000000000000000000020"),
        );
        expect(
            "resolv.conf",
            read("/run/resolv.conf")
                == "search boot.example six.example\nnameserver 10.0.2.53\nnameserver fd00:5::53\n",
        );
        expect("the bond, bridge and VLAN", links_are_made());
        // The lease is valid for 20 s.
        std::thread::sleep(Duration::from_secs(25));
        expect("the DHCPv6 lease is renewed", has_lease());
    }
    if case == "http" {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(3));
            network();
        });
    }
    let (success, text, _) = run();
    expect("the first run succeeds", success);
    let (id, host) = match case {
        "http" => ("iid-cmdline", "from-server"),
        _ => ("iid-cd", "from-cd"),
    };
    if case == "http" {
        expect("it waited for the network", text.contains("waiting for the seed"));
    }
    expect("nothing to grow is no error", text.contains("nothing to grow"));
    expect(
        "instance-id",
        read("/var/lib/tinycloudinit/instance-id").trim() == id,
    );
    expect("hostname", read("/proc/sys/kernel/hostname").trim() == host);
    expect("/etc/hostname", read("/etc/hostname").trim() == host);
    let passwd = read("/etc/passwd");
    expect(
        "passwd",
        passwd == "root:x:0:0:root:/root:/init\ncore:x:1000:1000:Core User:/home/core:/init\n",
    );
    expect(
        "group",
        read("/etc/group") == "root:x:0:\ncore:x:1000:\nwheel:x:1001:core\n",
    );
    expect("shadow", read("/etc/shadow").starts_with("core:$6$EXAMPLE$hash:"));
    let owned = |path: &str| fs::metadata(path).map(|m| (m.uid(), m.gid(), m.mode() & 0o7777)).ok();
    expect("shadow is root's", owned("/etc/shadow") == Some((0, 0, 0o600)));
    expect("home", owned("/home/core") == Some((1000, 1000, 0o700)));
    expect(
        "the user's keys",
        read("/home/core/.ssh/authorized_keys").ends_with(" boot-test\n")
            && owned("/home/core/.ssh/authorized_keys") == Some((1000, 1000, 0o600)),
    );
    expect(
        "root's keys",
        read("/root/.ssh/authorized_keys").ends_with(" boot-test\n")
            && owned("/root/.ssh/authorized_keys") == Some((0, 0, 0o600)),
    );
    expect(
        "write_files",
        read("/etc/boot-test") == "written" && owned("/etc/boot-test") == Some((1000, 1001, 0o640)),
    );
    expect("runcmd, with a PATH", read("/run/ran").contains("/usr/sbin"));

    let trie = read("/proc/net/fib_trie");
    expect("the seed's address", trie.contains(address));
    expect("no earlier address", !trie.contains("10.0.2.15"));
    expect("default route", has_route(card, "00000000", "0202000A"));
    let sshd = read("/etc/ssh/sshd_config.d/50-cloud-init.conf");
    let public = read("/etc/ssh/ssh_host_ed25519_key.pub");
    expect(
        "host key",
        owned("/etc/ssh/ssh_host_ed25519_key") == Some((0, 0, 0o600))
            && public.starts_with("ssh-ed25519 "),
    );
    let root_keys = read("/root/.ssh/authorized_keys");
    if http {
        expect("the cards swapped names", {
            read("/sys/class/net/eth1/address").trim() == FIRST_CARD
        });
        expect("another route", has_route(card, "000200C0", "0902000A"));
        expect("dhcp on the other card", read("/run/dhcp-called") == "-t 15 eth0");
        expect(
            "resolv.conf has all three sources",
            read("/etc/resolv.conf")
                == "search boot.example six.example\nnameserver 10.0.2.53\n\
                    nameserver 10.0.2.3\nnameserver fd00:5::53\n",
        );
        expect("the bridge", fs::exists("/sys/class/net/br1/brif/eth2").unwrap());
        expect("the VLAN", {
            read("/proc/net/vlan/config").replace(' ', "").contains("eth1.7|7|eth1")
                && trie.contains("10.7.0.1")
                && read("/sys/class/net/eth1.7/mtu").trim() == "1400"
        });
        expect("the host still answers", host_answers(port));
        expect("the seed's host key", public == read("/expected-host-key"));
        expect("ssh_pwauth", sshd == "PasswordAuthentication yes\n");
        expect("disable_root", root_keys.starts_with("no-port-forwarding,"));
    } else {
        expect("ssh_pwauth", sshd == "PasswordAuthentication no\n");
        expect("root's key has no options", root_keys.starts_with("ssh-ed25519 "));
    }

    println!("-- the second boot");
    forget_network(card);
    expect("the address is gone", !read("/proc/net/fib_trie").contains(address));
    let (status, text) = run_with(&["--network"]);
    expect("--network has it again", status == Some(0));
    expect("again without an error", !text.contains("network-config:"));
    if !http {
        expect("the bond, bridge and VLAN again", links_are_made());
    }
    expect("the address is back", read("/proc/net/fib_trie").contains(address));
    expect("and the route", has_route(card, "00000000", "0202000A"));
    let (success, text, _) = run();
    expect(
        "the instance is known",
        success && text.contains("already initialized"),
    );
    if case == "http" {
        expect("without asking the server", !text.contains("datasource:"));
    }
    expect("the users are as before", read("/etc/passwd") == passwd);
    expect(
        "the host key is as before",
        read("/etc/ssh/ssh_host_ed25519_key.pub") == public,
    );

    println!("-- turned off");
    fs::write("/etc/tinycloudinit.disabled", "").unwrap();
    fs::remove_file("/var/lib/tinycloudinit/instance-id").unwrap();
    let (success, text, took) = run();
    expect(
        "it does nothing",
        success && text.contains("disabled exists") && took < Duration::from_secs(5),
    );
    passed
}

fn main() {
    if std::env::args().next().is_some_and(|name| name.ends_with("dhcp")) {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        fs::write("/run/dhcp-called", arguments.join(" ")).unwrap();
        fs::write("/run/resolv.conf", "nameserver 10.0.2.3\n").unwrap();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("ran") {
        let path = std::env::var("PATH").unwrap_or_default();
        fs::write("/run/ran", path).unwrap();
        return;
    }
    if std::process::id() != 1 {
        eprintln!("this is the init of the boot test");
        std::process::exit(2);
    }
    for (fstype, target) in [
        ("proc", "/proc"),
        ("sysfs", "/sys"),
        ("devtmpfs", "/dev"),
        ("tmpfs", "/run"),
    ] {
        mount_fs(fstype, target);
    }
    load_modules();
    let cmdline = read("/proc/cmdline");
    let case = cmdline
        .split_whitespace()
        .find_map(|word| word.strip_prefix("case="))
        .unwrap_or("cd");
    let port = cmdline
        .split_whitespace()
        .find_map(|word| word.strip_prefix("port=")?.parse().ok())
        .unwrap_or(0);
    let passed = check(case, port);
    println!("BOOT-TEST-{} {case}", if passed { "PASSED" } else { "FAILED" });
    std::thread::sleep(Duration::from_millis(500));
    unsafe { reboot(POWER_OFF) };
}
