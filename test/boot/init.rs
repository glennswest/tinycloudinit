//! PID 1 of the boot test (run.sh). It does what StormCOS Lite's init does
//! around tinycloudinit, with an empty environment, and checks what came of it.
//! `/init ran` is the command that the seed's runcmd names.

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
            .find(|card| card.path().join("device").exists());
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
    let output = Command::new(TINYCLOUDINIT).env_clear().output().unwrap();
    let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
    print!("{text}");
    (output.status.success(), text, start.elapsed())
}

fn check(case: &str) -> bool {
    let mut passed = true;
    let mut expect = |what: &str, ok: bool| {
        println!("{} {what}", if ok { "ok  " } else { "FAIL" });
        passed &= ok;
    };
    for absent in ["/bin/sh", "/usr/sbin/useradd", "/usr/sbin/chpasswd"] {
        expect(&format!("no {absent}"), !fs::exists(absent).unwrap());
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

    println!("-- the second boot");
    let (success, text, _) = run();
    expect(
        "the instance is known",
        success && text.contains("already initialized"),
    );
    if case == "http" {
        expect("without asking the server", !text.contains("datasource:"));
    }
    expect("the users are as before", read("/etc/passwd") == passwd);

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
    let passed = check(case);
    println!("BOOT-TEST-{} {case}", if passed { "PASSED" } else { "FAILED" });
    std::thread::sleep(Duration::from_millis(500));
    unsafe { reboot(POWER_OFF) };
}
