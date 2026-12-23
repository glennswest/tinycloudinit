mod accounts;
mod apply;
mod cmdline;
mod config;
mod datasource;
#[cfg(target_os = "linux")]
mod dhcpv6;
mod ec2;
mod growpart;
mod http;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod links;
#[cfg(target_os = "linux")]
mod netlink;
mod network;
mod sshd;

use datasource::DsMode;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const STATE_DIR: &str = "/var/lib/tinycloudinit";
/// Its presence turns this program off at boot.
const DISABLED: &str = "/etc/tinycloudinit.disabled";
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Exit status of `--network`: the init configures the network its own way.
const NO_NETWORK_CONFIG: u8 = 3;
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
    // Started by the network step for a card with DHCPv6, and stays.
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some(dhcpv6::ARGUMENT) {
        return dhcpv6::keep(&std::env::args().skip(2).collect::<Vec<_>>());
    }
    let mut seed_dir: Option<String> = None;
    let mut state_dir = STATE_DIR.to_string();
    let mut dry_run = false;
    let mut force = false;
    let mut mode = DsMode::Auto;
    let mut grow: Option<String> = None;
    let mut network_only = false;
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
            "--network" => network_only = true,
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
    if network_only {
        return match network_stage(&state_dir, mode, dry_run) {
            true => ExitCode::SUCCESS,
            false => ExitCode::from(NO_NETWORK_CONFIG),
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
    --network           Just apply the network-config of a seed that is here
                        without a network, or that was kept from an earlier
                        boot, then exit: 0 if there is one, 3 if not
    --state-dir <DIR>   State directory (default {STATE_DIR})
    --dry-run           Show what would be done without changing anything
    --force             Run even if this instance-id was already initialized
    -V, --version       Print version
    -h, --help          Print this help"
    );
}

fn parse_meta(text: &str) -> config::MetaData {
    if text.trim().is_empty() {
        return Default::default();
    }
    serde_yaml::from_str(text).unwrap_or_else(|e| {
        eprintln!("tinycloudinit: warning: meta-data not parseable ({e}); ignoring");
        Default::default()
    })
}

/// The seed's meta-data, with what the kernel command line overrides.
fn meta_of(seed: &datasource::Seed) -> (config::MetaData, String) {
    let mut meta = parse_meta(&seed.meta_data);
    meta.instance_id = seed.instance_id.clone().or(meta.instance_id);
    meta.local_hostname = seed.local_hostname.clone().or(meta.local_hostname);
    let id = meta.instance_id.clone();
    (meta, id.unwrap_or_else(|| "nocloud".to_string()))
}

fn applied_instance(state_dir: &str) -> Option<String> {
    let id = fs::read_to_string(Path::new(state_dir).join("instance-id")).ok()?;
    Some(id.trim().to_string())
}

/// Whether the configuration kept in the state directory can be used before
/// the seed is there: not if the command line names another instance, because
/// this disk may be a copy, and the address the original's.
fn kept_network_is_ours(state_dir: &str, cmdline: Option<&cmdline::CmdlineDs>) -> bool {
    let applied = applied_instance(state_dir);
    let named = cmdline.and_then(|ds| ds.instance_id.clone());
    applied.is_some() && (named.is_none() || named == applied)
}

/// `--network`: what can be configured before there is a network.
fn network_stage(state_dir: &str, mode: DsMode, dry_run: bool) -> bool {
    if !dry_run && Path::new(DISABLED).exists() {
        return false;
    }
    let state = Path::new(state_dir);
    let cmdline = cmdline::read().filter(|_| mode != DsMode::Ec2);
    let remote = cmdline.as_ref().is_some_and(datasource::is_remote);
    if mode != DsMode::Ec2 && !remote {
        match datasource::find_local(state_dir, cmdline.as_ref()) {
            Ok(Some(seed)) => {
                println!("tinycloudinit: network: seed: {}", seed.source);
                let same = applied_instance(state_dir) == Some(meta_of(&seed).1);
                return network::from_seed(seed.network_config.as_deref(), same, state, dry_run);
            }
            Ok(None) => {}
            Err(e) => eprintln!("tinycloudinit: network: {e}"),
        }
    }
    kept_network_is_ours(state_dir, cmdline.as_ref()) && network::from_state(state, dry_run)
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
    let state = Path::new(state_dir);
    let initialized = |id: &str| {
        let done = !force && !dry_run && applied_instance(state_dir).as_deref() == Some(id);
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
            network::from_state(state, dry_run);
            return Ok(());
        }
    }
    // The way to the seed's server can need the network that it gave before.
    let ours = !by_hand && kept_network_is_ours(state_dir, cmdline.as_ref());
    if ours && cmdline.as_ref().is_some_and(datasource::is_remote) {
        network::from_state(state, dry_run);
    }
    let found = datasource::find(seed_dir, state_dir, mode, cmdline.as_ref());
    if ours && !matches!(found, Ok(Some(_))) {
        network::from_state(state, dry_run);
    }
    let seed = match found? {
        Some(s) => s,
        None => {
            println!("tinycloudinit: no datasource found; nothing to do");
            return Ok(());
        }
    };
    println!("tinycloudinit: datasource: {}", seed.source);

    let (meta, instance_id) = meta_of(&seed);
    let same = applied_instance(state_dir).as_deref() == Some(&instance_id);
    network::from_seed(seed.network_config.as_deref(), same, state, dry_run);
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
        let marker = state.join("instance-id");
        fs::write(&marker, format!("{instance_id}\n"))
            .map_err(|e| format!("write {}: {e}", marker.display()))?;
    }
    println!("tinycloudinit {VERSION}: instance '{instance_id}' initialized");
    Ok(())
}
