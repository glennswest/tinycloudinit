use crate::cmdline::CmdlineDs;
use crate::http;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct Seed {
    pub source: String,
    pub meta_data: String,
    pub user_data: Option<String>,
    pub network_config: Option<String>,
    /// From the kernel command line; these win over `meta_data`.
    pub instance_id: Option<String>,
    pub local_hostname: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DsMode {
    Auto,
    NoCloud,
    Ec2,
}

/// How long the parallel probes race in Auto mode.
const PARALLEL_WAIT: Duration = Duration::from_secs(10);

/// How long to wait for the server of an HTTP seed. The network may still be
/// coming up when this program starts.
const HTTP_WAIT: Duration = Duration::from_secs(30);
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Locate a seed. Search order (mode Auto):
/// 1. explicit `--seed DIR`
/// 2. `ds=nocloud;s=<url or directory>` on the kernel command line
/// 3. `<state-dir>/seed/` on the local filesystem
/// 4. (linux) one immediate pass over `cidata`/`CIDATA` labels and
///    iso9660/vfat block devices containing `meta-data`/`user-data`
/// 5. NoCloud device wait loop and EC2 IMDS (IMDSv2, v1 fallback) probed
///    in parallel for up to 10 s — the first seed found wins
///
/// `ds=nocloud` on the command line leaves EC2 out of Auto. If the seed it
/// names cannot be read, the later sources are still tried, and finding none
/// is an error.
pub fn find(
    seed_dir: Option<&str>,
    state_dir: &str,
    mode: DsMode,
    cmdline: Option<&CmdlineDs>,
) -> Result<Option<Seed>, String> {
    if let Some(dir) = seed_dir {
        return read_seed_dir(Path::new(dir)).map(Some);
    }
    let Some(ds) = cmdline.filter(|_| mode != DsMode::Ec2) else {
        return search(state_dir, mode);
    };
    let with_overrides = |mut seed: Seed| {
        seed.instance_id = ds.instance_id.clone();
        seed.local_hostname = ds.local_hostname.clone();
        seed
    };
    if let Some(from) = &ds.seed_from {
        let error = match read_seed_from(from, HTTP_WAIT) {
            Ok(seed) => return Ok(Some(with_overrides(seed))),
            Err(e) => format!("ds=nocloud on the kernel command line: {e}"),
        };
        eprintln!("tinycloudinit: warning: {error}; trying other seeds");
        // Without the overrides: this is not the instance they name, and the
        // named seed must still be applied when it can be read.
        return match search(state_dir, DsMode::NoCloud)? {
            Some(seed) => Ok(Some(seed)),
            None => Err(error),
        };
    }
    let found = search(state_dir, DsMode::NoCloud)?;
    if found.is_none() && ds.instance_id.is_none() && ds.local_hostname.is_none() {
        return Ok(None);
    }
    let seed = found.unwrap_or_else(|| Seed {
        source: "kernel command line".into(),
        ..Default::default()
    });
    Ok(Some(with_overrides(seed)))
}

/// Whether the command line names a seed on a server.
pub fn is_remote(ds: &CmdlineDs) -> bool {
    let from = ds.seed_from.as_deref();
    from.is_some_and(|from| !from.starts_with('/') && !from.starts_with("file://"))
}

/// A seed that is here without a network: a directory, or a device that is
/// present now.
pub fn find_local(state_dir: &str, cmdline: Option<&CmdlineDs>) -> Result<Option<Seed>, String> {
    let named = cmdline.and_then(|ds| ds.seed_from.as_deref());
    let mut seed = if let Some(from) = named {
        read_seed_from(from, Duration::ZERO)?
    } else {
        let local = Path::new(state_dir).join("seed");
        let found = if local.join("meta-data").exists() || local.join("user-data").exists() {
            Some(read_seed_dir(&local)?)
        } else {
            nocloud_device(Duration::ZERO, &AtomicBool::new(false))?
        };
        match found {
            Some(seed) => seed,
            None => return Ok(None),
        }
    };
    if let Some(ds) = cmdline {
        seed.instance_id = ds.instance_id.clone();
        seed.local_hostname = ds.local_hostname.clone();
    }
    Ok(Some(seed))
}

/// Read the seed that `s=` names.
fn read_seed_from(from: &str, wait: Duration) -> Result<Seed, String> {
    if from.starts_with('/') {
        return read_seed_dir(Path::new(from));
    }
    if let Some(path) = from.strip_prefix("file://") {
        return read_seed_dir(Path::new(path));
    }
    http::Url::parse(from)?;
    let deadline = Instant::now() + wait;
    let mut waiting = false;
    loop {
        match fetch_seed(from) {
            Ok(Some(seed)) => return Ok(seed),
            Ok(None) => return Err(format!("{from} has neither meta-data nor user-data")),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(e) if !waiting => {
                println!("tinycloudinit: waiting for the seed: {e}");
                waiting = true;
            }
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// One attempt. A file the server says it does not have is absent; any other
/// failure is an error, so that half a seed is never applied.
fn fetch_seed(base: &str) -> Result<Option<Seed>, String> {
    let fetch = |name: &str| -> Result<Option<String>, String> {
        let url = seed_url(base, name);
        let response = http::get(&url, HTTP_TIMEOUT).map_err(|e| format!("{url}: {e}"))?;
        match response.code {
            200 => Ok(Some(String::from_utf8_lossy(&response.body).into_owned())),
            404 | 410 => Ok(None),
            // Servers of seeds from before this file was read may answer
            // anything for a name that they do not know.
            400..500 if name == "network-config" => Ok(None),
            code => Err(format!("{url}: HTTP status {code}")),
        }
    };
    let meta_data = fetch("meta-data")?;
    let user_data = fetch("user-data")?;
    if meta_data.is_none() && user_data.is_none() {
        return Ok(None);
    }
    let network_config = fetch("network-config")?;
    Ok(Some(Seed {
        source: base.to_string(),
        meta_data: meta_data.unwrap_or_default(),
        user_data,
        network_config,
        ..Default::default()
    }))
}

/// The URL of a seed file, by cloud-init's rules: `%s` in the base stands for
/// the name; otherwise the name is appended, after a '/' unless the base has
/// a query.
fn seed_url(base: &str, name: &str) -> String {
    if base.contains("%s") {
        base.replace("%s", name)
    } else if base.ends_with('/') || base.contains('?') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// The sources that need no naming.
fn search(state_dir: &str, mode: DsMode) -> Result<Option<Seed>, String> {
    if mode != DsMode::Ec2 {
        let local = Path::new(state_dir).join("seed");
        if local.join("meta-data").exists() || local.join("user-data").exists() {
            return read_seed_dir(&local).map(Some);
        }
    }
    match mode {
        DsMode::NoCloud => nocloud_device(Duration::from_secs(10), &AtomicBool::new(false)),
        DsMode::Ec2 => Ok(crate::ec2::fetch(
            Duration::from_secs(30),
            &AtomicBool::new(false),
        )),
        DsMode::Auto => {
            // Fast path: a cidata device already present needs no threads.
            if let Some(seed) = nocloud_device(Duration::ZERO, &AtomicBool::new(false))? {
                return Ok(Some(seed));
            }
            race_datasources()
        }
    }
}

/// Probe NoCloud (device wait) and EC2 IMDS concurrently; first seed wins
/// and the losing probe is cancelled.
fn race_datasources() -> Result<Option<Seed>, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Result<Option<Seed>, String>>();
    {
        let tx = tx.clone();
        let cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let _ = tx.send(nocloud_device(PARALLEL_WAIT, &cancel));
        });
    }
    {
        let cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let _ = tx.send(Ok(crate::ec2::fetch(PARALLEL_WAIT, &cancel)));
        });
    }
    let mut first_err: Option<String> = None;
    for _ in 0..2 {
        match rx.recv() {
            Ok(Ok(Some(seed))) => {
                cancel.store(true, Ordering::Relaxed);
                return Ok(Some(seed));
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => first_err = first_err.or(Some(e)),
            Err(_) => break,
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

#[cfg(target_os = "linux")]
fn nocloud_device(wait: Duration, cancel: &AtomicBool) -> Result<Option<Seed>, String> {
    linux::find_block_device(wait, cancel)
}

#[cfg(not(target_os = "linux"))]
fn nocloud_device(_wait: Duration, _cancel: &AtomicBool) -> Result<Option<Seed>, String> {
    Ok(None)
}

fn read_seed_dir(dir: &Path) -> Result<Seed, String> {
    let meta_data = fs::read_to_string(dir.join("meta-data")).unwrap_or_default();
    let user_data = fs::read_to_string(dir.join("user-data")).ok();
    let network_config = fs::read_to_string(dir.join("network-config")).ok();
    if meta_data.is_empty() && user_data.is_none() {
        return Err(format!(
            "seed directory {} has neither meta-data nor user-data",
            dir.display()
        ));
    }
    Ok(Seed {
        source: dir.display().to_string(),
        meta_data,
        user_data,
        network_config,
        ..Default::default()
    })
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{read_seed_dir, Seed};
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const MNT: &str = "/run/tinycloudinit/mnt";

    pub fn find_block_device(wait: Duration, cancel: &AtomicBool) -> Result<Option<Seed>, String> {
        fs::create_dir_all(MNT).map_err(|e| format!("mkdir {MNT}: {e}"))?;
        let mnt = Path::new(MNT);
        let deadline = Instant::now() + wait;
        loop {
            for label in ["cidata", "CIDATA"] {
                let dev = PathBuf::from("/dev/disk/by-label").join(label);
                if dev.exists() {
                    if let Some(seed) = try_device(&dev, mnt)? {
                        return Ok(Some(seed));
                    }
                }
            }
            if let Some(seed) = scan_block_devices(mnt)? {
                return Ok(Some(seed));
            }
            if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn scan_block_devices(mnt: &Path) -> Result<Option<Seed>, String> {
        let entries = match fs::read_dir("/sys/class/block") {
            Ok(e) => e,
            Err(_) => return Ok(None),
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy().to_string();
            if name.starts_with("loop")
                || name.starts_with("ram")
                || name.starts_with("zram")
                || name.starts_with("dm-")
            {
                continue;
            }
            let size = fs::read_to_string(entry.path().join("size")).unwrap_or_default();
            if size.trim() == "0" || size.is_empty() {
                continue;
            }
            let dev = PathBuf::from("/dev").join(&name);
            if !dev.exists() {
                continue;
            }
            if let Some(seed) = try_device(&dev, mnt)? {
                return Ok(Some(seed));
            }
        }
        Ok(None)
    }

    /// Mount `dev` read-only and, if it carries seed files, read them.
    fn try_device(dev: &Path, mnt: &Path) -> Result<Option<Seed>, String> {
        for fstype in ["iso9660", "vfat"] {
            if !mount_ro(dev, mnt, fstype) {
                continue;
            }
            let has_seed = mnt.join("meta-data").exists() || mnt.join("user-data").exists();
            let result = if has_seed {
                match read_seed_dir(mnt) {
                    Ok(mut seed) => {
                        seed.source = format!("{} ({})", dev.display(), fstype);
                        Some(seed)
                    }
                    Err(_) => None,
                }
            } else {
                None
            };
            umount(mnt);
            if result.is_some() {
                return Ok(result);
            }
        }
        Ok(None)
    }

    fn cstr(p: &Path) -> CString {
        CString::new(p.as_os_str().as_bytes()).expect("path with NUL")
    }

    fn mount_ro(dev: &Path, mnt: &Path, fstype: &str) -> bool {
        let d = cstr(dev);
        let m = cstr(mnt);
        let f = CString::new(fstype).unwrap();
        let flags = libc::MS_RDONLY | libc::MS_NODEV | libc::MS_NOSUID;
        unsafe { libc::mount(d.as_ptr(), m.as_ptr(), f.as_ptr(), flags, std::ptr::null()) == 0 }
    }

    fn umount(mnt: &Path) {
        let m = cstr(mnt);
        unsafe {
            libc::umount(m.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{test_ok, test_server};

    fn no_state() -> String {
        "/nonexistent/tinycloudinit".to_string()
    }

    fn ds(from: &str) -> CmdlineDs {
        CmdlineDs {
            seed_from: Some(from.to_string()),
            instance_id: Some("iid-cmdline".into()),
            local_hostname: None,
        }
    }

    #[test]
    fn seed_urls() {
        assert_eq!(seed_url("http://h/a/", "user-data"), "http://h/a/user-data");
        assert_eq!(seed_url("http://h/a", "user-data"), "http://h/a/user-data");
        assert_eq!(
            seed_url("http://h/?f=", "user-data"),
            "http://h/?f=user-data"
        );
        assert_eq!(
            seed_url("http://h/%s.txt", "meta-data"),
            "http://h/meta-data.txt"
        );
    }

    #[test]
    fn http_seed_with_overrides() {
        let base = test_server(vec![
            ("/s/meta-data", vec![test_ok("instance-id: iid-server\n")]),
            ("/s/user-data", vec![test_ok("#cloud-config\n")]),
            ("/s/network-config", vec![test_ok("version: 2\n")]),
        ]);
        let ds = ds(&format!("{base}/s"));
        let seed = find(None, &no_state(), DsMode::Auto, Some(&ds))
            .unwrap()
            .unwrap();
        assert_eq!(seed.meta_data, "instance-id: iid-server\n");
        assert_eq!(seed.user_data.as_deref(), Some("#cloud-config\n"));
        assert_eq!(seed.network_config.as_deref(), Some("version: 2\n"));
        assert_eq!(seed.instance_id.as_deref(), Some("iid-cmdline"));
    }

    #[test]
    fn a_server_error_is_retried_and_never_half_a_seed() {
        let busy = "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".to_string();
        let base = test_server(vec![
            ("/meta-data", vec![test_ok("instance-id: a\n")]),
            ("/user-data", vec![busy.clone(), test_ok("#!/bin/sh\n")]),
            ("/down/meta-data", vec![test_ok("instance-id: a\n")]),
            ("/down/user-data", vec![busy]),
        ]);
        let seed = read_seed_from(&base, Duration::from_secs(10)).unwrap();
        assert_eq!(seed.user_data.as_deref(), Some("#!/bin/sh\n"));
        let error = read_seed_from(&format!("{base}/down/"), Duration::ZERO).unwrap_err();
        assert!(error.contains("503"), "{error}");
    }

    #[test]
    fn seeds_that_can_never_be_read_fail_at_once() {
        let base = test_server(vec![]);
        let start = Instant::now();
        assert!(read_seed_from(&base, HTTP_WAIT).is_err());
        assert!(read_seed_from("https://h/", HTTP_WAIT).is_err());
        assert!(read_seed_from("/nonexistent/seed/", HTTP_WAIT).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_failed_named_seed_falls_back_without_its_overrides() {
        let state = std::env::temp_dir().join(format!("tci-fallback-{}", std::process::id()));
        fs::create_dir_all(state.join("seed")).unwrap();
        fs::write(state.join("seed/meta-data"), "instance-id: iid-local\n").unwrap();
        let ds = ds("/nonexistent/seed/");
        let seed = find(None, state.to_str().unwrap(), DsMode::Auto, Some(&ds))
            .unwrap()
            .unwrap();
        assert_eq!(seed.meta_data, "instance-id: iid-local\n");
        assert_eq!(seed.instance_id, None);
        // `ds=nocloud;i=…` without a seed of its own names the found one.
        let ds = CmdlineDs {
            seed_from: None,
            ..ds
        };
        let seed = find(None, state.to_str().unwrap(), DsMode::Auto, Some(&ds))
            .unwrap()
            .unwrap();
        assert_eq!(seed.instance_id.as_deref(), Some("iid-cmdline"));
        fs::remove_dir_all(&state).ok();
    }
}
