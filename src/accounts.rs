//! The account files: `/etc/passwd`, `/etc/shadow`, `/etc/group` and
//! `/etc/gshadow`. For systems without shadow-utils this adds users and sets
//! passwords as `useradd` and `chpasswd -e` would, with the ranges and ages of
//! `/etc/login.defs`, the defaults of `/etc/default/useradd` and `/etc/skel`.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, String>;

const PASSWD: &str = "etc/passwd";
const SHADOW: &str = "etc/shadow";
const GROUP: &str = "etc/group";
const GSHADOW: &str = "etc/gshadow";

pub struct Accounts {
    root: PathBuf,
    /// lchown(2), except in tests, which do not run as root.
    chown: fn(&Path, u32, u32) -> std::io::Result<()>,
}

#[derive(Debug, Default)]
pub struct NewUser {
    pub name: String,
    pub gecos: String,
    pub shell: Option<String>,
    pub home: Option<String>,
    /// Supplementary groups. One that does not exist is created.
    pub groups: Vec<String>,
    pub system: bool,
}

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

impl Accounts {
    /// The accounts of the running system.
    pub fn system() -> Accounts {
        Accounts {
            root: PathBuf::from("/"),
            chown: |path, uid, gid| std::os::unix::fs::lchown(path, Some(uid), Some(gid)),
        }
    }

    /// Whether `name` has a line of its own in `/etc/passwd`.
    pub fn exists(&self, name: &str) -> bool {
        self.read(PASSWD)
            .ok()
            .flatten()
            .is_some_and(|passwd| find(&passwd, name).is_some())
    }

    pub fn user(&self, name: &str) -> Option<Entry> {
        let passwd = self.read(PASSWD).ok().flatten().unwrap_or_default();
        let entry = find(&passwd, name).and_then(|line| {
            Some(Entry {
                uid: field(line, 2)?.parse().ok()?,
                gid: field(line, 3)?.parse().ok()?,
                home: field(line, 5)?.to_string(),
            })
        });
        // A small image may have no line for root, which exists all the same.
        entry.or_else(|| {
            (name == "root").then(|| Entry {
                uid: 0,
                gid: 0,
                home: "/root".into(),
            })
        })
    }

    pub fn group_id(&self, name: &str) -> Option<u32> {
        let group = self.read(GROUP).ok().flatten()?;
        field(find(&group, name)?, 2)?.parse().ok()
    }

    /// Add a user with a group of its own and a locked password, and create
    /// its home unless it is a system user.
    pub fn add_user(&self, user: &NewUser) -> Result<()> {
        let name = user.name.as_str();
        valid_name(name)?;
        for group in &user.groups {
            valid_name(group)?;
        }
        let _lock = self.lock()?;
        let mut passwd = self.read(PASSWD)?.unwrap_or_default();
        let mut shadow = self.read(SHADOW)?.unwrap_or_default();
        let mut group = self.read(GROUP)?.unwrap_or_default();
        let mut gshadow = self.read(GSHADOW)?;
        if find(&passwd, name).is_some() {
            return Err(format!("user '{name}' already exists"));
        }

        let shell = match &user.shell {
            Some(shell) => shell.clone(),
            None => self
                .setting("etc/default/useradd", "SHELL")
                .or_else(|| {
                    find(&passwd, "root")
                        .and_then(|l| field(l, 6))
                        .map(Into::into)
                })
                .filter(|shell| !shell.is_empty())
                .unwrap_or_else(|| "/bin/sh".into()),
        };
        let home = match &user.home {
            Some(home) => home.clone(),
            None => {
                let base = self.setting("etc/default/useradd", "HOME");
                format!("{}/{name}", base.as_deref().unwrap_or("/home"))
            }
        };
        for (what, value) in [
            ("gecos", &user.gecos),
            ("shell", &shell),
            ("homedir", &home),
        ] {
            if value.contains([':', '\n', '\r', '\0']) {
                return Err(format!(
                    "user '{name}': {what} has a character it cannot have"
                ));
            }
        }
        if !home.starts_with('/') {
            return Err(format!("user '{name}': homedir '{home}' is not absolute"));
        }

        // The user and its group get the same number, so it has to be free as both.
        let uids = numbers(&passwd);
        let mut used = numbers(&group);
        used.extend(&uids);
        let users = self.range("UID", user.system);
        let (uid, gid) = match find(&group, name) {
            Some(line) => {
                let gid = field(line, 2)
                    .and_then(|gid| gid.parse().ok())
                    .ok_or_else(|| format!("group '{name}' has no number"))?;
                println!("tinycloudinit: user '{name}' joins the group of that name");
                let same = users.0 <= gid && gid <= users.1 && !uids.contains(&gid);
                let uid = if same {
                    gid
                } else {
                    free_id(users, &used, user.system)?
                };
                (uid, gid)
            }
            None => {
                let id = free_id(users, &used, user.system)?;
                add_group(&mut group, gshadow.as_mut(), name, id);
                (id, id)
            }
        };
        used.push(uid);
        for extra in user.groups.iter().filter(|extra| *extra != name) {
            if find(&group, extra).is_none() {
                let id = free_id(self.range("GID", false), &used, false)?;
                used.push(id);
                add_group(&mut group, gshadow.as_mut(), extra, id);
                println!("tinycloudinit: group '{extra}' created");
            }
            add_member(&mut group, extra, name);
            if let Some(gshadow) = gshadow.as_mut() {
                add_member(gshadow, extra, name);
            }
        }

        if find(&shadow, name).is_none() {
            let age = |key: &str| {
                self.setting("etc/login.defs", key)
                    .filter(|days| !user.system && days.parse::<u32>().is_ok())
                    .unwrap_or_default()
            };
            append(
                &mut shadow,
                &format!(
                    "{name}:!:{}:{}:{}:{}:::",
                    today(),
                    age("PASS_MIN_DAYS"),
                    age("PASS_MAX_DAYS"),
                    age("PASS_WARN_AGE")
                ),
            );
        }
        append(
            &mut passwd,
            &format!("{name}:x:{uid}:{gid}:{}:{home}:{shell}", user.gecos),
        );

        // The passwd line is what makes the user exist, so it comes last: a run
        // that was cut before it starts again from the top.
        if !user.system {
            self.create_home(&home, uid, gid)?;
        }
        self.replace(GROUP, &group, 0o644)?;
        if let Some(gshadow) = gshadow {
            self.replace(GSHADOW, &gshadow, 0o600)?;
        }
        self.replace(SHADOW, &shadow, 0o600)?;
        self.replace(PASSWD, &passwd, 0o644)
    }

    /// Set the crypt(3) hash of a user. `unlock` takes off the '!' in front of
    /// it, as `usermod -U` does.
    pub fn set_password(&self, name: &str, hash: &str, unlock: bool) -> Result<()> {
        if hash.contains([':', '\n', '\r', '\0']) {
            return Err(format!("the password hash for '{name}' is not one"));
        }
        let hash = match hash.strip_prefix('!') {
            Some(rest) if unlock && !rest.is_empty() => rest,
            _ => hash,
        };
        let _lock = self.lock()?;
        let mut passwd = self.read(PASSWD)?.unwrap_or_default();
        let mut shadow = self.read(SHADOW)?.unwrap_or_default();
        let line = find(&passwd, name).ok_or_else(|| format!("user '{name}' does not exist"))?;
        let in_shadow = field(line, 1) == Some("x");
        if find(&shadow, name).is_none() {
            append(&mut shadow, &format!("{name}:!::::::"));
        }
        edit(&mut shadow, name, |fields| {
            fields.resize(fields.len().max(9), String::new());
            fields[1] = hash.to_string();
            fields[2] = today();
        });
        self.replace(SHADOW, &shadow, 0o600)?;
        if !in_shadow {
            edit(&mut passwd, name, |fields| fields[1] = "x".into());
            self.replace(PASSWD, &passwd, 0o644)?;
        }
        Ok(())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name.trim_start_matches('/'))
    }

    fn read(&self, name: &str) -> Result<Option<String>> {
        match fs::read_to_string(self.path(name)) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("read /{name}: {e}")),
        }
    }

    /// A value of `/etc/login.defs` ("KEY value") or `/etc/default/useradd`
    /// ("KEY=value").
    fn setting(&self, file: &str, key: &str) -> Option<String> {
        let text = self.read(file).ok().flatten()?;
        text.lines().find_map(|line| {
            let (found, value) = line.trim().split_once([' ', '\t', '='])?;
            (found == key).then(|| value.trim().trim_matches('"').to_string())
        })
    }

    /// The first and last number for new users ("UID") or groups ("GID").
    fn range(&self, kind: &str, system: bool) -> (u32, u32) {
        let number = |key: String, default| {
            self.setting("etc/login.defs", &key)
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        if system {
            (
                number(format!("SYS_{kind}_MIN"), 201),
                number(format!("SYS_{kind}_MAX"), 999),
            )
        } else {
            (
                number(format!("{kind}_MIN"), 1000),
                number(format!("{kind}_MAX"), 60000),
            )
        }
    }

    /// Create a home from `/etc/skel`. One that exists is left as it is.
    fn create_home(&self, home: &str, uid: u32, gid: u32) -> Result<()> {
        let path = self.path(home);
        if path.exists() {
            println!("tinycloudinit: {home} exists and is left as it is");
            return Ok(());
        }
        let failed = |e: std::io::Error| format!("create {home}: {e}");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        let mode = self
            .setting("etc/login.defs", "HOME_MODE")
            .and_then(|mode| u32::from_str_radix(&mode, 8).ok())
            .unwrap_or(0o700);
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(failed)?;
        let skel = self.path("etc/skel");
        if skel.is_dir() {
            self.copy_tree(&skel, &path, uid, gid).map_err(failed)?;
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).map_err(failed)?;
        (self.chown)(&path, uid, gid).map_err(failed)
    }

    fn copy_tree(&self, from: &Path, to: &Path, uid: u32, gid: u32) -> std::io::Result<()> {
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let target = to.join(entry.file_name());
            if kind.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(entry.path())?, &target)?;
            } else if kind.is_dir() {
                fs::create_dir(&target)?;
                self.copy_tree(&entry.path(), &target, uid, gid)?;
                fs::set_permissions(&target, entry.metadata()?.permissions())?;
            } else if kind.is_file() {
                fs::copy(entry.path(), &target)?;
            } else {
                continue;
            }
            (self.chown)(&target, uid, gid)?;
        }
        Ok(())
    }

    /// Replace an account file in one step, keeping its mode and owner. The
    /// previous one stays beside it as `<name>-`, as shadow-utils leaves it.
    fn replace(&self, name: &str, content: &str, new_mode: u32) -> Result<()> {
        let failed = |e: std::io::Error| format!("write /{name}: {e}");
        let path = self.path(name);
        let path = fs::canonicalize(&path).unwrap_or(path);
        let with = |suffix: &str| {
            let mut name = path.clone().into_os_string();
            name.push(suffix);
            PathBuf::from(name)
        };
        let new = with("+");
        match fs::remove_file(&new) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(failed(e)),
            _ => {}
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)
            .map_err(failed)?;
        file.write_all(content.as_bytes()).map_err(failed)?;
        let mode = match fs::metadata(&path) {
            Ok(old) => {
                (self.chown)(&new, old.uid(), old.gid()).map_err(failed)?;
                fs::copy(&path, with("-")).map_err(failed)?;
                old.mode() & 0o7777
            }
            Err(_) => new_mode,
        };
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(failed)?;
        file.sync_all().map_err(failed)?;
        fs::rename(&new, &path).map_err(failed)
    }

    /// The lock of the account files, as lckpwdf(3) takes it. It ends when the
    /// returned file is closed.
    #[cfg(target_os = "linux")]
    fn lock(&self) -> Result<fs::File> {
        use std::os::fd::AsRawFd;
        let path = self.path("etc/.pwd.lock");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        for _ in 0..150 {
            let mut lock: libc::flock = unsafe { std::mem::zeroed() };
            lock.l_type = libc::F_WRLCK as libc::c_short;
            lock.l_whence = libc::SEEK_SET as libc::c_short;
            if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) } == 0 {
                return Ok(file);
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EAGAIN | libc::EACCES | libc::EINTR) => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                // No locks here (a small kernel, a network root). At boot no one
                // else edits these files, and a boot without its keys is worse.
                _ => {
                    println!(
                        "tinycloudinit: {} cannot be locked: {error}",
                        path.display()
                    );
                    return Ok(file);
                }
            }
        }
        Err(format!("{} is locked by another program", path.display()))
    }

    #[cfg(not(target_os = "linux"))]
    fn lock(&self) -> Result<()> {
        Ok(())
    }
}

/// Names that shadow-utils accepts in Fedora.
fn valid_name(name: &str) -> Result<()> {
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let body = name.strip_suffix('$').unwrap_or(name);
    if body.is_empty()
        || name.len() > 32
        || body.starts_with('-')
        || !body.chars().all(ok)
        || body.chars().all(|c| c.is_ascii_digit())
        || matches!(name, "." | "..")
    {
        return Err(format!("'{name}' is not a valid user or group name"));
    }
    Ok(())
}

fn field(line: &str, index: usize) -> Option<&str> {
    line.split(':').nth(index)
}

fn find<'a>(content: &'a str, name: &str) -> Option<&'a str> {
    content.lines().find(|line| field(line, 0) == Some(name))
}

/// The uids of a passwd file or the gids of a group file.
fn numbers(content: &str) -> Vec<u32> {
    content
        .lines()
        .filter_map(|line| field(line, 2)?.parse().ok())
        .collect()
}

/// The number after the highest one in use, or a gap when that is past the
/// end. System accounts count down from the end instead.
fn free_id((min, max): (u32, u32), used: &[u32], system: bool) -> Result<u32> {
    let free = |id: &u32| !used.contains(id);
    let found = if system {
        (min..=max).rev().find(free)
    } else {
        let top = used.iter().filter(|id| (min..=max).contains(*id)).max();
        match top {
            Some(top) if *top < max => Some(top + 1),
            _ => (min..=max).find(free),
        }
    };
    found.ok_or_else(|| format!("no free number from {min} to {max}"))
}

fn append(content: &mut String, line: &str) {
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(line);
    content.push('\n');
}

/// Change the fields of the line of `name`; every other line stays as it is.
fn edit(content: &mut String, name: &str, change: impl Fn(&mut Vec<String>)) {
    let mut out = String::with_capacity(content.len() + 128);
    let mut done = false;
    for line in content.lines() {
        if !done && field(line, 0) == Some(name) {
            let mut fields: Vec<String> = line.split(':').map(str::to_string).collect();
            change(&mut fields);
            out.push_str(&fields.join(":"));
            done = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    *content = out;
}

fn add_group(group: &mut String, gshadow: Option<&mut String>, name: &str, gid: u32) {
    append(group, &format!("{name}:x:{gid}:"));
    if let Some(gshadow) = gshadow {
        if find(gshadow, name).is_none() {
            append(gshadow, &format!("{name}:!::"));
        }
    }
}

/// The members are the fourth field in both group and gshadow.
fn add_member(content: &mut String, group: &str, user: &str) {
    edit(content, group, |fields| {
        fields.resize(fields.len().max(4), String::new());
        let members = &mut fields[3];
        if members.split(',').any(|member| member == user) {
            return;
        }
        if !members.is_empty() {
            members.push(',');
        }
        members.push_str(user);
    });
}

/// Days since 1970, for the date of a password. Empty if the clock is not set:
/// a 0 there would ask for a new password at the first login.
fn today() -> String {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs() / 86400);
    if days == 0 {
        String::new()
    } else {
        days.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Root(Accounts);

    impl Root {
        fn new(tag: &str, files: &[(&str, &str)]) -> Root {
            let root = std::env::temp_dir().join(format!("tci-acc-{tag}-{}", std::process::id()));
            fs::remove_dir_all(&root).ok();
            fs::create_dir_all(root.join("etc")).unwrap();
            for (name, content) in files {
                let path = root.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            Root(Accounts {
                root,
                chown: |_, _, _| Ok(()),
            })
        }

        fn text(&self, name: &str) -> String {
            fs::read_to_string(self.0.root.join(name)).unwrap()
        }

        fn mode(&self, name: &str) -> u32 {
            fs::metadata(self.0.root.join(name)).unwrap().mode() & 0o7777
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0.root).ok();
        }
    }

    fn user(name: &str) -> NewUser {
        NewUser {
            name: name.into(),
            ..Default::default()
        }
    }

    const ROOT_LINE: &str = "root:x:0:0:root:/root:/bin/brush\n";

    #[test]
    fn a_user_on_a_minimal_image() {
        let r = Root::new("min", &[(PASSWD, ROOT_LINE), (GROUP, "root:x:0:\n")]);
        let new = NewUser {
            gecos: "Core User".into(),
            groups: vec!["wheel".into(), "adm".into()],
            ..user("core")
        };
        r.0.add_user(&new).unwrap();
        // The shell is root's, there being no other default.
        assert_eq!(
            r.text(PASSWD),
            format!("{ROOT_LINE}core:x:1000:1000:Core User:/home/core:/bin/brush\n")
        );
        assert_eq!(
            r.text(GROUP),
            "root:x:0:\ncore:x:1000:\nwheel:x:1001:core\nadm:x:1002:core\n"
        );
        assert_eq!(r.text(SHADOW), format!("core:!:{}::::::\n", today()));
        assert_eq!(r.mode(SHADOW), 0o600);
        assert_eq!(r.mode("home/core"), 0o700);
        assert!(!r.0.root.join(GSHADOW).exists());
        assert_eq!(r.text("etc/passwd-"), ROOT_LINE);
        assert!(!r.0.root.join("etc/passwd+").exists());
        assert!(r.0.exists("core"));
        assert!(r.0.add_user(&user("core")).is_err());
        r.0.add_user(&user("next")).unwrap();
        // Above the groups that were made for the first user.
        assert_eq!(r.0.user("next").unwrap().uid, 1003);
    }

    #[test]
    fn fedora_files_and_defaults() {
        let r = Root::new(
            "fed",
            &[
                (PASSWD, "root:x:0:0:root:/root:/bin/bash\nold:x:1000:1000::/home/old:/bin/bash"),
                (SHADOW, "root:*::0:99999:7:::\n"),
                (GROUP, "root:x:0:\nwheel:x:10:old\nold:x:1000:\n"),
                (GSHADOW, "root:::\nwheel:::old\nold:!::\n"),
                (
                    "etc/login.defs",
                    "# UID_MIN 5\nUID_MIN\t\t 1000\nPASS_MAX_DAYS\t99999\nPASS_MIN_DAYS 0\nPASS_WARN_AGE 7\nHOME_MODE 0750\n",
                ),
                ("etc/default/useradd", "HOME=/srv\nSHELL=/bin/zsh\n"),
                ("etc/skel/.bashrc", "rc\n"),
                ("etc/skel/.config/a", "a\n"),
            ],
        );
        fs::set_permissions(r.0.path(SHADOW), fs::Permissions::from_mode(0o400)).unwrap();
        let new = NewUser {
            groups: vec!["wheel".into()],
            ..user("glenn")
        };
        r.0.add_user(&new).unwrap();
        assert!(r
            .text(PASSWD)
            .ends_with("\nglenn:x:1001:1001::/srv/glenn:/bin/zsh\n"));
        assert!(r.text(GROUP).contains("wheel:x:10:old,glenn\n"));
        assert!(r.text(GSHADOW).contains("wheel:::old,glenn\n"));
        assert!(r.text(GSHADOW).ends_with("glenn:!::\n"));
        assert!(r
            .text(SHADOW)
            .ends_with(&format!("glenn:!:{}:0:99999:7:::\n", today())));
        assert_eq!(r.mode(SHADOW), 0o400);
        assert_eq!(r.mode("srv/glenn"), 0o750);
        assert_eq!(r.text("srv/glenn/.bashrc"), "rc\n");
        assert_eq!(r.text("srv/glenn/.config/a"), "a\n");
    }

    #[test]
    fn system_user() {
        let r = Root::new("sys", &[(PASSWD, "a:x:999:999::/:/x\n"), (GROUP, "")]);
        let new = NewUser {
            system: true,
            shell: Some("/sbin/nologin".into()),
            home: Some("/var/lib/svc".into()),
            ..user("svc")
        };
        r.0.add_user(&new).unwrap();
        assert!(r
            .text(PASSWD)
            .ends_with("svc:x:998:998::/var/lib/svc:/sbin/nologin\n"));
        assert!(!r.0.root.join("var/lib/svc").exists());
    }

    #[test]
    fn a_run_that_was_cut_is_finished() {
        let r = Root::new(
            "cut",
            &[
                (PASSWD, ROOT_LINE),
                (GROUP, "core:x:1000:\nwheel:x:1001:core\n"),
                (SHADOW, "core:!:20000::::::\n"),
                ("home/core/kept", ""),
            ],
        );
        let new = NewUser {
            groups: vec!["wheel".into()],
            ..user("core")
        };
        r.0.add_user(&new).unwrap();
        assert_eq!(
            r.0.user("core"),
            Some(Entry {
                uid: 1000,
                gid: 1000,
                home: "/home/core".into()
            })
        );
        assert_eq!(r.text(GROUP), "core:x:1000:\nwheel:x:1001:core\n");
        assert_eq!(r.text(SHADOW), "core:!:20000::::::\n");
        assert!(r.0.root.join("home/core/kept").exists());
    }

    #[test]
    fn passwords() {
        let r = Root::new(
            "pw",
            &[
                (PASSWD, "a:x:1:1::/:/x\nb::2:2::/:/x\n"),
                (SHADOW, "a:!:1:0:99999:7:::\n"),
            ],
        );
        r.0.set_password("a", "$6$EXAMPLE$hash", false).unwrap();
        r.0.set_password("b", "!$6$EXAMPLE$hash", true).unwrap();
        let day = today();
        assert_eq!(
            r.text(SHADOW),
            format!("a:$6$EXAMPLE$hash:{day}:0:99999:7:::\nb:$6$EXAMPLE$hash:{day}::::::\n")
        );
        assert_eq!(r.text(PASSWD), "a:x:1:1::/:/x\nb:x:2:2::/:/x\n");
        assert!(r.0.set_password("a", "x\nroot::0", false).is_err());
        assert!(r.0.set_password("none", "x", false).is_err());
    }

    #[test]
    fn refuses_what_would_break_the_files() {
        let r = Root::new("bad", &[(PASSWD, ROOT_LINE)]);
        for name in ["", "a:b", "a/b", "-a", "12", "..", "a\nb", "a b"] {
            assert!(r.0.add_user(&user(name)).is_err(), "{name:?}");
        }
        let bad = [
            NewUser {
                gecos: "x:0:0".into(),
                ..user("a")
            },
            NewUser {
                shell: Some("/x\nroot2::0:0::/:/x".into()),
                ..user("a")
            },
            NewUser {
                home: Some("relative".into()),
                ..user("a")
            },
            NewUser {
                groups: vec!["g:x".into()],
                ..user("a")
            },
        ];
        for new in &bad {
            assert!(r.0.add_user(new).is_err(), "{new:?}");
        }
        assert_eq!(r.text(PASSWD), ROOT_LINE);
    }

    #[test]
    fn root_needs_no_line() {
        let r = Root::new("root", &[]);
        assert!(!r.0.exists("root"));
        assert_eq!(r.0.user("root").unwrap().home, "/root");
        assert_eq!(r.0.user("other"), None);
    }

    #[test]
    fn numbers_run_out() {
        assert_eq!(free_id((1, 3), &[], false), Ok(1));
        assert_eq!(free_id((1, 3), &[3, 9], false), Ok(1));
        assert_eq!(free_id((1, 3), &[3], true), Ok(2));
        assert!(free_id((1, 2), &[1, 2], false).is_err());
    }
}
