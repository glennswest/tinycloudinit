//! Bonds, bridges and VLANs of a `network-config`: their settings, as the
//! kernel takes them over rtnetlink (`include/uapi/linux/if_link.h` in Linux
//! mainline at 204d9a62039b).

use crate::network::{flag, text_of, texts};
use serde_yaml::Value;

#[derive(Debug, Default, PartialEq)]
pub struct Link {
    /// The kernel's name for the type: `bond`, `bridge` or `vlan`.
    pub kind: &'static str,
    /// The interfaces in a bond or bridge, by their names in the configuration.
    pub members: Vec<String>,
    /// The interface that a VLAN is on.
    pub parent: Option<String>,
    pub vlan_id: Option<u16>,
    /// The member that a bond prefers. It can be set once it is a member.
    pub primary: Option<String>,
    pub settings: Vec<Setting>,
    /// Settings of a member of a bridge.
    pub ports: Vec<(String, Setting)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    pub name: &'static str,
    pub attribute: u16,
    pub value: Vec<u8>,
    /// Its key and value for NetworkManager and for systemd-networkd.
    pub nm: (&'static str, String),
    pub networkd: (&'static str, String),
}

pub const VLAN_ID: u16 = 1;
pub const BOND_PRIMARY: u16 = 11;
const BRPORT_PRIORITY: u16 = 2;
const BRPORT_COST: u16 = 3;

enum Form {
    U8,
    U16,
    U32,
    /// A boolean, as one byte or four.
    Bool8,
    Bool32,
    /// One of these names, or its place in the list.
    Name8(&'static [&'static str]),
    Name32(&'static [&'static str]),
    /// Milliseconds, unless the value has a unit.
    Millis,
    /// Seconds, unless the value has a unit; the kernel takes hundredths.
    Ticks,
    Ipv4List,
}
use Form::*;

/// The setting's names (netplan's, then version 1's without its prefix), the
/// kernel's number, and the keys of NetworkManager and systemd-networkd.
type Row = (
    &'static [&'static str],
    u16,
    Form,
    &'static str,
    &'static str,
);

/// In the order in which the kernel has to get them.
const BOND: &[Row] = &[
    (
        &["mode"],
        1,
        Name8(&[
            "balance-rr",
            "active-backup",
            "balance-xor",
            "broadcast",
            "802.3ad",
            "balance-tlb",
            "balance-alb",
        ]),
        "mode",
        "Mode",
    ),
    (
        &["mii-monitor-interval", "miimon"],
        3,
        Millis,
        "miimon",
        "MIIMonitorSec",
    ),
    (&["up-delay", "updelay"], 4, Millis, "updelay", "UpDelaySec"),
    (
        &["down-delay", "downdelay"],
        5,
        Millis,
        "downdelay",
        "DownDelaySec",
    ),
    (
        &["arp-interval"],
        7,
        Millis,
        "arp_interval",
        "ARPIntervalSec",
    ),
    (
        &["arp-ip-targets", "arp-ip-target"],
        8,
        Ipv4List,
        "arp_ip_target",
        "ARPIPTargets",
    ),
    (
        &["arp-validate"],
        9,
        Name32(&["none", "active", "backup", "all"]),
        "arp_validate",
        "ARPValidate",
    ),
    (
        &["arp-all-targets"],
        10,
        Name32(&["any", "all"]),
        "arp_all_targets",
        "ARPAllTargets",
    ),
    (
        &["primary-reselect-policy", "primary-reselect"],
        12,
        Name8(&["always", "better", "failure"]),
        "primary_reselect",
        "PrimaryReselectPolicy",
    ),
    (
        &["fail-over-mac-policy", "fail-over-mac"],
        13,
        Name8(&["none", "active", "follow"]),
        "fail_over_mac",
        "FailOverMACPolicy",
    ),
    (
        &["transmit-hash-policy", "xmit-hash-policy"],
        14,
        Name8(&[
            "layer2",
            "layer3+4",
            "layer2+3",
            "encap2+3",
            "encap3+4",
            "vlan+srcmac",
        ]),
        "xmit_hash_policy",
        "TransmitHashPolicy",
    ),
    (&["resend-igmp"], 15, U32, "resend_igmp", "ResendIGMP"),
    (
        &["gratuitous-arp", "num-grat-arp"],
        16,
        U8,
        "num_grat_arp",
        "GratuitousARP",
    ),
    (
        &["all-members-active", "all-slaves-active"],
        17,
        Bool8,
        "all_slaves_active",
        "AllSlavesActive",
    ),
    (&["min-links"], 18, U32, "min_links", "MinLinks"),
    (
        &["learn-packet-interval", "lp-interval"],
        19,
        U32,
        "lp_interval",
        "LearnPacketIntervalSec",
    ),
    (
        &["packets-per-member", "packets-per-slave"],
        20,
        U32,
        "packets_per_slave",
        "PacketsPerSlave",
    ),
    (
        &["lacp-rate"],
        21,
        Name8(&["slow", "fast"]),
        "lacp_rate",
        "LACPTransmitRate",
    ),
    (
        &["ad-select"],
        22,
        Name8(&["stable", "bandwidth", "count"]),
        "ad_select",
        "AdSelect",
    ),
];

/// STP is first: without it the kernel takes any delay.
const BRIDGE: &[Row] = &[
    (&["stp"], 5, Bool32, "stp", "STP"),
    (
        &["forward-delay", "fd"],
        1,
        Ticks,
        "forward-delay",
        "ForwardDelaySec",
    ),
    (
        &["hello-time", "hello"],
        2,
        Ticks,
        "hello-time",
        "HelloTimeSec",
    ),
    (&["max-age", "maxage"], 3, Ticks, "max-age", "MaxAgeSec"),
    (
        &["ageing-time", "ageing"],
        4,
        Ticks,
        "ageing-time",
        "AgeingTimeSec",
    ),
    (&["priority", "bridgeprio"], 6, U16, "priority", "Priority"),
];

/// Numbers with a unit, in milliseconds.
fn millis(text: &str, default_unit: f64) -> Option<u32> {
    let (number, unit) = if let Some(number) = text.strip_suffix("ms") {
        (number, 1.0)
    } else if let Some(number) = text.strip_suffix('s') {
        (number, 1000.0)
    } else {
        (text, default_unit)
    };
    let number: f64 = number.trim().parse().ok()?;
    let value = number * unit;
    (0.0..=f64::from(i32::MAX))
        .contains(&value)
        .then_some(value.round() as u32)
}

/// The value as NetworkManager and systemd-networkd take it.
fn words(form: &Form, value: &[u8]) -> (String, String) {
    let number = match *value {
        [a] => u64::from(a),
        [a, b] => u64::from(u16::from_ne_bytes([a, b])),
        [a, b, c, d] => u64::from(u32::from_ne_bytes([a, b, c, d])),
        _ => 0,
    };
    let both = |text: String| (text.clone(), text);
    match form {
        U8 | U16 | U32 | Bool8 => both(number.to_string()),
        Bool32 => ((number != 0).to_string(), number.to_string()),
        Name8(names) | Name32(names) => both(names[number as usize].to_string()),
        Millis => (number.to_string(), format!("{number}ms")),
        // NetworkManager has whole seconds.
        Ticks => (
            number.div_ceil(100).to_string(),
            format!("{}ms", number * 10),
        ),
        Ipv4List => {
            let targets = value.chunks(8).map(|t| {
                let address: Vec<String> = t[4..].iter().map(u8::to_string).collect();
                address.join(".")
            });
            let targets: Vec<String> = targets.collect();
            (targets.join(","), targets.join(" "))
        }
    }
}

fn encode(form: &Form, value: &Value) -> Option<Vec<u8>> {
    let text = || text_of(Some(value));
    let boolean = || match text().as_deref() {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => (flag(Some(value), true) == flag(Some(value), false)).then(|| flag(Some(value), true)),
    };
    let place = |names: &[&str]| {
        let text = text()?.to_ascii_lowercase();
        let found = names.iter().position(|name| *name == text);
        found.or_else(|| text.parse().ok().filter(|n| *n < names.len()))
    };
    Some(match form {
        U8 => text()?.parse::<u8>().ok()?.to_ne_bytes().to_vec(),
        U16 => text()?.parse::<u16>().ok()?.to_ne_bytes().to_vec(),
        U32 => text()?.parse::<u32>().ok()?.to_ne_bytes().to_vec(),
        Bool8 => vec![u8::from(boolean()?)],
        Bool32 => u32::from(boolean()?).to_ne_bytes().to_vec(),
        Name8(names) => vec![place(names)? as u8],
        Name32(names) => (place(names)? as u32).to_ne_bytes().to_vec(),
        Millis => millis(&text()?, 1.0)?.to_ne_bytes().to_vec(),
        Ticks => (millis(&text()?, 1000.0)? / 10).to_ne_bytes().to_vec(),
        Ipv4List => {
            let mut nested = Vec::new();
            let targets = texts(Some(value)).join(",");
            for (i, target) in targets.split(',').filter(|t| !t.is_empty()).enumerate() {
                let target: std::net::Ipv4Addr = target.parse().ok()?;
                nested.extend_from_slice(&8u16.to_ne_bytes());
                nested.extend_from_slice(&(i as u16).to_ne_bytes());
                nested.extend_from_slice(&target.octets());
            }
            nested
        }
    })
}

/// A member and its number: a map, or version 1's `eth0 50`.
fn port_values(value: &Value) -> Option<Vec<(String, u32)>> {
    let pair = |name: &str, number: &str| Some((name.to_string(), number.parse().ok()?));
    match value {
        Value::Mapping(map) => map
            .iter()
            .map(|(name, number)| pair(&text_of(Some(name))?, &text_of(Some(number))?))
            .collect(),
        _ => {
            let words = texts(Some(value));
            if !words.len().is_multiple_of(2) {
                return None;
            }
            words.chunks(2).map(|two| pair(&two[0], &two[1])).collect()
        }
    }
}

impl Link {
    /// Read one, of either version. What is not understood is named in
    /// `left_out`, and the rest is used.
    pub fn new(
        kind: &'static str,
        name: &str,
        item: &Value,
        netplan: bool,
        left_out: &mut Vec<String>,
    ) -> Result<Link, String> {
        let first = |keys: &[&str]| keys.iter().find_map(|key| item.get(*key));
        let mut link = Link {
            kind,
            ..Link::default()
        };
        if kind == "vlan" {
            let id = text_of(first(&["id", "vlan_id", "vlan-id"]));
            let id = id.and_then(|id| id.parse().ok()).filter(|id| *id < 4095);
            link.vlan_id = Some(id.ok_or_else(|| format!("{name}: it has no valid VLAN id"))?);
            let parent = text_of(first(&["link", "vlan_link", "vlan-link"]));
            link.parent = Some(parent.ok_or_else(|| format!("{name}: it has no link"))?);
            return Ok(link);
        }
        link.members = texts(first(&[
            "interfaces",
            "bond_interfaces",
            "bridge_interfaces",
        ]));
        let mut given: Vec<(String, &Value)> = Vec::new();
        if let Some(Value::Mapping(map)) = first(&["parameters", "params"]) {
            for (key, value) in map {
                let key = text_of(Some(key)).unwrap_or_default();
                let key = key.to_ascii_lowercase().replace('_', "-");
                let short = ["bond-", "bridge-"]
                    .iter()
                    .find_map(|prefix| key.strip_prefix(prefix));
                given.push((short.unwrap_or(&key).to_string(), value));
            }
        }
        let table = if kind == "bond" { BOND } else { BRIDGE };
        let mut bad = Vec::new();
        for (names, attribute, form, nm, networkd) in table {
            let Some(at) = given
                .iter()
                .position(|(key, _)| names.contains(&key.as_str()))
            else {
                continue;
            };
            let (key, value) = given.remove(at);
            match encode(form, value) {
                Some(value) => {
                    let (for_nm, for_networkd) = words(form, &value);
                    link.settings.push(Setting {
                        name: names[0],
                        attribute: *attribute,
                        value,
                        nm: (nm, for_nm),
                        networkd: (networkd, for_networkd),
                    });
                }
                None => bad.push(key),
            }
        }
        // netplan's default, where the kernel's is none.
        if kind == "bridge" && netplan && !link.settings.iter().any(|s| s.name == "stp") {
            link.settings.insert(
                0,
                Setting {
                    name: "stp",
                    attribute: 5,
                    value: 1u32.to_ne_bytes().to_vec(),
                    nm: ("stp", "true".into()),
                    networkd: ("STP", "1".into()),
                },
            );
        }
        for (key, value) in given {
            let port = match (kind, key.as_str()) {
                ("bond", "primary") => {
                    link.primary = text_of(Some(value));
                    continue;
                }
                ("bridge", "path-cost" | "pathcost") => Some(BRPORT_COST),
                ("bridge", "port-priority" | "portprio") => Some(BRPORT_PRIORITY),
                _ => None,
            };
            let ports = port.and_then(|attribute| Some((attribute, port_values(value)?)));
            let Some((attribute, ports)) = ports else {
                bad.push(key);
                continue;
            };
            for (member, number) in ports {
                let setting = if attribute == BRPORT_COST {
                    Setting {
                        name: "path-cost",
                        attribute,
                        value: number.to_ne_bytes().to_vec(),
                        nm: ("path-cost", number.to_string()),
                        networkd: ("Cost", number.to_string()),
                    }
                } else {
                    let number = u16::try_from(number).unwrap_or(u16::MAX);
                    Setting {
                        name: "port-priority",
                        attribute,
                        value: number.to_ne_bytes().to_vec(),
                        nm: ("priority", number.to_string()),
                        networkd: ("Priority", number.to_string()),
                    }
                };
                link.ports.push((member, setting));
            }
        }
        for key in bad {
            left_out.push(format!("the {key} given for {name}"));
        }
        Ok(link)
    }

    /// The interfaces that have to be there first.
    pub fn needs(&self) -> impl Iterator<Item = &String> {
        self.members.iter().chain(&self.parent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(kind: &'static str, yaml: &str, netplan: bool) -> (Link, Vec<String>) {
        let mut left_out = Vec::new();
        let item = serde_yaml::from_str(yaml).unwrap();
        let link = Link::new(kind, "x", &item, netplan, &mut left_out).unwrap();
        (link, left_out)
    }

    fn setting(link: &Link, name: &str) -> Vec<u8> {
        let found = link.settings.iter().find(|s| s.name == name);
        found
            .unwrap_or_else(|| panic!("{name}: {link:?}"))
            .value
            .clone()
    }

    #[test]
    fn bonds_of_both_versions_are_the_same() {
        let (two, left) = link(
            "bond",
            "{interfaces: [a, b], parameters: {mii-monitor-interval: 100, mode: 802.3ad,
              transmit-hash-policy: layer3+4, lacp-rate: fast, up-delay: 1s,
              arp-ip-targets: [10.0.0.1, 10.0.0.2], primary: a}}",
            true,
        );
        assert!(left.is_empty(), "{left:?}");
        let (one, left) = link(
            "bond",
            "{bond_interfaces: [a, b], params: {bond-mode: 4, bond_miimon: '100',
              bond-xmit-hash-policy: layer3+4, bond-lacp-rate: 1, bond-updelay: 1000,
              bond-arp-ip-target: '10.0.0.1,10.0.0.2', bond-primary: a}}",
            false,
        );
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(one, two);
        assert_eq!(one.settings[0].value, [4]);
        assert_eq!(setting(&one, "mii-monitor-interval"), 100u32.to_ne_bytes());
        assert_eq!(setting(&one, "up-delay"), 1000u32.to_ne_bytes());
        let targets = setting(&one, "arp-ip-targets");
        assert_eq!((targets.len(), &targets[12..]), (16, &[10, 0, 0, 2][..]));
        let words = |name: &str| {
            let found = one.settings.iter().find(|s| s.name == name).unwrap();
            [found.nm.1.clone(), found.networkd.1.clone()]
        };
        assert_eq!(
            words("arp-ip-targets"),
            ["10.0.0.1,10.0.0.2", "10.0.0.1 10.0.0.2"]
        );
        assert_eq!(words("mode"), ["802.3ad", "802.3ad"]);
        assert_eq!(words("up-delay"), ["1000", "1000ms"]);
        assert_eq!(one.primary.as_deref(), Some("a"));
        assert_eq!(one.needs().count(), 2);
    }

    #[test]
    fn bridges() {
        let (b, left) = link(
            "bridge",
            "{interfaces: [a], parameters: {forward-delay: 4, stp: false, path-cost: {a: 50},
              port-priority: {a: 7}, priority: 100, magic: 1, hello-time: soon}}",
            true,
        );
        assert_eq!(b.settings[0].name, "stp");
        assert_eq!(b.settings[0].value, 0u32.to_ne_bytes());
        assert_eq!(setting(&b, "forward-delay"), 400u32.to_ne_bytes());
        assert_eq!(setting(&b, "priority"), 100u16.to_ne_bytes());
        assert_eq!(b.ports.len(), 2);
        assert_eq!(b.ports[0].1.value, 50u32.to_ne_bytes());
        assert_eq!(left.len(), 2, "{left:?}");
        let (b, left) = link(
            "bridge",
            "{bridge_interfaces: [a, b], params: {bridge_stp: 'on', bridge_fd: 0.5,
              bridge_pathcost: ['a 50', 'b 75']}}",
            false,
        );
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(b.settings[0].value, 1u32.to_ne_bytes());
        assert_eq!(setting(&b, "forward-delay"), 50u32.to_ne_bytes());
        assert_eq!(b.ports[1].0, "b");
        // Without a word on STP: on for netplan, the kernel's for version 1.
        assert_eq!(link("bridge", "{}", true).0.settings.len(), 1);
        assert_eq!(link("bridge", "{}", false).0.settings.len(), 0);
    }

    #[test]
    fn vlans() {
        let (v, _) = link("vlan", "{id: 5, link: a}", true);
        assert_eq!((v.vlan_id, v.parent.as_deref()), (Some(5), Some("a")));
        assert_eq!(v, link("vlan", "{vlan_id: 5, vlan_link: a}", false).0);
        for bad in ["{link: a}", "{id: 5}", "{id: 4095, link: a}"] {
            let item = serde_yaml::from_str(bad).unwrap();
            assert!(Link::new("vlan", "x", &item, true, &mut Vec::new()).is_err());
        }
    }
}
