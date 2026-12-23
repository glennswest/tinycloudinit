mod accounts;
mod apply;
mod cmdline;
mod config;
mod datasource;
mod ec2;
mod growpart;
mod http;

use datasource::DsMode;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const STATE_DIR: &str = "/var/lib/tinycloudinit";
/// Its presence turns this program off at boot.
const DISABLED: &str = "/etc/tinycloudinit.disabled";
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Ctx {
    pub dry_run: bool,
    pub state_dir: PathBuf,
}

fn main() -> ExitCode {
    // An init that is not systemd may start this program with no environment,
    // and runcmd and user scripts need to find their commands.
    if std::env::var_os("PATH").is_none_or(|path| path.is_empty()) {
        std::env::set_var("PATH", DEFAULT_PATH);
    }
    let mut seed_dir: Option<String> = None;
    let mut state_dir = STATE_DIR.to_string();
    let mut dry_run = false;
    let mut force = false;
    let mut mode = DsMode::Auto;
    let mut grow: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--seed" => match args.next() {
                Some(v) => seed_dir = Some(v),
                None => return usage_error("--seed requires a directory"),
            },
            "--datasource" => match args.next().as_deref() {
                Some("auto") => mode = DsMode::Auto,
                Some("nocloud") => mode = DsMode::NoCloud,
                Some("ec2") => mode = DsMode::Ec2,
                Some(other) => {
                    return usage_error(&format!(
                        "--datasource must be auto, nocloud or ec2 (got '{other}')"
                    ))
                }
                None => return usage_error("--datasource requires a value"),
            },
            "--state-dir" => match args.next() {
                Some(v) => state_dir = v,
                None => return usage_error("--state-dir requires a directory"),
            },
            "--grow" => match args.next() {
                Some(v) => grow = Some(v),
                None => return usage_error("--grow requires a mountpoint or partition device"),
            },
            "--dry-run" => dry_run = true,
            "--force" => force = true,
            "--version" | "-V" => {
                println!("tinycloudinit {VERSION}");
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            other => return usage_error(&format!("unknown argument: {other}")),
        }
    }
    if let Some(target) = grow {
        return match growpart::standalone(&target, dry_run) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("tinycloudinit: error: {e}");
                ExitCode::FAILURE
            }
        };
    }
    match run(seed_dir.as_deref(), &state_dir, mode, dry_run, force) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tinycloudinit: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage_error(msg: &str) -> ExitCode {
    eprintln!("tinycloudinit: {msg}");
    print_help();
    ExitCode::from(2)
}

fn print_help() {
    println!(
        "tinycloudinit {VERSION} — tiny cloud-init (NoCloud, EC2) for small images

USAGE:
    tinycloudinit [OPTIONS]

OPTIONS:
    --seed <DIR>        Use DIR as the seed (must contain meta-data/user-data)
    --datasource <DS>   auto (default), nocloud, or ec2
                        (auto and nocloud follow the kernel command line's
                        ds=nocloud;s=<url>;i=<instance-id>;h=<hostname>)
    --grow <TARGET>     Just grow the partition backing TARGET (a mountpoint
                        like / or a partition device) and resize its
                        filesystem, then exit
    --state-dir <DIR>   State directory (default {STATE_DIR})
    --dry-run           Show what would be done without changing anything
    --force             Run even if this instance-id was already initialized
    -V, --version       Print version
    -h, --help          Print this help"
    );
}

fn run(
    seed_dir: Option<&str>,
    state_dir: &str,
    mode: DsMode,
    dry_run: bool,
    force: bool,
) -> Result<(), String> {
    let by_hand = force || dry_run || seed_dir.is_some();
    if !by_hand && Path::new(DISABLED).exists() {
        println!("tinycloudinit: {DISABLED} exists; nothing to do");
        return Ok(());
    }
    let marker = Path::new(state_dir).join("instance-id");
    let initialized = |id: &str| {
        let done = !force
            && !dry_run
            && fs::read_to_string(&marker).is_ok_and(|previous| previous.trim() == id);
        if done {
            println!("tinycloudinit: instance '{id}' already initialized; nothing to do");
        }
        done
    };
    let cmdline = cmdline::read().filter(|_| mode != DsMode::Ec2 && seed_dir.is_none());
    // An instance that the command line names needs no seed to be recognized,
    // so a later boot does not depend on the seed's server.
    if let Some(id) = cmdline.as_ref().and_then(|ds| ds.instance_id.as_deref()) {
        if initialized(id) {
            return Ok(());
        }
    }
    let seed = match datasource::find(seed_dir, state_dir, mode, cmdline.as_ref())? {
        Some(s) => s,
        None => {
            println!("tinycloudinit: no datasource found; nothing to do");
            return Ok(());
        }
    };
    println!("tinycloudinit: datasource: {}", seed.source);

    let mut meta: config::MetaData = if seed.meta_data.trim().is_empty() {
        Default::default()
    } else {
        match serde_yaml::from_str(&seed.meta_data) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("tinycloudinit: warning: meta-data not parseable ({e}); ignoring");
                Default::default()
            }
        }
    };
    meta.instance_id = seed.instance_id.clone().or(meta.instance_id);
    meta.local_hostname = seed.local_hostname.clone().or(meta.local_hostname);
    let instance_id = meta
        .instance_id
        .clone()
        .unwrap_or_else(|| "nocloud".to_string());
    if initialized(&instance_id) {
        return Ok(());
    }

    let ctx = Ctx {
        dry_run,
        state_dir: PathBuf::from(state_dir),
    };
    apply::apply(&seed, &meta, &ctx)?;

    if !dry_run {
        fs::create_dir_all(state_dir).map_err(|e| format!("mkdir {state_dir}: {e}"))?;
        fs::write(&marker, format!("{instance_id}\n"))
            .map_err(|e| format!("write {}: {e}", marker.display()))?;
    }
    println!("tinycloudinit {VERSION}: instance '{instance_id}' initialized");
    Ok(())
}
