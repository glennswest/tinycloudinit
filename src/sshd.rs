//! What a seed says of the SSH server: its host keys, whether passwords and
//! root may log in. Everything goes where OpenSSH reads it: `/etc/ssh`.

use crate::config::CloudConfig;
use crate::Ctx;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

type Result<T> = std::result::Result<T, String>;

const ETC_SSH: &str = "/etc/ssh";
const TYPES: [&str; 4] = ["ed25519", "ecdsa", "rsa", "dsa"];
/// The first value that sshd reads counts, and it reads these files first.
const DROP_IN: &str = "50-cloud-init.conf";

pub fn apply(cfg: Option<&CloudConfig>, ctx: &Ctx) -> Result<()> {
    let default = CloudConfig::default();
    let cfg = cfg.unwrap_or(&default);
    let directory = Path::new(ETC_SSH);
    let mut settings = host_keys(cfg, directory, ctx)?;
    if let Some(allowed) = password_login(cfg) {
        let value = if allowed { "yes" } else { "no" };
        settings.push(("PasswordAuthentication".into(), value.into()));
    }
    if settings.is_empty() {
        return Ok(());
    }
    if ctx.dry_run {
        println!("DRY: would set for sshd: {settings:?}");
        return Ok(());
    }
    let path = configure(directory, &settings)?;
    for (name, value) in &settings {
        println!("tinycloudinit: {}: {name} {value}", path.display());
    }
    Ok(())
}

fn password_login(cfg: &CloudConfig) -> Option<bool> {
    let value = cfg.ssh_pwauth.as_ref()?;
    let choice = value.as_bool();
    if choice.is_none() && !value.is_unchanged() {
        eprintln!("tinycloudinit: ssh_pwauth is not true, false or unchanged; ignored");
    }
    choice
}

/// What goes in front of root's keys with `disable_root: true`. The key then
/// logs in to be told which user to take.
pub fn root_key_options(cfg: &CloudConfig) -> Option<String> {
    if !cfg.disable_root.as_ref().and_then(|v| v.as_bool())? {
        return None;
    }
    let user = cfg
        .users
        .iter()
        .map(|user| user.name())
        .find(|name| !matches!(*name, "" | "default" | "root"))
        .unwrap_or("NONE");
    let options = cfg.disable_root_opts.clone().unwrap_or_else(|| {
        "no-port-forwarding,no-agent-forwarding,no-X11-forwarding,\
         command=\"echo 'Please login as the user \\\"$USER\\\" rather than the user \
         \\\"$DISABLE_USER\\\".';echo;sleep 10;exit 142\""
            .to_string()
    });
    Some(
        options
            .replace("$USER", user)
            .replace("$DISABLE_USER", "root"),
    )
}

// ---- host keys -----------------------------------------------------------

/// Install the seed's host keys, or make one if there is none. Returns the
/// settings that sshd needs for them.
fn host_keys(cfg: &CloudConfig, directory: &Path, ctx: &Ctx) -> Result<Vec<(String, String)>> {
    let mut settings = Vec::new();
    let path = |kind: &str| directory.join(format!("ssh_host_{kind}_key"));
    if ctx.dry_run {
        println!(
            "DRY: would install {} host key file(s), or make those that are missing",
            cfg.ssh_keys.len()
        );
        return Ok(settings);
    }
    if cfg.ssh_deletekeys.as_ref().and_then(|v| v.as_bool()) == Some(true) {
        for kind in TYPES {
            for suffix in ["", ".pub", "-cert.pub"] {
                fs::remove_file(with_suffix(&path(kind), suffix)).ok();
            }
        }
    }
    if cfg.ssh_keys.is_empty() {
        let kinds = cfg.ssh_genkeytypes.clone();
        for kind in kinds.unwrap_or_else(|| vec!["ed25519".into()]) {
            if !TYPES.contains(&kind.as_str()) {
                eprintln!("tinycloudinit: ssh_genkeytypes: there is no type '{kind}'");
            } else if fs::metadata(path(&kind)).map_or(true, |key| key.len() == 0) {
                generate(&kind, &path(&kind))?;
            }
        }
        return Ok(settings);
    }
    for name in cfg.ssh_keys.keys() {
        let known = name.rsplit_once('_').is_some_and(|(kind, part)| {
            TYPES.contains(&kind) && ["private", "public", "certificate"].contains(&part)
        });
        if !known {
            eprintln!("tinycloudinit: ssh_keys: '{name}' is not a host key; ignored");
        }
    }
    for kind in TYPES {
        let given = |part: &str| {
            let text = cfg.ssh_keys.get(&format!("{kind}_{part}"))?.trim();
            (!text.is_empty()).then(|| format!("{text}\n"))
        };
        let key = path(kind);
        let public = with_suffix(&key, ".pub");
        if let Some(private) = given("private") {
            write(&key, &private, 0o600)?;
            println!("tinycloudinit: host key {} installed", key.display());
            // One that is there belongs to the key before this one.
            fs::remove_file(&public).ok();
            if given("public").is_none() {
                match public_of(&private, &key) {
                    Some(text) => write(&public, &text, 0o644)?,
                    None => eprintln!(
                        "tinycloudinit: ssh_keys: {kind}_public is missing and cannot be told from {kind}_private"
                    ),
                }
            }
        }
        if let Some(text) = given("public") {
            write(&public, &text, 0o644)?;
        }
        if let Some(text) = given("certificate") {
            let certificate = with_suffix(&key, "-cert.pub");
            write(&certificate, &text, 0o644)?;
            settings.push((
                "HostCertificate".to_string(),
                certificate.display().to_string(),
            ));
        }
    }
    Ok(settings)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Write a file in one step, never readable by others before its mode is set.
fn write(path: &Path, text: &str, mode: u32) -> Result<()> {
    let failed = |e: std::io::Error| format!("write {}: {e}", path.display());
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory).map_err(failed)?;
    }
    let new = with_suffix(path, ".new");
    fs::remove_file(&new).ok();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)
        .map_err(failed)?;
    file.write_all(text.as_bytes()).map_err(failed)?;
    file.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(failed)?;
    file.sync_all().map_err(failed)?;
    fs::rename(&new, path).map_err(failed)
}

fn generate(kind: &str, path: &Path) -> Result<()> {
    if kind == "ed25519" {
        let (private, public) = new_ed25519()?;
        write(path, &private, 0o600)?;
        write(&with_suffix(path, ".pub"), &public, 0o644)?;
        let fingerprint = fingerprint(&public).unwrap_or_default();
        println!(
            "tinycloudinit: host key {} made: {fingerprint}",
            path.display()
        );
        return Ok(());
    }
    let Some(keygen) = crate::apply::find_tool("ssh-keygen") else {
        eprintln!("tinycloudinit: a host key of type {kind} needs ssh-keygen, which is absent");
        return Ok(());
    };
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory).map_err(|e| format!("{}: {e}", directory.display()))?;
    }
    fs::remove_file(path).ok();
    let status = Command::new(keygen)
        .args(["-q", "-t", kind, "-N", "", "-C", "", "-f"])
        .arg(path)
        .status()
        .map_err(|e| format!("ssh-keygen: {e}"))?;
    if status.success() {
        println!("tinycloudinit: host key {} made", path.display());
    } else {
        eprintln!("tinycloudinit: ssh-keygen -t {kind}: {status}");
    }
    Ok(())
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    // It waits until the kernel has collected enough, unlike /dev/urandom.
    #[cfg(target_os = "linux")]
    {
        while unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), N, 0) } != N as isize {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(format!("no random numbers for a host key: {error}"));
            }
        }
        Ok(bytes)
    }
    #[cfg(not(target_os = "linux"))]
    {
        use std::io::Read;
        fs::File::open("/dev/urandom")
            .and_then(|mut source| source.read_exact(&mut bytes))
            .map_err(|e| format!("no random numbers for a host key: {e}"))?;
        Ok(bytes)
    }
}

fn put(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

const MAGIC: &[u8] = b"openssh-key-v1\0";
const BEGIN: &str = concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----");
const END: &str = concat!("-----END OPENSSH ", "PRIVATE KEY-----");

/// A new key as the texts of its private and public file, in OpenSSH's form
/// (PROTOCOL.key in its source).
fn new_ed25519() -> Result<(String, String)> {
    let seed = random::<32>()?;
    let public = ed25519_dalek::SigningKey::from_bytes(&seed)
        .verifying_key()
        .to_bytes();
    let mut blob = Vec::new();
    put(&mut blob, b"ssh-ed25519");
    put(&mut blob, &public);

    let check = random::<4>()?;
    let mut secret = Vec::new();
    secret.extend_from_slice(&check);
    secret.extend_from_slice(&check);
    put(&mut secret, b"ssh-ed25519");
    put(&mut secret, &public);
    put(&mut secret, &[seed, public].concat());
    put(&mut secret, b"");
    for pad in 1.. {
        if secret.len() % 8 == 0 {
            break;
        }
        secret.push(pad);
    }

    let mut key = MAGIC.to_vec();
    put(&mut key, b"none");
    put(&mut key, b"none");
    put(&mut key, b"");
    key.extend_from_slice(&1u32.to_be_bytes());
    put(&mut key, &blob);
    put(&mut key, &secret);

    let encoded = STANDARD.encode(key);
    let mut private = format!("{BEGIN}\n");
    for line in encoded.as_bytes().chunks(70) {
        private.push_str(&String::from_utf8_lossy(line));
        private.push('\n');
    }
    private.push_str(&format!("{END}\n"));
    Ok((private, format!("ssh-ed25519 {}\n", STANDARD.encode(blob))))
}

/// The public half of a private key. OpenSSH's own form has it in the clear,
/// for every type; for others ssh-keygen is asked.
fn public_of(private: &str, path: &Path) -> Option<String> {
    let embedded = || {
        let body = private.trim().strip_prefix(BEGIN)?.strip_suffix(END)?;
        let body: String = body.split_whitespace().collect();
        let bytes = STANDARD.decode(body).ok()?;
        let mut rest = bytes.strip_prefix(MAGIC)?;
        fn take<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
            let (length, after) = rest.split_first_chunk::<4>()?;
            let (data, after) = after.split_at_checked(u32::from_be_bytes(*length) as usize)?;
            *rest = after;
            Some(data)
        }
        for _ in ["cipher", "kdf", "kdf options"] {
            take(&mut rest)?;
        }
        rest = rest.get(4..)?;
        let blob = take(&mut rest)?;
        let kind = String::from_utf8(take(&mut &*blob)?.to_vec()).ok()?;
        Some(format!("{kind} {}\n", STANDARD.encode(blob)))
    };
    embedded().or_else(|| {
        let output = Command::new(crate::apply::find_tool("ssh-keygen")?)
            .args(["-y", "-P", "", "-f"])
            .arg(path)
            .output()
            .ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        (output.status.success() && !text.trim().is_empty()).then_some(text)
    })
}

fn fingerprint(public: &str) -> Option<String> {
    let blob = STANDARD.decode(public.split_whitespace().nth(1)?).ok()?;
    let digest = STANDARD_NO_PAD.encode(Sha256::digest(blob));
    Some(format!("SHA256:{digest}"))
}

// ---- sshd_config ---------------------------------------------------------

/// Put settings into sshd's configuration: into a file of its own where
/// `sshd_config` includes such files (or is absent), else into `sshd_config`.
fn configure(directory: &Path, settings: &[(String, String)]) -> Result<PathBuf> {
    let main = directory.join("sshd_config");
    let includes = match fs::read_to_string(&main) {
        Ok(text) => text.lines().any(|line| {
            let mut words = line.split_whitespace();
            words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("include"))
                && words.any(|word| word.contains("sshd_config.d/"))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(format!("read {}: {e}", main.display())),
    };
    let path = if includes {
        directory.join("sshd_config.d").join(DROP_IN)
    } else {
        main
    };
    let (old, mode) = match fs::read_to_string(&path) {
        Ok(text) => {
            let mode = fs::metadata(&path).map_or(0o600, |m| m.permissions().mode() & 0o7777);
            (text, mode)
        }
        Err(_) => (String::new(), 0o600),
    };
    let new = set(&old, settings);
    if new != old {
        write(&path, &new, mode)?;
    }
    Ok(path)
}

/// Settings before the first `Match` hold for everybody, and the first of a
/// name counts. HostCertificate can be there once for each key.
fn set(config: &str, settings: &[(String, String)]) -> String {
    let mut lines: Vec<String> = config.lines().map(str::to_string).collect();
    let name_of = |line: &str| -> String {
        line.trim_start()
            .split(|c: char| c.is_whitespace() || c == '=')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let mut new = Vec::new();
    for (name, value) in settings {
        let line = format!("{name} {value}");
        let end = lines
            .iter()
            .position(|line| name_of(line) == "match")
            .unwrap_or(lines.len());
        let several = name == "HostCertificate";
        let same = lines[..end].iter().position(|old| {
            if several {
                old.trim() == line
            } else {
                name_of(old) == name.to_ascii_lowercase()
            }
        });
        match same {
            Some(i) => lines[i] = line,
            None => new.push(line),
        }
    }
    new.append(&mut lines);
    new.iter().map(|line| format!("{line}\n")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tci-ssh-{tag}-{}", std::process::id()));
        fs::remove_dir_all(&d).ok();
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ctx() -> Ctx {
        Ctx {
            dry_run: false,
            state_dir: "/nonexistent".into(),
        }
    }

    fn config(yaml: &str) -> CloudConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// OpenSSH reads the key, and gets the same public half from it.
    #[test]
    fn a_generated_key_is_openssh_s() {
        let d = tmpdir("gen");
        assert!(host_keys(&config("{}"), &d, &ctx()).unwrap().is_empty());
        let key = d.join("ssh_host_ed25519_key");
        let public = fs::read_to_string(d.join("ssh_host_ed25519_key.pub")).unwrap();
        assert_eq!(
            (mode(&key), mode(&d.join("ssh_host_ed25519_key.pub"))),
            (0o600, 0o644)
        );
        let private = fs::read_to_string(&key).unwrap();
        assert_eq!(public_of(&private, &key), Some(public.clone()));
        match Command::new("ssh-keygen").arg("-yf").arg(&key).output() {
            Ok(out) => {
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), public.trim());
                let out = Command::new("ssh-keygen")
                    .arg("-lf")
                    .arg(&key)
                    .output()
                    .unwrap();
                let shown = String::from_utf8_lossy(&out.stdout).into_owned();
                assert!(shown.contains(&fingerprint(&public).unwrap()), "{shown}");
            }
            Err(_) => eprintln!("ssh-keygen is not here; its check is left out"),
        }
        // A second run keeps the key, and ssh_deletekeys makes a new one.
        host_keys(&config("{}"), &d, &ctx()).unwrap();
        assert_eq!(fs::read_to_string(&key).unwrap(), private);
        host_keys(&config("ssh_deletekeys: true"), &d, &ctx()).unwrap();
        assert_ne!(fs::read_to_string(&key).unwrap(), private);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn given_keys_are_installed() {
        let d = tmpdir("given");
        let (private, public) = new_ed25519().unwrap();
        fs::write(d.join("ssh_host_ed25519_key.pub"), "old").unwrap();
        let mut cfg = config("{}");
        cfg.ssh_keys
            .insert("ed25519_private".into(), private.clone());
        cfg.ssh_keys
            .insert("ed25519_certificate".into(), "cert".into());
        cfg.ssh_keys
            .insert("rsa_public".into(), "ssh-rsa EXAMPLE".into());
        cfg.ssh_keys.insert("other".into(), "x".into());
        let settings = host_keys(&cfg, &d, &ctx()).unwrap();
        let read = |name: &str| fs::read_to_string(d.join(name)).unwrap();
        assert_eq!(read("ssh_host_ed25519_key"), private);
        assert_eq!(read("ssh_host_ed25519_key.pub"), public);
        assert_eq!(read("ssh_host_rsa_key.pub"), "ssh-rsa EXAMPLE\n");
        assert_eq!(settings.len(), 1);
        assert!(settings[0].1.ends_with("/ssh_host_ed25519_key-cert.pub"));
        fs::remove_dir_all(&d).ok();
    }

    fn pair(name: &str, value: &str) -> (String, String) {
        (name.to_string(), value.to_string())
    }

    #[test]
    fn sshd_settings() {
        let no = [pair("PasswordAuthentication", "no")];
        assert_eq!(set("", &no), "PasswordAuthentication no\n");
        assert_eq!(
            set("# PasswordAuthentication yes\nMatch User a\n  PasswordAuthentication yes\n", &no),
            "PasswordAuthentication no\n# PasswordAuthentication yes\nMatch User a\n  PasswordAuthentication yes\n"
        );
        assert_eq!(
            set("Port 22\npasswordauthentication=yes\n", &no),
            "Port 22\nPasswordAuthentication no\n"
        );
        let certs = [pair("HostCertificate", "/a"), pair("HostCertificate", "/b")];
        let once = set("", &certs);
        assert_eq!(once, "HostCertificate /a\nHostCertificate /b\n");
        assert_eq!(set(&once, &certs), once);
    }

    #[test]
    fn the_file_that_sshd_reads_is_chosen() {
        let d = tmpdir("conf");
        let no = [pair("PasswordAuthentication", "no")];
        let drop_in = d.join("sshd_config.d").join(DROP_IN);
        assert_eq!(configure(&d, &no).unwrap(), drop_in);
        assert_eq!(mode(&drop_in), 0o600);
        fs::write(d.join("sshd_config"), "Port 22\n").unwrap();
        assert_eq!(configure(&d, &no).unwrap(), d.join("sshd_config"));
        fs::write(
            d.join("sshd_config"),
            "Include /etc/ssh/sshd_config.d/*.conf\n",
        )
        .unwrap();
        assert_eq!(configure(&d, &no).unwrap(), drop_in);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn password_login_forms() {
        let of = |text: &str| password_login(&config(text));
        assert_eq!(of("ssh_pwauth: true"), Some(true));
        assert_eq!(of("ssh_pwauth: 'yes'"), Some(true));
        assert_eq!(of("ssh_pwauth: no"), Some(false));
        assert_eq!(of("ssh_pwauth: unchanged"), None);
        assert_eq!(of("ssh_pwauth: maybe"), None);
        assert_eq!(of("{}"), None);
    }

    #[test]
    fn root_keys_are_disabled_on_request() {
        assert_eq!(root_key_options(&config("{}")), None);
        assert_eq!(root_key_options(&config("disable_root: false")), None);
        let options = root_key_options(&config(
            "disable_root: true\nusers: [default, root, {name: core}]",
        ))
        .unwrap();
        assert!(options.starts_with("no-port-forwarding,"), "{options}");
        assert!(
            options.contains(r#"the user \"core\" rather than the user \"root\"."#),
            "{options}"
        );
        let options = root_key_options(&config("disable_root: true\ndisable_root_opts: no-pty"));
        assert_eq!(options.as_deref(), Some("no-pty"));
    }
}
