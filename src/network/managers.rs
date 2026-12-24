//! `network-config` under systemd: written as the files of the network manager
//! that is enabled, NetworkManager or systemd-networkd, which then configures
//! the network. They are written once for a configuration, so that what an
//! administrator changes in them stays.

use super::linux::{fail, find_cards, rename};
use super::{glob_characters, parse, private_write, Config, Dhcp6, Interface};
use crate::links::Link;
use crate::netlink::Route;
use sha2::{Digest, Sha256};
use std::fmt::Display;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Manager {
    NetworkManager,
    Networkd,
}
use Manager::{NetworkManager, Networkd};

const CONNECTIONS: &str = "/etc/NetworkManager/system-connections";
const UNITS: &str = "/etc/systemd/network";
/// The names that cloud-init gives its files, so that this replaces them.
const CONNECTION_PREFIX: &str = "cloud-init-";
const UNIT_PREFIX: &str = "10-cloud-init-";

fn systemctl(verb: &str, unit: &str) -> bool {
    let run = Command::new("systemctl")
        .args([verb, "--quiet", unit])
        .status();
    run.is_ok_and(|status| status.success())
}

impl Manager {
    fn unit(self) -> &'static str {
        match self {
            NetworkManager => "NetworkManager.service",
            Networkd => "systemd-networkd.service",
        }
    }

    fn enabled() -> Option<Manager> {
        let mut managers = [NetworkManager, Networkd].into_iter();
        managers.find(|manager| systemctl("is-enabled", manager.unit()))
    }
}

// ---- the files -----------------------------------------------------------

#[derive(Debug, PartialEq)]
struct File {
    path: PathBuf,
    text: String,
    mode: u32,
}

/// An ini file, as both managers read it.
#[derive(Default)]
struct Ini(String);

impl Ini {
    fn section(&mut self, name: &str) {
        if !self.0.is_empty() {
            self.0.push('\n');
        }
        self.0.push_str(&format!("[{name}]\n"));
    }

    /// A value from the seed is one line, whatever it contains.
    fn set(&mut self, key: &str, value: impl Display) {
        let value = value.to_string().replace(char::is_control, " ");
        self.0.push_str(&format!("{key}={value}\n"));
    }

    fn set_if(&mut self, key: &str, value: Option<impl Display>) {
        if let Some(value) = value {
            self.set(key, value);
        }
    }
}

fn file_name(id: &str) -> String {
    id.replace(|c: char| c == '/' || c.is_control(), "-")
}

/// The same for the same interface each time, so that others can refer to it.
fn uuid(id: &str) -> String {
    let mut bytes = [0u8; 16];
    let digest = Sha256::digest(format!("tinycloudinit network-config {id}"));
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let parts = [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ];
    parts.join("-")
}

fn joined<T: Display>(items: &[T], separator: &str) -> Option<String> {
    let items: Vec<String> = items.iter().map(T::to_string).collect();
    (!items.is_empty()).then(|| items.join(separator))
}

fn contains((network, length): (IpAddr, u8), ip: IpAddr) -> bool {
    network.is_ipv4() == ip.is_ipv4()
        && super::masked((network, length)) == super::masked((ip, length))
}

/// The bond or bridge that an interface is in.
fn master<'a>(id: &str, all: &'a [Interface]) -> Option<(&'a Interface, &'a Link)> {
    all.iter()
        .filter_map(|each| Some((each, each.link.as_ref()?)))
        .find(|(_, link)| link.members.iter().any(|member| member == id))
}

/// The interface name that a manager will see.
fn system_name(interface: &Interface) -> Option<&str> {
    let plain = interface.name.as_deref().filter(|n| !glob_characters(n));
    interface.rename.as_deref().or(plain)
}

/// How many VLANs an interface is on top of, itself included.
fn vlan_depth(id: &str, all: &[Interface]) -> usize {
    let mut depth = 0;
    let mut id = id;
    // One that is on itself has no end.
    while depth <= all.len() {
        let interface = all.iter().find(|each| each.id == id);
        let link = interface.and_then(|each| each.link.as_ref());
        let Some(parent) = link.and_then(|link| link.parent.as_deref()) else {
            break;
        };
        depth += 1;
        id = parent;
    }
    depth
}

/// Give every interface what the configuration says for all, and an entry to
/// those that it only mentions. Returns what cannot be said to a manager.
fn complete(config: &mut Config) -> Vec<String> {
    let mut problems = Vec::new();
    let mentioned: Vec<String> = config
        .interfaces
        .iter()
        .filter_map(|interface| interface.link.as_ref())
        .flat_map(|link| link.needs().cloned().collect::<Vec<_>>())
        .collect();
    for id in mentioned {
        if !config.interfaces.iter().any(|each| each.id == id) {
            let mut interface = Interface::new(id.clone());
            interface.name = Some(id);
            config.interfaces.push(interface);
        }
    }
    // NetworkManager, once it runs, does not make a VLAN whose file it reads
    // before that of the interface below it.
    let depths: Vec<(String, usize)> = config
        .interfaces
        .iter()
        .map(|each| (each.id.clone(), vlan_depth(&each.id, &config.interfaces)))
        .collect();
    config.interfaces.sort_by_key(|each| {
        let found = depths.iter().find(|(id, _)| *id == each.id);
        found.map_or(0, |(_, depth)| *depth)
    });
    for route in std::mem::take(&mut config.routes) {
        let near = config.interfaces.iter_mut().find(|interface| {
            let mut networks = interface.addresses.iter();
            route
                .via
                .is_some_and(|via| networks.any(|network| contains(*network, via)))
        });
        match near {
            Some(interface) => interface.routes.push(route),
            None => problems.push(format!(
                "the route to {}/{}, whose gateway is in no interface's network,",
                route.to.0, route.to.1
            )),
        }
    }
    let common = std::mem::take(&mut config.dns);
    let mut told = common.servers.is_empty() && common.search.is_empty();
    for interface in &mut config.interfaces {
        if interface.dhcp4 || interface.dhcp6 != Dhcp6::No || !interface.addresses.is_empty() {
            interface.dns.add(&common);
            told = true;
        }
    }
    if !told {
        problems.push("a name server without an interface that has an address".into());
    }
    problems
}

fn render(manager: Manager, config: &mut Config) -> (Vec<File>, Vec<String>) {
    let mut problems = complete(config);
    let all = &config.interfaces;
    let mut files: Vec<File> = all.iter().filter_map(link_file).collect();
    for interface in all {
        match manager {
            NetworkManager => files.push(connection(interface, all, &mut problems)),
            Networkd => {
                files.extend(netdev(interface));
                files.push(network(interface, all));
            }
        }
    }
    (files, problems)
}

fn unit(interface: &Interface, suffix: &str, text: Ini) -> File {
    let name = format!("{UNIT_PREFIX}{}.{suffix}", file_name(&interface.id));
    File {
        path: Path::new(UNITS).join(name),
        text: text.0,
        mode: 0o644,
    }
}

/// udev names the card at each later boot. It is the only name it gives: the
/// first `.link` file that fits a card is the one that counts.
fn link_file(interface: &Interface) -> Option<File> {
    let (mac, name) = (interface.mac.as_ref()?, interface.rename.as_ref()?);
    let mut ini = Ini::default();
    ini.section("Match");
    ini.set("PermanentMACAddress", mac);
    ini.section("Link");
    ini.set("Name", name);
    ini.set("AlternativeNamesPolicy", "database onboard slot path");
    Some(unit(interface, "link", ini))
}

// ---- NetworkManager ------------------------------------------------------

fn connection(interface: &Interface, all: &[Interface], problems: &mut Vec<String>) -> File {
    let id = &interface.id;
    let mut ini = Ini::default();
    ini.section("connection");
    ini.set("id", format!("cloud-init {id}"));
    ini.set("uuid", uuid(id));
    ini.set(
        "type",
        interface.link.as_ref().map_or("ethernet", |l| l.kind),
    );
    // Before a profile that the image has for the same card.
    ini.set("autoconnect-priority", 120);
    let master = master(id, all);
    if let Some((master, link)) = master {
        ini.set("master", uuid(&master.id));
        ini.set("slave-type", link.kind);
    }
    let name = system_name(interface);
    let card = interface.link.is_none();
    if !card || interface.mac.is_none() {
        ini.set_if("interface-name", name);
    }
    if card && interface.mac.is_none() && name.is_none() {
        // One profile for all the cards that it fits.
        ini.set("multi-connect", 3);
    }
    let pattern = interface.name.as_deref().filter(|_| name.is_none());
    if card && (pattern.is_some() || interface.driver.is_some()) {
        ini.section("match");
        ini.set_if("interface-name", pattern.map(|p| format!("{p};")));
        ini.set_if("driver", interface.driver.as_ref().map(|d| format!("{d};")));
    }
    ini.section("ethernet");
    ini.set_if("mac-address", interface.mac.as_ref());
    ini.set_if("cloned-mac-address", interface.new_mac.as_ref());
    ini.set_if("mtu", interface.mtu);
    if let Some(link) = &interface.link {
        ini.section(link.kind);
        ini.set_if("id", link.vlan_id);
        ini.set_if("parent", link.parent.as_deref().map(uuid));
        if link.kind == "bridge" && !link.settings.iter().any(|s| s.name == "stp") {
            // Its default is on, the kernel's is off.
            ini.set("stp", false);
        }
        for setting in &link.settings {
            ini.set(setting.nm.0, &setting.nm.1);
        }
        if let Some(primary) = &link.primary {
            let found = all.iter().find(|each| each.id == *primary);
            match found.and_then(system_name) {
                Some(name) => ini.set("primary", name),
                None => problems.push(format!("the primary {primary} of {id}, which has no name,")),
            }
        }
    }
    match master {
        Some((_, link)) => {
            let ports = link.ports.iter().filter(|(member, _)| member == id);
            for (i, (_, setting)) in ports.enumerate() {
                if i == 0 {
                    ini.section("bridge-port");
                }
                ini.set(setting.nm.0, &setting.nm.1);
            }
        }
        None => {
            family(&mut ini, interface, true, problems);
            family(&mut ini, interface, false, problems);
        }
    }
    File {
        path: Path::new(CONNECTIONS)
            .join(format!("{CONNECTION_PREFIX}{}.nmconnection", file_name(id))),
        text: ini.0,
        mode: 0o600,
    }
}

/// The section `ipv4` or `ipv6`.
fn family(ini: &mut Ini, interface: &Interface, v4: bool, problems: &mut Vec<String>) {
    let addresses: Vec<_> = interface
        .addresses
        .iter()
        .filter(|a| a.0.is_ipv4() == v4)
        .collect();
    let mut routes: Vec<&Route> = interface
        .routes
        .iter()
        .filter(|r| r.to.0.is_ipv4() == v4)
        .collect();
    let servers: Vec<_> = interface
        .dns
        .servers
        .iter()
        .filter(|server| server.is_ipv4() == v4)
        .collect();
    let asks = if v4 {
        interface.dhcp4
    } else {
        interface.dhcp6 != Dhcp6::No
    };
    let method = match (asks, addresses.is_empty()) {
        (true, _) => "auto",
        (false, false) => "manual",
        // As without a manager: what the routers say.
        (false, true) if !v4 => "auto",
        (false, true) => "disabled",
    };
    ini.section(if v4 { "ipv4" } else { "ipv6" });
    ini.set("method", method);
    if method == "disabled" {
        if !routes.is_empty() || !servers.is_empty() {
            let id = &interface.id;
            problems.push(format!(
                "an IPv4 route or name server of {id}, which has no IPv4 address,"
            ));
        }
        return;
    }
    for (i, (ip, length)) in addresses.iter().enumerate() {
        ini.set(&format!("address{}", i + 1), format!("{ip}/{length}"));
    }
    let plain = |r: &&Route| r.to.1 == 0 && r.metric.is_none() && !r.on_link;
    let gateway = routes.iter().position(plain).filter(|_| method == "manual");
    if let Some(gateway) = gateway {
        ini.set_if("gateway", routes.remove(gateway).via);
    }
    for (i, route) in routes.iter().enumerate() {
        let mut text = format!("{}/{}", route.to.0, route.to.1);
        match (route.via, route.metric) {
            (Some(via), _) => text.push_str(&format!(",{via}")),
            (None, Some(_)) => text.push_str(if v4 { ",0.0.0.0" } else { ",::" }),
            (None, None) => {}
        }
        if let Some(metric) = route.metric {
            text.push_str(&format!(",{metric}"));
        }
        ini.set(&format!("route{}", i + 1), text);
        if route.on_link {
            ini.set(&format!("route{}_options", i + 1), "onlink=true");
        }
    }
    ini.set_if("dns", joined(&servers, ";").map(|s| s + ";"));
    // The domains hold for both; one section says them.
    if v4 || (interface.addresses.iter().all(|a| !a.0.is_ipv4()) && !interface.dhcp4) {
        ini.set_if(
            "dns-search",
            joined(&interface.dns.search, ";").map(|s| s + ";"),
        );
    }
    let use_dns = if v4 {
        interface.dhcp_dns
    } else {
        interface.dhcp6_dns
    };
    if asks && !use_dns {
        ini.set("ignore-auto-dns", true);
    }
}

// ---- systemd-networkd ----------------------------------------------------

/// The file that makes a bond, bridge or VLAN.
fn netdev(interface: &Interface) -> Option<File> {
    let link = interface.link.as_ref()?;
    let mut ini = Ini::default();
    ini.section("NetDev");
    ini.set("Name", &interface.id);
    ini.set("Kind", link.kind);
    ini.set_if("MACAddress", interface.new_mac.as_ref());
    ini.section(match link.kind {
        "bond" => "Bond",
        "bridge" => "Bridge",
        _ => "VLAN",
    });
    ini.set_if("Id", link.vlan_id);
    for setting in &link.settings {
        ini.set(setting.networkd.0, &setting.networkd.1);
    }
    Some(unit(interface, "netdev", ini))
}

fn network(interface: &Interface, all: &[Interface]) -> File {
    let id = &interface.id;
    let mut ini = Ini::default();
    ini.section("Match");
    if interface.link.is_some() {
        ini.set("Name", id);
    } else {
        ini.set_if("PermanentMACAddress", interface.mac.as_ref());
        if interface.mac.is_none() {
            ini.set_if(
                "Name",
                interface.rename.as_ref().or(interface.name.as_ref()),
            );
        }
        ini.set_if("Driver", interface.driver.as_ref());
        // Not what is made on a card, with its MAC address.
        ini.set("Kind", "!*");
        ini.set("Type", "ether");
    }
    ini.section("Link");
    if interface.link.is_none() {
        ini.set_if("MACAddress", interface.new_mac.as_ref());
    }
    ini.set_if("MTUBytes", interface.mtu);

    ini.section("Network");
    let vlans = all.iter().filter(|each| {
        let parent = each.link.as_ref().and_then(|link| link.parent.as_ref());
        parent == Some(id)
    });
    for vlan in vlans {
        ini.set("VLAN", &vlan.id);
    }
    if let Some((master, link)) = master(id, all) {
        let bond = link.kind == "bond";
        ini.set(if bond { "Bond" } else { "Bridge" }, &master.id);
        if link.primary.as_ref() == Some(id) {
            ini.set("PrimarySlave", true);
        }
        ini.set("LinkLocalAddressing", "no");
        let ports = link.ports.iter().filter(|(member, _)| member == id);
        for (i, (_, setting)) in ports.enumerate() {
            if i == 0 {
                ini.section("Bridge");
            }
            ini.set(setting.networkd.0, &setting.networkd.1);
        }
        return unit(interface, "network", ini);
    }
    let dhcp = match (interface.dhcp4, interface.dhcp6) {
        (true, Dhcp6::No) => "ipv4",
        (true, _) => "yes",
        (false, Dhcp6::No) => "no",
        (false, _) => "ipv6",
    };
    ini.set("DHCP", dhcp);
    for (ip, length) in &interface.addresses {
        ini.set("Address", format!("{ip}/{length}"));
    }
    for server in &interface.dns.servers {
        ini.set("DNS", server);
    }
    ini.set_if("Domains", joined(&interface.dns.search, " "));
    for route in &interface.routes {
        ini.section("Route");
        ini.set("Destination", format!("{}/{}", route.to.0, route.to.1));
        ini.set_if("Gateway", route.via);
        ini.set_if("Metric", route.metric);
        if route.on_link {
            ini.set("GatewayOnLink", true);
        }
    }
    if interface.dhcp4 && !interface.dhcp_dns {
        ini.section("DHCPv4");
        ini.set("UseDNS", false);
    }
    if interface.dhcp6 != Dhcp6::No {
        ini.section("DHCPv6");
        // It asks even where no router says that there is a server.
        ini.set(
            "WithoutRA",
            match interface.dhcp6 {
                Dhcp6::Stateless => "information-request",
                _ => "solicit",
            },
        );
        if !interface.dhcp6_dns {
            ini.set("UseDNS", false);
        }
    }
    unit(interface, "network", ini)
}

// ---- handing them over ---------------------------------------------------

/// What the files on this system were written from.
fn marker(state_dir: &Path) -> PathBuf {
    state_dir.join("network-written")
}

fn remove_files() {
    for (directory, prefix) in [(CONNECTIONS, CONNECTION_PREFIX), (UNITS, UNIT_PREFIX)] {
        for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with(prefix) {
                if let Err(e) = fs::remove_file(entry.path()) {
                    fail(&entry.path().display().to_string(), e);
                }
            }
        }
    }
}

/// Take back the files of an earlier instance.
pub fn withdraw(state_dir: &Path) {
    if fs::remove_file(marker(state_dir)).is_ok() {
        remove_files();
    }
}

fn write(file: &File) -> io::Result<()> {
    if let Some(directory) = file.path.parent() {
        fs::create_dir_all(directory)?;
    }
    fs::remove_file(&file.path).ok();
    private_write(&file.path, &file.text)?;
    fs::set_permissions(&file.path, fs::Permissions::from_mode(file.mode))
}

/// Configure the network by way of the manager. Returns whether there is a
/// configuration and somebody to take it.
pub fn hand_over(text: &str, state_dir: &Path, dry_run: bool) -> bool {
    let Some(manager) = Manager::enabled() else {
        eprintln!(
            "tinycloudinit: network-config: neither NetworkManager nor systemd-networkd is enabled; not applied"
        );
        return false;
    };
    let mut config = match parse(text) {
        Ok(Some(config)) => config,
        Ok(None) => {
            if !dry_run {
                withdraw(state_dir);
            }
            println!("tinycloudinit: network-config: disabled");
            return true;
        }
        Err(e) => {
            eprintln!("tinycloudinit: {e}");
            return false;
        }
    };
    let running = systemctl("is-active", manager.unit());
    let state = format!("{manager:?}\n{text}");
    let written = fs::read_to_string(marker(state_dir)).is_ok_and(|old| old == state);
    // A manager has the cards in use; without one, udev may not have named
    // them yet, as at the first boot.
    if !running && !dry_run {
        let mut cards = find_cards(&config, |interface| interface.rename.is_some());
        rename(&mut cards);
    }
    if written && !dry_run {
        return true;
    }
    let mut left_out = std::mem::take(&mut config.left_out);
    let (files, problems) = render(manager, &mut config);
    left_out.extend(problems);
    for each in left_out {
        eprintln!("tinycloudinit: network-config: {each} is not configured by this program");
    }
    if dry_run {
        for file in files {
            println!(
                "DRY: would write {} ({:o}):\n{}",
                file.path.display(),
                file.mode,
                file.text
            );
        }
        return true;
    }
    remove_files();
    let one_by_one = running && manager == NetworkManager;
    if one_by_one {
        run("nmcli", &["connection", "reload"]);
    }
    let mut complete = true;
    for file in &files {
        match write(file) {
            Ok(()) => {
                let path = file.path.display().to_string();
                println!("tinycloudinit: network: {path} written");
                if one_by_one && file.path.starts_with(CONNECTIONS) {
                    run("nmcli", &["connection", "load", &path]);
                }
            }
            Err(e) => {
                fail(&file.path.display().to_string(), e);
                complete = false;
            }
        }
    }
    if complete {
        let kept =
            fs::create_dir_all(state_dir).and_then(|()| private_write(&marker(state_dir), &state));
        if let Err(e) = kept {
            fail(&marker(state_dir).display().to_string(), e);
        }
    }
    if running {
        if config.interfaces.iter().any(|i| i.rename.is_some()) {
            println!("tinycloudinit: network: new names of cards are for the next boot");
        }
        activate(manager, &config.interfaces);
    }
    true
}

fn run(program: &str, arguments: &[&str]) {
    let what = format!("{program} {}", arguments.join(" "));
    match Command::new(program).args(arguments).output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => fail(&what, String::from_utf8_lossy(&output.stderr).trim()),
        Err(e) => fail(&what, e),
    }
}

/// Have a manager that is running use the files.
fn activate(manager: Manager, interfaces: &[Interface]) {
    match manager {
        Networkd => run("networkctl", &["reload"]),
        NetworkManager => {
            // Cards first: one in a bond brings the bond up, which a VLAN needs.
            // Bonds and bridges themselves would lose their members again.
            let empty = |link: &Link| link.members.is_empty();
            let up = interfaces
                .iter()
                .filter(|i| i.link.as_ref().is_none_or(empty));
            let (cards, links): (Vec<_>, Vec<_>) = up.partition(|i| i.link.is_none());
            for interface in cards.into_iter().chain(links) {
                let uuid = uuid(&interface.id);
                run(
                    "nmcli",
                    &["--wait", "30", "connection", "up", "uuid", &uuid],
                );
            }
        }
    }
    println!(
        "tinycloudinit: network: {} has the configuration",
        manager.unit()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = "version: 2
ethernets:
  lan:
    match: {macaddress: 52:54:00:12:34:56}
    set-name: lan0
    mtu: 1400
    addresses: [10.0.2.20/24, 'fd00::20/64']
    gateway4: 10.0.2.2
    routes: [{to: 10.5.0.0/16, via: 10.0.2.9, metric: 7, on-link: true}]
    nameservers: {addresses: [10.0.2.3, 'fd00::3'], search: [a.example]}
  port:
    match: {name: 'en*', driver: virtio_net}
  eth9:
    dhcp4: true
    dhcp4-overrides: {use-dns: false}
bonds:
  bond0:
    interfaces: [port, eth8]
    parameters: {mode: active-backup, mii-monitor-interval: 100, primary: eth8}
bridges:
  br0:
    interfaces: [bond0]
    parameters: {stp: false, forward-delay: 4, path-cost: {bond0: 50}}
vlans:
  br0.5: {id: 5, link: br0, dhcp6: true}
";

    fn rendered(manager: Manager, text: &str) -> (Vec<File>, Vec<String>) {
        render(manager, &mut parse(text).unwrap().unwrap())
    }

    /// The file's lines, without the one with the UUID.
    fn text(files: &[File], name: &str) -> String {
        let file = files.iter().find(|file| file.path.ends_with(name));
        let file = file.unwrap_or_else(|| panic!("{name}: {files:?}"));
        let lines = file
            .text
            .lines()
            .filter(|l| !l.starts_with("uuid=") && !l.is_empty());
        lines.collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn network_manager() {
        let (files, problems) = rendered(NetworkManager, SEED);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(files.len(), 1 + 7);
        assert_eq!(
            text(&files, "cloud-init-lan.nmconnection"),
            "[connection]\nid=cloud-init lan\ntype=ethernet\nautoconnect-priority=120\n\
             [ethernet]\nmac-address=52:54:00:12:34:56\nmtu=1400\n\
             [ipv4]\nmethod=manual\naddress1=10.0.2.20/24\ngateway=10.0.2.2\n\
             route1=10.5.0.0/16,10.0.2.9,7\nroute1_options=onlink=true\n\
             dns=10.0.2.3;\ndns-search=a.example;\n\
             [ipv6]\nmethod=manual\naddress1=fd00::20/64\ndns=fd00::3;"
        );
        let port = text(&files, "cloud-init-port.nmconnection");
        let master = format!("master={}\nslave-type=bond\n", uuid("bond0"));
        assert!(port.contains(&master), "{port}");
        assert!(port.contains("multi-connect=3\n[match]\ninterface-name=en*;\ndriver=virtio_net;"));
        assert!(!port.contains("[ipv4]"), "{port}");
        let bond = text(&files, "cloud-init-bond0.nmconnection");
        assert!(
            bond.contains("interface-name=bond0\n[ethernet]\n[bond]\nmode=active-backup\nmiimon=100\nprimary=eth8\n[bridge-port]\npath-cost=50"),
            "{bond}"
        );
        let bridge = text(&files, "cloud-init-br0.nmconnection");
        assert!(
            bridge.contains("[bridge]\nstp=false\nforward-delay=4\n"),
            "{bridge}"
        );
        assert!(
            bridge.ends_with("[ipv4]\nmethod=disabled\n[ipv6]\nmethod=auto"),
            "{bridge}"
        );
        let vlan = text(&files, "cloud-init-br0.5.nmconnection");
        assert!(
            vlan.contains(&format!("[vlan]\nid=5\nparent={}", uuid("br0"))),
            "{vlan}"
        );
        let dhcp = text(&files, "cloud-init-eth9.nmconnection");
        assert!(
            dhcp.contains("[ipv4]\nmethod=auto\nignore-auto-dns=true\n"),
            "{dhcp}"
        );
        // One that only the bond mentions.
        assert!(text(&files, "cloud-init-eth8.nmconnection").contains("interface-name=eth8"));
        assert!(files.iter().skip(1).all(|file| file.mode == 0o600));
    }

    #[test]
    fn networkd() {
        let (files, problems) = rendered(Networkd, SEED);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(files.len(), 1 + 7 + 3);
        assert_eq!(
            text(&files, "10-cloud-init-lan.link"),
            "[Match]\nPermanentMACAddress=52:54:00:12:34:56\n[Link]\nName=lan0\n\
             AlternativeNamesPolicy=database onboard slot path"
        );
        assert_eq!(
            text(&files, "10-cloud-init-lan.network"),
            "[Match]\nPermanentMACAddress=52:54:00:12:34:56\nKind=!*\nType=ether\n\
             [Link]\nMTUBytes=1400\n[Network]\nDHCP=no\nAddress=10.0.2.20/24\n\
             Address=fd00::20/64\nDNS=10.0.2.3\nDNS=fd00::3\nDomains=a.example\n\
             [Route]\nDestination=0.0.0.0/0\nGateway=10.0.2.2\n\
             [Route]\nDestination=10.5.0.0/16\nGateway=10.0.2.9\nMetric=7\nGatewayOnLink=true"
        );
        assert_eq!(
            text(&files, "10-cloud-init-bond0.netdev"),
            "[NetDev]\nName=bond0\nKind=bond\n[Bond]\nMode=active-backup\nMIIMonitorSec=100ms"
        );
        assert_eq!(
            text(&files, "10-cloud-init-bond0.network"),
            "[Match]\nName=bond0\n[Link]\n[Network]\nBridge=br0\nLinkLocalAddressing=no\n\
             [Bridge]\nCost=50"
        );
        assert!(
            text(&files, "10-cloud-init-eth8.network").contains("Bond=bond0\nPrimarySlave=true")
        );
        assert!(text(&files, "10-cloud-init-br0.network").contains("VLAN=br0.5"));
        assert!(text(&files, "10-cloud-init-br0.netdev").ends_with("STP=0\nForwardDelaySec=4000ms"));
        let vlan = text(&files, "10-cloud-init-br0.5.network");
        assert!(
            vlan.ends_with("DHCP=ipv6\n[DHCPv6]\nWithoutRA=solicit"),
            "{vlan}"
        );
    }

    #[test]
    fn what_holds_for_all_interfaces() {
        let text_1 = "version: 1
config:
- {type: physical, name: a, subnets: [{type: static, address: 10.0.0.5/24}]}
- {type: physical, name: b, subnets: [{type: manual}]}
- {type: route, destination: 172.16.0.0/12, gateway: 10.0.0.8}
- {type: route, destination: 172.32.0.0/12, gateway: 10.1.0.8}
- {type: nameserver, address: 10.0.0.2}
- {type: bridge, name: br, bridge_interfaces: [b]}
";
        let (files, problems) = rendered(NetworkManager, text_1);
        let a = text(&files, "cloud-init-a.nmconnection");
        assert!(
            a.contains("route1=172.16.0.0/12,10.0.0.8\ndns=10.0.0.2;"),
            "{a}"
        );
        assert!(text(&files, "cloud-init-br.nmconnection").contains("stp=false"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("172.32.0.0/12"));
    }

    #[test]
    fn a_vlan_comes_after_what_it_is_on() {
        let text_3 = "version: 2
vlans:
  c: {id: 3, link: b}
  b: {id: 2, link: a}
  x: {id: 4, link: y}
  y: {id: 5, link: x}
ethernets: {a: {dhcp4: true}}
";
        let (files, _) = rendered(NetworkManager, text_3);
        let at = |name: &str| files.iter().position(|f| f.path.ends_with(name)).unwrap();
        let [a, b, c] = ["a", "b", "c"].map(|id| at(&format!("cloud-init-{id}.nmconnection")));
        assert!(a < b && b < c, "{a} {b} {c}");
    }

    #[test]
    fn a_seed_cannot_add_lines() {
        let text_2 = "version: 2
ethernets:
  a/b: {match: {name: \"x\\n[evil]\"}, dhcp4: true}
";
        for manager in [NetworkManager, Networkd] {
            let (files, _) = rendered(manager, text_2);
            assert!(!files[0].path.to_string_lossy().contains("a/b"));
            assert!(!files[0].text.contains("\n[evil]"), "{}", files[0].text);
        }
    }

    #[test]
    fn uuids() {
        assert_eq!(uuid("a"), uuid("a"));
        assert_ne!(uuid("a"), uuid("b"));
        assert_eq!(uuid("a").len(), 36);
    }
}
