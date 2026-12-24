//! `network-config` of a seed, version 1 and version 2 (netplan's form), for
//! systems without a network manager. The configuration is kept in the state
//! directory and applied once at each boot.
//!
//! Under systemd it is written for NetworkManager or systemd-networkd, which own
//! the interfaces there: `managers.rs`.

use crate::links::Link;
use serde_yaml::Value;
use std::net::IpAddr;
use std::path::Path;

#[cfg(target_os = "linux")]
use crate::netlink::Route;

#[cfg(not(target_os = "linux"))]
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub to: (IpAddr, u8),
    pub via: Option<IpAddr>,
    pub metric: Option<u32>,
    pub on_link: bool,
}

#[cfg(target_os = "linux")]
mod managers;

type Result<T> = std::result::Result<T, String>;

/// The configuration in effect since this boot.
const APPLIED: &str = "/run/tinycloudinit/network-config";

#[derive(Debug, Default, PartialEq)]
pub struct Config {
    interfaces: Vec<Interface>,
    /// Routes and name servers that name no interface (version 1).
    routes: Vec<Route>,
    dns: Dns,
    /// What the configuration asks for and this program does not do.
    left_out: Vec<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Dns {
    servers: Vec<IpAddr>,
    search: Vec<String>,
}

impl Dns {
    fn add(&mut self, other: &Dns) {
        for server in &other.servers {
            if !self.servers.contains(server) {
                self.servers.push(*server);
            }
        }
        for domain in &other.search {
            if !self.search.contains(domain) {
                self.search.push(domain.clone());
            }
        }
    }
}

impl Config {
    /// The name servers of every interface, for the one `resolv.conf`.
    fn all_dns(&self) -> Dns {
        let mut all = Dns::default();
        for interface in &self.interfaces {
            all.add(&interface.dns);
        }
        all.add(&self.dns);
        all
    }
}

#[derive(Debug, PartialEq)]
struct Interface {
    /// Its name in the configuration, by which bonds and others refer to it.
    id: String,
    /// It is made here: a bond, bridge or VLAN.
    link: Option<Link>,
    /// Every condition given has to hold. `name` can have `*` and `?`.
    name: Option<String>,
    mac: Option<String>,
    driver: Option<String>,
    rename: Option<String>,
    new_mac: Option<String>,
    mtu: Option<u32>,
    dhcp4: bool,
    /// Take the DNS servers of the DHCP answer too.
    dhcp_dns: bool,
    dhcp6: Dhcp6,
    dhcp6_dns: bool,
    addresses: Vec<(IpAddr, u8)>,
    routes: Vec<Route>,
    dns: Dns,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Dhcp6 {
    No,
    Addresses,
    /// The routers give the addresses, DHCPv6 the name servers.
    Stateless,
}

impl Interface {
    fn new(id: String) -> Interface {
        Interface {
            id,
            link: None,
            name: None,
            mac: None,
            driver: None,
            rename: None,
            new_mac: None,
            mtu: None,
            dhcp4: false,
            dhcp_dns: true,
            dhcp6: Dhcp6::No,
            dhcp6_dns: true,
            addresses: Vec::new(),
            routes: Vec::new(),
            dns: Dns::default(),
        }
    }

    fn what(&self) -> String {
        [&self.rename, &self.name, &self.mac, &self.driver]
            .into_iter()
            .flatten()
            .next()
            .cloned()
            .unwrap_or_default()
    }
}

// ---- reading -------------------------------------------------------------

/// None if the configuration says that the network is not to be configured.
pub fn parse(text: &str) -> Result<Option<Config>> {
    let value: Value =
        serde_yaml::from_str(text).map_err(|e| format!("network-config: invalid YAML: {e}"))?;
    let root = value.get("network").unwrap_or(&value);
    if text_of(root.get("config")).as_deref() == Some("disabled") {
        return Ok(None);
    }
    let config = match root.get("version").and_then(Value::as_u64) {
        Some(1) => version_1(root),
        Some(2) => version_2(root),
        _ => Err("it has no version 1 or 2".to_string()),
    };
    config.map(Some).map_err(|e| format!("network-config: {e}"))
}

pub fn text_of(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn flag(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" => true,
            "false" | "no" | "off" => false,
            _ => default,
        },
        _ => default,
    }
}

fn number(value: Option<&Value>) -> Result<Option<u32>> {
    text_of(value)
        .map(|s| s.parse().map_err(|_| format!("'{s}' is not a number")))
        .transpose()
}

/// A list, or one value that stands for a list of one.
fn list(value: Option<&Value>) -> Vec<&Value> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Sequence(items)) => items.iter().collect(),
        Some(one) => vec![one],
    }
}

pub fn texts(value: Option<&Value>) -> Vec<String> {
    list(value)
        .into_iter()
        .filter_map(|item| text_of(Some(item)))
        .flat_map(|s| s.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .collect()
}

fn ip(text: &str) -> Result<IpAddr> {
    text.parse()
        .map_err(|_| format!("'{text}' is not an IP address"))
}

fn full(ip: IpAddr) -> u8 {
    if ip.is_ipv4() {
        32
    } else {
        128
    }
}

/// A prefix length, or an IPv4 netmask.
fn prefix(text: &str) -> Result<u8> {
    if let Ok(n) = text.parse() {
        return Ok(n);
    }
    let bad = || format!("'{text}' is not a netmask");
    let mask = u32::from(text.parse::<std::net::Ipv4Addr>().map_err(|_| bad())?);
    if mask.leading_ones() + mask.trailing_zeros() < 32 {
        return Err(bad());
    }
    Ok(mask.leading_ones() as u8)
}

/// `address/prefix`, or an address with its mask beside it.
fn network(text: &str, mask: Option<String>, default: fn(IpAddr) -> u8) -> Result<(IpAddr, u8)> {
    let (address, own) = match text.split_once('/') {
        Some((address, own)) => (address, Some(own.to_string())),
        None => (text, None),
    };
    let address = ip(address)?;
    let length = match own.or(mask) {
        Some(mask) => prefix(&mask)?,
        None => default(address),
    };
    if length > full(address) {
        return Err(format!("'{text}' has a prefix that is too long"));
    }
    Ok((address, length))
}

fn default_route(via: IpAddr) -> Route {
    let any = match via {
        IpAddr::V4(_) => IpAddr::from([0u8; 4]),
        IpAddr::V6(_) => IpAddr::from([0u8; 16]),
    };
    Route {
        to: (any, 0),
        via: Some(via),
        metric: None,
        on_link: false,
    }
}

fn route(to: Option<String>, mask: Option<String>, via: Option<String>) -> Result<Route> {
    let via = via.map(|v| ip(&v)).transpose()?;
    match (to.as_deref(), via) {
        (None | Some("default"), Some(via)) => Ok(default_route(via)),
        (None | Some("default"), None) => Err("a default route needs a gateway".into()),
        (Some(to), via) => {
            let to = network(to, mask, full)?;
            if via.is_some_and(|via| via.is_ipv4() != to.0.is_ipv4()) {
                return Err("a route and its gateway are of different families".into());
            }
            Ok(Route {
                to: (masked(to), to.1),
                via,
                metric: None,
                on_link: false,
            })
        }
    }
}

/// The kernel refuses a destination with host bits.
fn masked((ip, length): (IpAddr, u8)) -> IpAddr {
    match ip {
        IpAddr::V4(ip) => {
            let mask = u32::MAX.checked_shl(32 - u32::from(length)).unwrap_or(0);
            IpAddr::V4((u32::from(ip) & mask).into())
        }
        IpAddr::V6(ip) => {
            let mask = u128::MAX.checked_shl(128 - u32::from(length)).unwrap_or(0);
            IpAddr::V6((u128::from(ip) & mask).into())
        }
    }
}

fn mac(text: Option<String>) -> Option<String> {
    text.map(|mac| mac.to_ascii_lowercase())
}

/// Version 1's name for a network or its gateway varies.
fn version_1_route(value: &Value) -> Result<Route> {
    let get = |key: &str| text_of(value.get(key));
    let mask = get("netmask").or_else(|| get("prefix"));
    let to = get("destination").or_else(|| get("network"));
    let mut route = route(to, mask, get("gateway"))?;
    route.metric = number(value.get("metric"))?;
    Ok(route)
}

fn version_1(root: &Value) -> Result<Config> {
    let mut config = Config::default();
    for item in list(root.get("config")) {
        let get = |key: &str| text_of(item.get(key));
        let kind = get("type").unwrap_or_default();
        let kind = match kind.as_str() {
            "physical" => None,
            "bond" => Some("bond"),
            "bridge" => Some("bridge"),
            "vlan" => Some("vlan"),
            "loopback" => continue,
            "nameserver" => {
                add_dns(&mut config.dns, item.get("address"), item.get("search"))?;
                continue;
            }
            "route" => {
                config.routes.push(version_1_route(item)?);
                continue;
            }
            other => {
                let name = get("name").unwrap_or_default();
                config.left_out.push(format!("{other} {name}"));
                continue;
            }
        };
        let name = get("name");
        let address = mac(get("mac_address"));
        let mut interface = Interface::new(name.clone().unwrap_or_default());
        if let Some(kind) = kind {
            let name = name.ok_or_else(|| format!("a {kind} has no name"))?;
            let link = Link::new(kind, &name, item, false, &mut config.left_out)?;
            interface.link = Some(link);
            interface.name = Some(name);
            interface.new_mac = address;
        } else if address.is_some() {
            interface.mac = address;
            interface.rename = name;
        } else {
            interface.name = Some(name.ok_or("a physical interface has no name")?);
        }
        interface.mtu = number(item.get("mtu"))?;
        for subnet in list(item.get("subnets")) {
            let get = |key: &str| text_of(subnet.get(key));
            match get("type").unwrap_or_default().as_str() {
                "dhcp" | "dhcp4" => interface.dhcp4 = true,
                "dhcp6" | "ipv6_dhcpv6-stateful" => interface.dhcp6 = Dhcp6::Addresses,
                "ipv6_dhcpv6-stateless" => interface.dhcp6 = Dhcp6::Stateless,
                "static" | "static6" => {
                    let address = get("address").ok_or("a static subnet has no address")?;
                    let mask = get("netmask").or_else(|| get("prefix"));
                    let default = |ip: IpAddr| if ip.is_ipv4() { 24 } else { 64 };
                    interface.addresses.push(network(&address, mask, default)?);
                }
                // The kernel does this by itself.
                "manual" | "ipv6_slaac" => {}
                other => config
                    .left_out
                    .push(format!("subnet type {other} of {}", interface.what())),
            }
            if let Some(gateway) = get("gateway") {
                interface.routes.push(default_route(ip(&gateway)?));
            }
            for route in list(subnet.get("routes")) {
                interface.routes.push(version_1_route(route)?);
            }
            add_dns(
                &mut interface.dns,
                subnet.get("dns_nameservers"),
                subnet.get("dns_search"),
            )?;
        }
        config.interfaces.push(interface);
    }
    Ok(config)
}

fn version_2(root: &Value) -> Result<Config> {
    let mut config = Config::default();
    for kind in ["wifis", "modems", "tunnels", "vrfs", "dummy-devices"] {
        if let Some(Value::Mapping(items)) = root.get(kind) {
            for name in items.keys() {
                let name = text_of(Some(name)).unwrap_or_default();
                config.left_out.push(format!("{kind} {name}"));
            }
        }
    }
    let mut items = Vec::new();
    for (key, kind) in [
        ("ethernets", None),
        ("bonds", Some("bond")),
        ("bridges", Some("bridge")),
        ("vlans", Some("vlan")),
    ] {
        if let Some(Value::Mapping(each)) = root.get(key) {
            items.extend(each.iter().map(|(id, item)| (kind, id, item)));
        }
    }
    for (kind, id, item) in items {
        let id = text_of(Some(id)).unwrap_or_default();
        let get = |key: &str| text_of(item.get(key));
        let mut interface = Interface::new(id.clone());
        if let Some(kind) = kind {
            let link = Link::new(kind, &id, item, true, &mut config.left_out)?;
            interface.link = Some(link);
        }
        match item
            .get("match")
            .filter(|m| kind.is_none() && m.is_mapping())
        {
            Some(rule) => {
                interface.name = text_of(rule.get("name"));
                interface.mac = mac(text_of(rule.get("macaddress")));
                interface.driver = text_of(rule.get("driver"));
                interface.rename = get("set-name");
            }
            None => interface.name = Some(id.clone()),
        }
        interface.new_mac = mac(get("macaddress"));
        interface.mtu = number(item.get("mtu"))?;
        interface.dhcp4 = flag(item.get("dhcp4"), false);
        let use_dns = |key: &str| flag(item.get(key).and_then(|o| o.get("use-dns")), true);
        interface.dhcp_dns = use_dns("dhcp4-overrides");
        interface.dhcp6_dns = use_dns("dhcp6-overrides");
        if flag(item.get("dhcp6"), false) {
            interface.dhcp6 = Dhcp6::Addresses;
        }
        for address in list(item.get("addresses")) {
            // netplan can give an address options: a map with the address as its key.
            let text = match address {
                Value::Mapping(map) => text_of(map.keys().next()),
                other => text_of(Some(other)),
            };
            let text = text.ok_or_else(|| format!("{id}: an address is not text"))?;
            if !text.contains('/') {
                return Err(format!("{id}: address '{text}' has no prefix length"));
            }
            interface.addresses.push(network(&text, None, full)?);
        }
        for key in ["gateway4", "gateway6"] {
            if let Some(gateway) = get(key) {
                interface.routes.push(default_route(ip(&gateway)?));
            }
        }
        for item in list(item.get("routes")) {
            let get = |key: &str| text_of(item.get(key));
            let mut route = route(get("to"), None, get("via"))?;
            route.metric = number(item.get("metric"))?;
            route.on_link = flag(item.get("on-link"), false);
            interface.routes.push(route);
        }
        if let Some(dns) = item.get("nameservers") {
            add_dns(&mut interface.dns, dns.get("addresses"), dns.get("search"))?;
        }
        config.interfaces.push(interface);
    }
    Ok(config)
}

fn add_dns(dns: &mut Dns, servers: Option<&Value>, search: Option<&Value>) -> Result<()> {
    for server in texts(servers) {
        let server = ip(&server)?;
        if !dns.servers.contains(&server) {
            dns.servers.push(server);
        }
    }
    for domain in texts(search) {
        if !dns.search.contains(&domain) {
            dns.search.push(domain);
        }
    }
    Ok(())
}

/// Whether an interface name is a pattern.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn glob_characters(name: &str) -> bool {
    name.contains(['*', '?', '['])
}

/// `*` is any text, `?` any character.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn glob(pattern: &str, name: &str) -> bool {
    let mut rest = pattern.chars();
    match rest.next() {
        None => name.is_empty(),
        Some('*') => (0..=name.len())
            .filter(|i| name.is_char_boundary(*i))
            .any(|i| glob(rest.as_str(), &name[i..])),
        Some(c) => {
            let mut chars = name.chars();
            chars.next().is_some_and(|n| c == '?' || c == n) && glob(rest.as_str(), chars.as_str())
        }
    }
}

/// `/etc/resolv.conf` with these settings first, then what `previous` (the
/// DHCP client's) adds. The C library reads three servers.
fn resolv_conf(dns: &Dns, previous: &str) -> String {
    let mut servers: Vec<String> = dns.servers.iter().map(IpAddr::to_string).collect();
    let mut search = dns.search.clone();
    let mut other = String::new();
    for line in previous.lines() {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("nameserver") => servers.extend(words.next().map(str::to_string)),
            Some("search" | "domain") => search.extend(words.map(str::to_string)),
            Some("options") => {
                other.push_str(line);
                other.push('\n');
            }
            _ => {}
        }
    }
    let unique = |items: Vec<String>| {
        let mut seen: Vec<String> = Vec::new();
        for item in items {
            if !seen.contains(&item) {
                seen.push(item);
            }
        }
        seen
    };
    let mut out = String::new();
    let search = unique(search);
    if !search.is_empty() {
        out.push_str(&format!("search {}\n", search.join(" ")));
    }
    for server in unique(servers).iter().take(3) {
        out.push_str(&format!("nameserver {server}\n"));
    }
    out + &other
}

// ---- keeping and applying ------------------------------------------------

/// Where the configuration of the instance is kept.
fn kept(state_dir: &Path) -> std::path::PathBuf {
    state_dir.join("network-config")
}

/// Take the network configuration of a seed: keep it, and apply it unless it
/// is in effect. A seed without one takes back an earlier instance's. Problems
/// are said and are not fatal: the seed's keys must still get in. Returns
/// whether there is a configuration.
pub fn from_seed(text: Option<&str>, same_instance: bool, state_dir: &Path, dry_run: bool) -> bool {
    let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
        if same_instance {
            return from_state(state_dir, dry_run);
        }
        if !dry_run {
            std::fs::remove_file(kept(state_dir)).ok();
            #[cfg(target_os = "linux")]
            managers::withdraw(state_dir);
        }
        return false;
    };
    if !dry_run {
        let saved = std::fs::create_dir_all(state_dir).and_then(|()| {
            if std::fs::read_to_string(kept(state_dir)).is_ok_and(|old| old == text) {
                return Ok(());
            }
            // It can hold more than a public file should.
            private_write(&kept(state_dir), text)
        });
        if let Err(e) = saved {
            eprintln!("tinycloudinit: network-config is not kept for the next boot: {e}");
        }
    }
    in_effect(text, state_dir, dry_run)
}

/// Apply the configuration that an earlier boot kept.
pub fn from_state(state_dir: &Path, dry_run: bool) -> bool {
    match std::fs::read_to_string(kept(state_dir)) {
        Ok(text) => in_effect(&text, state_dir, dry_run),
        Err(_) => false,
    }
}

fn private_write(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())
}

fn in_effect(text: &str, state_dir: &Path, dry_run: bool) -> bool {
    #[cfg(target_os = "linux")]
    if Path::new("/run/systemd/system").is_dir() {
        return managers::hand_over(text, state_dir, dry_run);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = state_dir;
    if !dry_run && std::fs::read_to_string(APPLIED).is_ok_and(|applied| applied == text) {
        return true;
    }
    let config = match parse(text) {
        Ok(Some(config)) => config,
        Ok(None) => {
            println!("tinycloudinit: network-config: disabled");
            return true;
        }
        Err(e) => {
            eprintln!("tinycloudinit: {e}");
            return false;
        }
    };
    for left_out in &config.left_out {
        eprintln!("tinycloudinit: network-config: {left_out} is not configured by this program");
    }
    if dry_run {
        for interface in &config.interfaces {
            println!("DRY: would configure {interface:?}");
        }
        return true;
    }
    apply(&config);
    let marked = std::fs::create_dir_all("/run/tinycloudinit")
        .and_then(|()| private_write(Path::new(APPLIED), text));
    if let Err(e) = marked {
        eprintln!("tinycloudinit: {APPLIED}: {e}");
    }
    true
}

#[cfg(not(target_os = "linux"))]
fn apply(_config: &Config) {
    eprintln!("tinycloudinit: network-config needs Linux");
}

#[cfg(target_os = "linux")]
use linux::apply;
#[cfg(target_os = "linux")]
pub use linux::write_resolv_conf;

#[cfg(target_os = "linux")]
mod linux {
    use super::{glob, resolv_conf, Config, Dhcp6, Dns, Interface};
    use crate::links::{Link, BOND_PRIMARY, VLAN_ID};
    use crate::{dhcpv6, netlink};
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    const NET: &str = "/sys/class/net";
    const RESOLV_CONF: &str = "/etc/resolv.conf";
    /// A driver can still be finding its cards.
    const CARD_WAIT: Duration = Duration::from_secs(5);
    /// A bridge with STP listens and learns for 30 s before it forwards.
    const LINK_WAIT: Duration = Duration::from_secs(35);
    const DHCP6_WAIT: Duration = Duration::from_secs(15);

    pub fn fail(what: &str, error: impl std::fmt::Display) {
        eprintln!("tinycloudinit: network-config: {what}: {error}");
    }

    fn read(name: &str, file: &str) -> String {
        let text = fs::read_to_string(format!("{NET}/{name}/{file}")).unwrap_or_default();
        text.trim().to_ascii_lowercase()
    }

    /// The kernel's type of an interface that is not a network card.
    fn kind(name: &str) -> Option<String> {
        let uevent = read(name, "uevent");
        let kind = uevent
            .lines()
            .find_map(|line| line.strip_prefix("devtype="));
        kind.map(str::to_string)
    }

    /// A card's own MAC address; in a bond it shows the bond's.
    fn mac_of(name: &str) -> String {
        match read(name, "bonding_slave/perm_hwaddr") {
            own if own.is_empty() => read(name, "address"),
            own => own,
        }
    }

    fn matching(interface: &Interface) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(NET)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name != "lo")
            // They have the MAC address of a card that they are on.
            .filter(|name| !matches!(kind(name).as_deref(), Some("bond" | "bridge" | "vlan")))
            .filter(|name| interface.name.as_deref().is_none_or(|p| glob(p, name)))
            .filter(|name| {
                let mac = interface.mac.as_deref();
                mac.is_none_or(|mac| mac_of(name) == mac)
            })
            .filter(|name| {
                interface.driver.as_deref().is_none_or(|pattern| {
                    fs::read_link(format!("{NET}/{name}/device/driver"))
                        .ok()
                        .and_then(|path| path.file_name()?.to_str().map(str::to_string))
                        .is_some_and(|driver| glob(pattern, &driver))
                })
            })
            .collect();
        names.sort();
        names
    }

    /// Give cards their new names. Two of them can swap, so all take a
    /// temporary one first.
    pub fn rename(cards: &mut [(String, &Interface)]) {
        let mut moving = Vec::new();
        for (i, (name, interface)) in cards.iter_mut().enumerate() {
            let Some(new) = interface.rename.as_ref().filter(|new| *new != name) else {
                continue;
            };
            let temporary = format!("tci-{i}");
            let moved =
                netlink::set_up(name, false).and_then(|()| netlink::rename(name, &temporary));
            match moved {
                Ok(()) => moving.push((i, name.clone(), new.clone(), temporary)),
                Err(e) => fail(&format!("rename {name} to {new}"), e),
            }
        }
        for (i, old, new, temporary) in moving {
            cards[i].0 = match netlink::rename(&temporary, &new) {
                Ok(()) => {
                    println!("tinycloudinit: network: {old} is now {new}");
                    new
                }
                Err(e) => {
                    fail(&format!("rename {old} to {new}"), e);
                    match netlink::rename(&temporary, &old) {
                        Ok(()) => old,
                        Err(_) => temporary,
                    }
                }
            };
        }
    }

    /// The interfaces that a name in the configuration stands for.
    fn resolve(id: &str, cards: &[(String, &Interface)], config: &Config) -> Vec<String> {
        if !config.interfaces.iter().any(|i| i.id == id) {
            // One that the configuration uses without a word on it.
            let there = !id.contains('/') && Path::new(NET).join(id).exists();
            return there.then(|| id.to_string()).into_iter().collect();
        }
        let named = cards.iter().filter(|(_, interface)| interface.id == id);
        named.map(|(name, _)| name.clone()).collect()
    }

    /// Make the bonds, bridges and VLANs, each after those that it is made of.
    fn make_links<'a>(config: &'a Config, cards: &mut Vec<(String, &'a Interface)>) {
        let links = config.interfaces.iter();
        let mut waiting: Vec<(&Interface, &Link)> = links
            .filter_map(|interface| Some((interface, interface.link.as_ref()?)))
            .collect();
        while !waiting.is_empty() {
            let ready = waiting.iter().position(|(_, link)| {
                !link
                    .needs()
                    .any(|need| waiting.iter().any(|(other, _)| other.id == *need))
            });
            let Some(ready) = ready else {
                for (interface, _) in waiting {
                    fail(&interface.id, "it is made of itself");
                }
                return;
            };
            let (interface, link) = waiting.remove(ready);
            match make_link(interface, link, |id| resolve(id, &*cards, config)) {
                Ok(()) => {
                    println!(
                        "tinycloudinit: network: {} {} made",
                        link.kind, interface.id
                    );
                    cards.push((interface.id.clone(), interface));
                }
                Err(e) => fail(&format!("{} {}", link.kind, interface.id), e),
            }
        }
    }

    fn make_link(
        interface: &Interface,
        link: &Link,
        resolve: impl Fn(&str) -> Vec<String>,
    ) -> std::io::Result<()> {
        let name = interface.id.as_str();
        let mac = interface.new_mac.as_deref().map(parse_mac).transpose()?;
        let parent = match &link.parent {
            None => None,
            Some(id) => Some(resolve(id).into_iter().next().ok_or_else(|| {
                std::io::Error::other(format!("the interface {id}, which it is on, is not there"))
            })?),
        };
        let id = link.vlan_id.map(u16::to_ne_bytes);
        let data: Vec<(u16, &[u8])> = id.iter().map(|id| (VLAN_ID, &id[..])).collect();
        let create = || netlink::create_link(name, link.kind, mac, parent.as_deref(), &data);
        match create() {
            // From an earlier configuration, or the bond0 that the kernel's
            // driver makes when it is loaded.
            Err(e)
                if e.raw_os_error() == Some(libc::EEXIST)
                    && kind(name).as_deref() == Some(link.kind) =>
            {
                netlink::delete_link(name)?;
                create()?;
            }
            other => other?,
        }
        // A lease of an interface of this name that is no more.
        fs::remove_file(format!("/run/dhcp/{name}.lease")).ok();
        for setting in &link.settings {
            let set = netlink::set_link(name, link.kind, setting.attribute, &setting.value);
            if let Err(e) = set {
                fail(&format!("{name}: {}", setting.name), e);
            }
        }
        for member in &link.members {
            let cards = resolve(member);
            if cards.is_empty() {
                fail(name, format!("its interface {member} is not there"));
            }
            for card in cards {
                // A bond takes an interface that is down, and brings it up.
                let down = match link.kind {
                    "bond" => netlink::set_up(&card, false),
                    _ => Ok(()),
                };
                if let Err(e) = down.and_then(|()| netlink::set_master(&card, name)) {
                    fail(&format!("{name}: add {card}"), e);
                }
                for (_, setting) in link.ports.iter().filter(|(port, _)| port == member) {
                    let set = netlink::set_port(&card, setting.attribute, &setting.value);
                    if let Err(e) = set {
                        fail(&format!("{name}: {} of {card}", setting.name), e);
                    }
                }
            }
        }
        if let Some(primary) = &link.primary {
            let set = match resolve(primary).first() {
                Some(card) => netlink::index(card).and_then(|index| {
                    netlink::set_link(name, link.kind, BOND_PRIMARY, &index.to_ne_bytes())
                }),
                None => Err(std::io::ErrorKind::NotFound.into()),
            };
            if let Err(e) = set {
                fail(&format!("{name}: primary {primary}"), e);
            }
        }
        Ok(())
    }

    /// The network cards of those interfaces that are wanted. It waits for them.
    pub fn find_cards(
        config: &Config,
        wanted: impl Fn(&Interface) -> bool,
    ) -> Vec<(String, &Interface)> {
        let interfaces = config.interfaces.iter();
        let physical: Vec<&Interface> = interfaces
            .filter(|i| i.link.is_none() && wanted(i))
            .collect();
        let deadline = Instant::now() + CARD_WAIT;
        while physical.iter().any(|i| matching(i).is_empty()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        let mut cards: Vec<(String, &Interface)> = Vec::new();
        for interface in physical {
            let names = matching(interface);
            if names.is_empty() {
                fail(&interface.what(), "there is no such network card");
            }
            if names.len() > 1 && interface.rename.is_some() {
                fail(&interface.what(), "it matches several cards and names one");
                continue;
            }
            for name in names {
                if !cards.iter().any(|(taken, _)| *taken == name) {
                    cards.push((name, interface));
                }
            }
        }
        cards
    }

    pub fn apply(config: &Config) {
        dhcpv6::stop_all();
        if let Err(e) = netlink::set_up("lo", true) {
            fail("lo", e);
        }
        let mut cards = find_cards(config, |_| true);
        rename(&mut cards);
        make_links(config, &mut cards);
        // The answers' servers are read back below, and must be this boot's.
        let mut dhcp_dns = false;
        for (name, interface) in &cards {
            dhcp_dns |= card(name, interface) && interface.dhcp_dns;
        }
        for route in &config.routes {
            if let Err(e) = netlink::add_route(None, route) {
                fail(&format!("route to {}/{}", route.to.0, route.to.1), e);
            }
        }
        let leases = dhcp6_leases(&cards);
        let dns = config.all_dns();
        let nothing = dns.servers.is_empty() && dns.search.is_empty();
        if nothing && !leases.contains("nameserver ") && !leases.contains("search ") {
            return;
        }
        match write_resolv_conf(&dns, Some(&leases), dhcp_dns) {
            Ok(()) => println!("tinycloudinit: network: {RESOLV_CONF} written"),
            Err(e) => fail(RESOLV_CONF, e),
        }
    }

    /// Write `resolv.conf`: `dns`, then what it has if `keep`, then `more`.
    pub fn write_resolv_conf(dns: &Dns, more: Option<&str>, keep: bool) -> std::io::Result<()> {
        let mut previous = String::new();
        if keep {
            previous = fs::read_to_string(RESOLV_CONF).unwrap_or_default();
            previous.push('\n');
        }
        previous.push_str(more.unwrap_or_default());
        // It can be a link into /run, which this follows.
        let target = fs::read_link(RESOLV_CONF).map(|link| Path::new("/etc").join(link));
        if let Some(directory) = target.as_deref().ok().and_then(Path::parent) {
            fs::create_dir_all(directory)?;
        }
        fs::write(RESOLV_CONF, resolv_conf(dns, &previous))
    }

    /// Wait for the first answers to the DHCPv6 clients. They go on without
    /// this program.
    fn dhcp6_leases(cards: &[(String, &Interface)]) -> String {
        let mut asking: Vec<_> = cards
            .iter()
            .filter(|(_, interface)| interface.dhcp6 != Dhcp6::No)
            .collect();
        let made = asking.iter().any(|(_, interface)| interface.link.is_some());
        let wait = if made {
            LINK_WAIT + DHCP6_WAIT
        } else {
            DHCP6_WAIT
        };
        let deadline = Instant::now() + wait;
        let mut leases = String::new();
        while !asking.is_empty() {
            // The clients take over before the last look, so that no lease
            // comes between the two.
            let last = Instant::now() >= deadline;
            if last {
                dhcpv6::on_their_own().ok();
            }
            asking.retain(|(name, _)| {
                let Some(lease) = dhcpv6::lease_text(name) else {
                    return true;
                };
                let what = lease.trim().replace('\n', ", ");
                println!("tinycloudinit: network: {name}: DHCPv6: {what}");
                leases.push_str(&lease);
                false
            });
            if last {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        dhcpv6::on_their_own().ok();
        for (name, _) in asking {
            fail(name, "no DHCPv6 server has answered yet; asking goes on");
        }
        leases
    }

    /// Wait until a bond, bridge or VLAN passes packets.
    fn wait_for_link(name: &str) {
        let deadline = Instant::now() + LINK_WAIT;
        while read(name, "carrier") != "1" && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Configure one card. Returns whether it has a DHCP lease.
    fn card(name: &str, interface: &Interface) -> bool {
        let said = |what: &str, result: std::io::Result<()>| {
            if let Err(e) = result {
                fail(&format!("{name}: {what}"), e);
            }
        };
        if let Some(mac) = interface.new_mac.as_deref() {
            if mac != read(name, "address") {
                let result = parse_mac(mac).and_then(|mac| {
                    netlink::set_up(name, false)?;
                    netlink::set_mac(name, mac)
                });
                said(&format!("MAC address {mac}"), result);
            }
        }
        if let Some(mtu) = interface.mtu {
            said(&format!("MTU {mtu}"), netlink::set_mtu(name, mtu));
        }
        said("up", netlink::set_up(name, true));
        let mut leased = false;
        if interface.dhcp6 != Dhcp6::No {
            let stateless = interface.dhcp6 == Dhcp6::Stateless;
            let started = dhcpv6::start(name, stateless, interface.dhcp6_dns);
            said("start the DHCPv6 client", started);
        }
        if interface.dhcp4 {
            if interface.link.is_some() {
                wait_for_link(name);
            }
            leased = dhcp(name);
        } else {
            // The init may have asked for a lease before the seed was read.
            let result = netlink::remove_other_ipv4(name, &interface.addresses);
            said("remove earlier addresses", result);
        }
        for address in &interface.addresses {
            let what = format!("address {}/{}", address.0, address.1);
            match netlink::add_address(name, *address, None) {
                Ok(()) => println!("tinycloudinit: network: {name}: {what}"),
                Err(e) => fail(&format!("{name}: {what}"), e),
            }
        }
        // A gateway can be behind another of the routes.
        let mut routes: Vec<_> = interface.routes.iter().collect();
        routes.sort_by_key(|route| route.via.is_some());
        for route in routes {
            let what = match route.via {
                Some(via) => format!("route {}/{} via {via}", route.to.0, route.to.1),
                None => format!("route {}/{}", route.to.0, route.to.1),
            };
            match netlink::add_route(Some(name), route) {
                Ok(()) => println!("tinycloudinit: network: {name}: {what}"),
                Err(e) => fail(&format!("{name}: {what}"), e),
            }
        }
        leased
    }

    fn parse_mac(text: &str) -> std::io::Result<[u8; 6]> {
        let bytes: Vec<u8> = text
            .split(':')
            .filter_map(|byte| u8::from_str_radix(byte, 16).ok())
            .collect();
        bytes
            .try_into()
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a MAC address"))
    }

    /// Run stormshell's DHCP client, unless the card has its lease already.
    fn dhcp(name: &str) -> bool {
        if fs::metadata(format!("/run/dhcp/{name}.lease")).is_ok() {
            println!("tinycloudinit: network: {name} has a DHCP lease");
            return true;
        }
        let Some(client) = crate::apply::find_tool("dhcp") else {
            fail(name, "DHCP needs the program dhcp, which is absent");
            return false;
        };
        match Command::new(client).args(["-t", "15", name]).status() {
            Ok(status) if status.success() => true,
            Ok(status) => {
                fail(&format!("{name}: dhcp"), status);
                false
            }
            Err(e) => {
                fail(&format!("{name}: dhcp"), e);
                false
            }
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn mac_addresses() {
            let mac = super::parse_mac("52:54:00:12:ab:ff").unwrap();
            assert_eq!(mac, [0x52, 0x54, 0, 0x12, 0xab, 0xff]);
            assert!(super::parse_mac("52:54:00").is_err());
            assert!(super::parse_mac("x2:54:00:12:ab:ff").is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> (IpAddr, u8) {
        network(text, None, full).unwrap()
    }

    /// As Proxmox writes it on its cloud-init drive.
    #[test]
    fn version_1_as_proxmox_writes_it() {
        let text = "version: 1
config:
    - type: physical
      name: eth0
      mac_address: 'BC:24:11:00:39:01'
      subnets:
      - type: static
        address: '192.168.8.50'
        netmask: '255.255.255.0'
        gateway: '192.168.8.1'
      - type: static6
        address: 'fd00::5/64'
        gateway: 'fd00::1'
    - type: physical
      name: eth1
      mac_address: 'bc:24:11:00:39:02'
      subnets:
      - type: dhcp4
      - type: dhcp6
    - type: nameserver
      address:
      - '192.168.8.252'
      search:
      - 'g8.lo'
";
        let c = parse(text).unwrap().unwrap();
        let first = &c.interfaces[0];
        assert_eq!(first.mac.as_deref(), Some("bc:24:11:00:39:01"));
        assert_eq!(first.rename.as_deref(), Some("eth0"));
        assert_eq!(first.name, None);
        assert_eq!(
            first.addresses,
            [addr("192.168.8.50/24"), addr("fd00::5/64")]
        );
        assert_eq!(
            first.routes,
            [
                default_route(ip("192.168.8.1").unwrap()),
                default_route(ip("fd00::1").unwrap())
            ]
        );
        assert!(!first.dhcp4 && c.interfaces[1].dhcp4);
        assert_eq!(c.all_dns().servers, [ip("192.168.8.252").unwrap()]);
        assert_eq!(c.all_dns().search, ["g8.lo"]);
        assert_eq!(c.interfaces[1].dhcp6, Dhcp6::Addresses);
        assert!(c.left_out.is_empty(), "{:?}", c.left_out);
    }

    #[test]
    fn version_1_routes_and_other_types() {
        let text = "network:
  version: 1
  config:
  - {type: loopback, name: lo}
  - type: physical
    name: ens3
    mtu: 9000
    subnets:
    - type: static
      address: 10.0.0.5
      dns_nameservers: [10.0.0.2, 10.0.0.3]
      routes:
      - {network: 10.9.8.7, netmask: 255.255.0.0, gateway: 10.0.0.9, metric: 5}
  - {type: route, destination: 172.16.0.0/12, gateway: 10.0.0.8}
  - type: vlan
    name: ens3.5
    vlan_link: ens3
    vlan_id: 5
    mac_address: 52:54:00:AA:00:01
    subnets: [{type: ipv6_dhcpv6-stateless}]
  - {type: infiniband, name: ib0}
";
        let c = parse(text).unwrap().unwrap();
        let i = &c.interfaces[0];
        assert_eq!((i.name.as_deref(), i.mtu), (Some("ens3"), Some(9000)));
        assert_eq!(i.addresses, [addr("10.0.0.5/24")]);
        assert_eq!(i.routes[0].to, addr("10.9.0.0/16"));
        assert_eq!(i.routes[0].metric, Some(5));
        assert_eq!(c.routes[0].to, addr("172.16.0.0/12"));
        assert_eq!(c.all_dns().servers.len(), 2);
        let v = &c.interfaces[1];
        assert_eq!((v.id.as_str(), v.dhcp6), ("ens3.5", Dhcp6::Stateless));
        assert_eq!(v.new_mac.as_deref(), Some("52:54:00:aa:00:01"));
        assert_eq!((v.mac.as_ref(), v.rename.as_ref()), (None, None));
        assert_eq!(v.link.as_ref().unwrap().vlan_id, Some(5));
        assert_eq!(c.left_out, ["infiniband ib0"]);
    }

    #[test]
    fn version_2() {
        let text = "network:
  version: 2
  ethernets:
    any:
      match: {macaddress: 52:54:00:12:34:56}
      set-name: lan0
      addresses: [10.0.2.20/24, 'fd00::20/64', {10.0.2.21/24: {lifetime: 0}}]
      gateway4: 10.0.2.2
      routes:
      - {to: default, via: 'fd00::1', metric: 100}
      - {to: 10.5.0.0/16, via: 10.0.2.9, on-link: true}
      - {to: 192.0.2.1}
      nameservers: {addresses: [10.0.2.3], search: [a.example, b.example]}
    eth9:
      dhcp4: yes
      dhcp6: true
      dhcp4-overrides: {use-dns: false}
      dhcp6-overrides: {use-dns: false}
  bonds:
    bond0: {interfaces: [eth9, any], addresses: [10.1.0.1/24]}
  tunnels:
    t0: {mode: gre}
";
        let c = parse(text).unwrap().unwrap();
        let i = &c.interfaces[0];
        assert_eq!(i.mac.as_deref(), Some("52:54:00:12:34:56"));
        assert_eq!(i.rename.as_deref(), Some("lan0"));
        assert_eq!(i.addresses.len(), 3);
        assert_eq!(i.routes.len(), 4);
        assert_eq!(i.routes[1].to.1, 0);
        assert!(i.routes[1].to.0.is_ipv6() && i.routes[2].on_link);
        assert_eq!(i.routes[3].to, addr("192.0.2.1/32"));
        assert_eq!(c.all_dns().search, ["a.example", "b.example"]);
        let i = &c.interfaces[1];
        assert_eq!(i.name.as_deref(), Some("eth9"));
        assert!(i.dhcp4 && !i.dhcp_dns);
        assert_eq!((i.dhcp6, i.dhcp6_dns), (Dhcp6::Addresses, false));
        let bond = &c.interfaces[2];
        assert_eq!(bond.link.as_ref().unwrap().members, ["eth9", "any"]);
        assert_eq!(bond.addresses, [addr("10.1.0.1/24")]);
        assert_eq!(c.left_out, ["tunnels t0"]);
    }

    #[test]
    fn disabled_and_wrong() {
        assert_eq!(parse("network: {config: disabled}").unwrap(), None);
        assert_eq!(parse("config: disabled").unwrap(), None);
        for bad in [
            "version: 3",
            "hello",
            "version: 2\nethernets: {e: {addresses: [10.0.0.1]}}",
            "version: 2\nethernets: {e: {addresses: [10.0.0.1/33]}}",
            "version: 2\nethernets: {e: {routes: [{to: 10.0.0.0/8, via: 'fd00::1'}]}}",
            "version: 2\nethernets: {e: {routes: [{to: default}]}}",
            "version: 1\nconfig: [{type: physical, name: e, subnets: [{type: static}]}]",
            "version: 1\nconfig: [{type: nameserver, address: x}]",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn masks() {
        assert_eq!(prefix("255.255.255.0"), Ok(24));
        assert_eq!(prefix("0.0.0.0"), Ok(0));
        assert_eq!(prefix("255.255.255.255"), Ok(32));
        assert_eq!(prefix("16"), Ok(16));
        assert!(prefix("255.0.255.0").is_err());
        assert_eq!(masked(addr("10.1.2.3/0")), ip("0.0.0.0").unwrap());
        assert_eq!(masked(addr("10.1.2.3/32")), ip("10.1.2.3").unwrap());
        assert_eq!(masked(addr("fd00:1::9/32")), ip("fd00:1::").unwrap());
    }

    #[test]
    fn globs() {
        assert!(glob("en*", "enp1s0") && glob("*", "") && glob("eth?", "eth0"));
        assert!(glob("e*0", "enp1s0") && !glob("eth?", "eth") && !glob("eth", "eth0"));
    }

    #[test]
    fn resolver_file() {
        let dns = Dns {
            servers: vec![ip("10.0.0.1").unwrap()],
            search: vec!["a.example".into()],
        };
        assert_eq!(
            resolv_conf(&dns, "nameserver 10.0.0.1\nnameserver 10.0.0.2\nsearch b.example\nnameserver 10.0.0.3\nnameserver 10.0.0.4\n"),
            "search a.example b.example\nnameserver 10.0.0.1\nnameserver 10.0.0.2\nnameserver 10.0.0.3\n"
        );
    }
}
