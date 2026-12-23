//! A DHCPv6 client (RFC 8415) for one interface: an address (IA_NA) with its
//! name servers, or with `--stateless` just the name servers.
//!
//! It is a process of its own, `tinycloudinit --dhcpv6 CARD`, which stays to
//! renew the lease. The address has the lease's lifetimes in the kernel, so it
//! goes when the lease does. `network.rs` starts it and reads its lease file.

use crate::netlink;
use crate::network::write_resolv_conf;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Error, ErrorKind, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddrV6, UdpSocket};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

const LEASES: &str = "/run/tinycloudinit/dhcpv6";
pub const ARGUMENT: &str = "--dhcpv6";
/// Made when the program that started the clients has stopped waiting for their
/// leases. From then on they write the name servers themselves.
const ON_THEIR_OWN: &str = "/run/tinycloudinit/dhcpv6/on-their-own";
/// All servers and relays of the link.
const SERVERS: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 1, 2);

const SOLICIT: u8 = 1;
const ADVERTISE: u8 = 2;
const REQUEST: u8 = 3;
const RENEW: u8 = 5;
const REBIND: u8 = 6;
const REPLY: u8 = 7;
const DECLINE: u8 = 9;
const INFORMATION_REQUEST: u8 = 11;

const CLIENT_ID: u16 = 1;
const SERVER_ID: u16 = 2;
const IA_NA: u16 = 3;
const IA_ADDRESS: u16 = 5;
const OPTION_REQUEST: u16 = 6;
const PREFERENCE: u16 = 7;
const ELAPSED: u16 = 8;
const STATUS: u16 = 13;
const DNS_SERVERS: u16 = 23;
const DOMAIN_LIST: u16 = 24;
const REFRESH_TIME: u16 = 32;

const FOREVER: u32 = u32::MAX;
const TENTATIVE: u8 = 0x40;
const DUPLICATE: u8 = 0x08;

// ---- messages ------------------------------------------------------------

type Opt = (u16, Vec<u8>);
type Options = Vec<Opt>;

fn put(out: &mut Vec<u8>, code: u16, data: &[u8]) {
    out.extend_from_slice(&code.to_be_bytes());
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
}

fn options(mut bytes: &[u8]) -> Option<Options> {
    let mut found = Vec::new();
    while !bytes.is_empty() {
        let (head, rest) = bytes.split_first_chunk::<4>()?;
        let length = u16::from_be_bytes([head[2], head[3]]) as usize;
        let (data, rest) = rest.split_at_checked(length)?;
        found.push((u16::from_be_bytes([head[0], head[1]]), data.to_vec()));
        bytes = rest;
    }
    Some(found)
}

fn option(options: &[Opt], code: u16) -> Option<&[u8]> {
    let found = options.iter().find(|(each, _)| *each == code)?;
    Some(&found.1)
}

fn number(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn succeeded(options: &[Opt]) -> bool {
    option(options, STATUS).is_none_or(|status| status.starts_with(&[0, 0]))
}

#[derive(Debug, PartialEq)]
struct Address {
    ip: Ipv6Addr,
    preferred: u32,
    valid: u32,
}

#[derive(Debug, PartialEq)]
struct Lease {
    server: Vec<u8>,
    addresses: Vec<Address>,
    renew: u32,
    rebind: u32,
}

/// The lease in an answer, if it gives an address.
fn lease(answer: &[Opt], iaid: [u8; 4]) -> Option<Lease> {
    let ia = answer
        .iter()
        .find(|(code, data)| *code == IA_NA && data.starts_with(&iaid))?;
    let (ia, inner) = ia.1.split_at_checked(12)?;
    let inner = options(inner)?;
    if !succeeded(answer) || !succeeded(&inner) {
        return None;
    }
    let mut addresses = Vec::new();
    for (code, data) in &inner {
        if *code != IA_ADDRESS {
            continue;
        }
        let ip: [u8; 16] = data.get(..16)?.try_into().ok()?;
        let (preferred, valid) = (number(data, 16)?, number(data, 20)?);
        if valid > 0 && preferred <= valid && succeeded(&options(&data[24..])?) {
            addresses.push(Address {
                ip: ip.into(),
                preferred,
                valid,
            });
        }
    }
    let shortest = addresses.iter().map(|address| address.preferred).min()?;
    let (mut renew, mut rebind) = (number(ia, 4)?, number(ia, 8)?);
    // The server can leave these to the client; RFC 8415 recommends the parts.
    let part = |tenths: u64| match shortest {
        FOREVER => FOREVER,
        _ => (u64::from(shortest) * tenths / 10) as u32,
    };
    if renew == 0 || (rebind != 0 && renew > rebind) {
        renew = part(5);
    }
    if rebind < renew {
        rebind = part(8).max(renew);
    }
    Some(Lease {
        server: option(answer, SERVER_ID)?.to_vec(),
        addresses,
        renew,
        rebind,
    })
}

/// The answer's name servers and search domains as lines of `resolv.conf`.
fn resolver_lines(answer: &[Opt]) -> String {
    let mut lines = String::new();
    for server in option(answer, DNS_SERVERS).unwrap_or_default().chunks(16) {
        if let Ok(ip) = <[u8; 16]>::try_from(server) {
            lines.push_str(&format!("nameserver {}\n", Ipv6Addr::from(ip)));
        }
    }
    let mut rest = option(answer, DOMAIN_LIST).unwrap_or_default();
    let mut name: Vec<&str> = Vec::new();
    while let Some((length, after)) = rest.split_first() {
        let Some((label, after)) = after.split_at_checked(usize::from(*length)) else {
            break;
        };
        rest = after;
        if label.is_empty() {
            if !name.is_empty() {
                lines.push_str(&format!("search {}\n", name.join(".")));
            }
            name.clear();
            continue;
        }
        // It goes into a file: nothing but a host name's letters.
        let plain = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
        match std::str::from_utf8(label) {
            Ok(label) if label.bytes().all(|b| plain(&b)) => name.push(label),
            _ => break,
        }
    }
    lines
}

// ---- asking --------------------------------------------------------------

struct Client {
    card: String,
    stateless: bool,
    dns: bool,
    id: Vec<u8>,
    iaid: [u8; 4],
}

/// How long to ask: the first wait for an answer, the longest one, and when to
/// give up.
struct Patience(u64, u64, Option<Duration>);

/// An interface's IPv6 address with its flags.
fn addresses_of(card: &str) -> Vec<(Ipv6Addr, u8)> {
    let text = fs::read_to_string("/proc/net/if_inet6").unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let &[address, _, _, _, flags, name] = fields.as_slice() else {
                return None;
            };
            let address = u128::from_str_radix(address, 16).ok()?;
            // Newer flags do not fit in the field, and are not needed here.
            let flags = u32::from_str_radix(flags, 16).ok()? as u8;
            (name == card).then_some((address.into(), flags))
        })
        .collect()
}

fn random_part() -> f64 {
    let byte = crate::sshd::random::<1>().map_or(128, |byte| byte[0]);
    f64::from(byte) / 255.0
}

impl Client {
    /// A socket on the interface's own address. It waits for the link.
    fn socket(&self) -> io::Result<(UdpSocket, u32)> {
        loop {
            let index = netlink::index(&self.card)?;
            let own = addresses_of(&self.card).into_iter().find(|(ip, flags)| {
                ip.segments()[0] & 0xffc0 == 0xfe80 && flags & (TENTATIVE | DUPLICATE) == 0
            });
            if let Some((ip, _)) = own {
                let socket = UdpSocket::bind(SocketAddrV6::new(ip, 546, 0, index))?;
                return Ok((socket, index));
            }
            sleep(Duration::from_millis(250));
        }
    }

    fn identity(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put(&mut out, CLIENT_ID, &self.id);
        out
    }

    fn association(&self, addresses: &[Address]) -> Vec<u8> {
        let mut data = self.iaid.to_vec();
        data.extend_from_slice(&[0; 8]);
        for address in addresses {
            let mut inner = address.ip.octets().to_vec();
            inner.extend_from_slice(&[0; 8]);
            put(&mut data, IA_ADDRESS, &inner);
        }
        let mut out = Vec::new();
        put(&mut out, IA_NA, &data);
        out
    }

    /// Send a message until a server gives a `good` answer. Several can answer
    /// a Solicit; the one with the highest preference counts.
    fn ask(
        &self,
        kind: u8,
        body: &[u8],
        patience: Patience,
        good: impl Fn(&[Opt]) -> bool,
    ) -> io::Result<Options> {
        let Patience(first, longest, limit) = patience;
        let (socket, index) = self.socket()?;
        let servers = SocketAddrV6::new(SERVERS, 547, 0, index);
        let failed = |e| Error::other(format!("no random number: {e}"));
        let transaction = crate::sshd::random::<3>().map_err(failed)?;
        let wanted = if kind == SOLICIT { ADVERTISE } else { REPLY };
        // Machines that start together do not all ask at once.
        sleep(Duration::from_secs_f64(random_part() / 2.0));
        let started = Instant::now();
        let mut wait = Duration::from_secs(first);
        let mut buffer = [0u8; 4096];
        loop {
            let mut message = vec![kind];
            message.extend_from_slice(&transaction);
            message.extend_from_slice(&self.identity());
            message.extend_from_slice(body);
            let mut wish = [DNS_SERVERS.to_be_bytes(), DOMAIN_LIST.to_be_bytes()].concat();
            if kind == INFORMATION_REQUEST {
                wish.extend_from_slice(&REFRESH_TIME.to_be_bytes());
            }
            put(&mut message, OPTION_REQUEST, &wish);
            let elapsed = (started.elapsed().as_millis() / 10).min(0xffff) as u16;
            put(&mut message, ELAPSED, &elapsed.to_be_bytes());
            socket.send_to(&message, servers)?;
            let until = Instant::now() + wait.mul_f64(0.9 + random_part() / 5.0);
            let mut best: Option<(u8, Options)> = None;
            loop {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                socket.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
                let got = match socket.recv_from(&mut buffer) {
                    Ok((got, _)) => got,
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                        break
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                let Some(answer) = self.answer(&buffer[..got], wanted, transaction) else {
                    continue;
                };
                if !good(&answer) {
                    continue;
                }
                let preference = option(&answer, PREFERENCE).and_then(|p| p.first().copied());
                let preference = preference.unwrap_or(0);
                if wanted == REPLY || preference == 255 {
                    return Ok(answer);
                }
                if best.as_ref().is_none_or(|(least, _)| preference > *least) {
                    best = Some((preference, answer));
                }
            }
            if let Some((_, answer)) = best {
                return Ok(answer);
            }
            if limit.is_some_and(|limit| started.elapsed() >= limit) {
                return Err(ErrorKind::TimedOut.into());
            }
            wait = (wait * 2).min(Duration::from_secs(longest));
        }
    }

    fn answer(&self, bytes: &[u8], wanted: u8, transaction: [u8; 3]) -> Option<Options> {
        let (head, rest) = bytes.split_first_chunk::<4>()?;
        if head[0] != wanted || head[1..] != transaction {
            return None;
        }
        let answer = options(rest)?;
        let ours = option(&answer, CLIENT_ID) == Some(&self.id);
        (ours && option(&answer, SERVER_ID).is_some()).then_some(answer)
    }

    /// Get a lease and keep it. Returns when it never ends.
    fn addresses(&self) -> io::Result<()> {
        let gives = |answer: &[Opt]| lease(answer, self.iaid).is_some();
        let nothing = || Error::other("the server gave no address");
        let offer = self.ask(
            SOLICIT,
            &self.association(&[]),
            Patience(1, 3600, None),
            gives,
        )?;
        let offer = lease(&offer, self.iaid).ok_or_else(nothing)?;
        let request = |server: Option<&[u8]>, addresses: &[Address]| {
            let mut body = self.association(addresses);
            if let Some(server) = server {
                put(&mut body, SERVER_ID, server);
            }
            body
        };
        let body = request(Some(&offer.server), &offer.addresses);
        let limit = Some(Duration::from_secs(60));
        let mut answer = self.ask(REQUEST, &body, Patience(1, 30, limit), |_| true)?;
        loop {
            let held = lease(&answer, self.iaid).ok_or_else(nothing)?;
            let since = Instant::now();
            self.install(&held)?;
            self.publish(&held.addresses, &answer);
            if held.renew == FOREVER {
                return Ok(());
            }
            let after = |seconds: u32| {
                let end = Duration::from_secs(u64::from(seconds));
                end.saturating_sub(since.elapsed())
            };
            sleep(after(held.renew));
            let body = request(Some(&held.server), &held.addresses);
            let patience = Patience(10, 600, Some(after(held.rebind)));
            answer = match self.ask(RENEW, &body, patience, |_| true) {
                Ok(answer) => answer,
                Err(e) if e.kind() == ErrorKind::TimedOut => {
                    let valid = held.addresses.iter().map(|a| a.valid).max();
                    let patience = Patience(10, 600, Some(after(valid.unwrap_or(0))));
                    self.ask(REBIND, &request(None, &held.addresses), patience, |_| true)?
                }
                Err(e) => return Err(e),
            };
        }
    }

    fn install(&self, held: &Lease) -> io::Result<()> {
        for address in &held.addresses {
            let ip = IpAddr::V6(address.ip);
            let lifetimes = Some((address.preferred, address.valid));
            netlink::add_address(&self.card, (ip, 128), lifetimes)?;
        }
        // The kernel asks whether another machine has the address.
        for _ in 0..30 {
            let present = addresses_of(&self.card);
            let flags_of = |address: &Address| {
                let found = present.iter().find(|(ip, _)| *ip == address.ip);
                found.map_or(0, |(_, flags)| *flags)
            };
            let taken = held.addresses.iter().find(|a| flags_of(a) & DUPLICATE != 0);
            if let Some(taken) = taken {
                for address in &held.addresses {
                    netlink::remove_address(&self.card, (address.ip.into(), 128)).ok();
                }
                let mut body = self.association(&held.addresses);
                put(&mut body, SERVER_ID, &held.server);
                let limit = Some(Duration::from_secs(5));
                self.ask(DECLINE, &body, Patience(1, 2, limit), |_| true)
                    .ok();
                return Err(Error::other(format!("{} is taken", taken.ip)));
            }
            if held.addresses.iter().all(|a| flags_of(a) & TENTATIVE == 0) {
                break;
            }
            sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// Leave the lease for the program that started this one. One that comes
    /// too late for it changes `resolv.conf` from here.
    fn publish(&self, addresses: &[Address], answer: &[Opt]) {
        let mut text = String::new();
        for address in addresses {
            text.push_str(&format!("address {}/128\n", address.ip));
        }
        if self.dns {
            text.push_str(&resolver_lines(answer));
        }
        let path = lease_file(&self.card);
        let new = path.with_extension("new");
        let written = fs::create_dir_all(LEASES)
            .and_then(|()| fs::write(&new, &text))
            .and_then(|()| fs::rename(&new, &path));
        if let Err(e) = written {
            self.log(&format!("{}: {e}", path.display()));
        }
        if Path::new(ON_THEIR_OWN).exists() && text.contains("nameserver ") {
            if let Err(e) = write_resolv_conf(&Default::default(), Some(&text), true) {
                self.log(&format!("resolv.conf: {e}"));
            }
        }
        let what = text.trim().replace('\n', ", ");
        self.log(if what.is_empty() { "answered" } else { &what });
    }

    fn name_servers(&self) -> io::Result<()> {
        loop {
            let patience = Patience(1, 3600, None);
            let answer = self.ask(INFORMATION_REQUEST, &[], patience, succeeded)?;
            self.publish(&[], &answer);
            let refresh = option(&answer, REFRESH_TIME).and_then(|time| number(time, 0));
            let refresh = refresh.unwrap_or(86400);
            if refresh == FOREVER {
                return Ok(());
            }
            sleep(Duration::from_secs(u64::from(refresh.max(600))));
        }
    }

    /// The kernel's log: this process has no output of its own.
    fn log(&self, text: &str) {
        let line = format!("<6>tinycloudinit: DHCPv6: {}: {text}\n", self.card);
        if let Ok(mut log) = fs::OpenOptions::new().write(true).open("/dev/kmsg") {
            log.write_all(line.as_bytes()).ok();
        }
    }
}

fn lease_file(card: &str) -> PathBuf {
    Path::new(LEASES).join(format!("{card}.lease"))
}

/// `tinycloudinit --dhcpv6 CARD [--stateless] [--no-dns]`
pub fn keep(arguments: &[String]) -> ExitCode {
    let Some(card) = arguments.first() else {
        eprintln!("tinycloudinit: {ARGUMENT} requires a network interface");
        return ExitCode::from(2);
    };
    let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
    let mac = fs::read_to_string(format!("/sys/class/net/{card}/address")).unwrap_or_default();
    // DUID-LL for Ethernet: the same at each boot, with nothing to keep.
    let mut id = vec![0, 3, 0, 1];
    id.extend(
        mac.trim()
            .split(':')
            .filter_map(|b| u8::from_str_radix(b, 16).ok()),
    );
    // VLANs share a MAC address, so the name is what tells them apart.
    let digest = Sha256::digest(card.as_bytes());
    let client = Client {
        card: card.clone(),
        stateless: has("--stateless"),
        dns: !has("--no-dns"),
        id,
        iaid: [digest[0], digest[1], digest[2], digest[3]],
    };
    loop {
        let result = if client.stateless {
            client.name_servers()
        } else {
            client.addresses()
        };
        match result {
            Ok(()) => return ExitCode::SUCCESS,
            Err(e) => client.log(&format!("{e}; asking again")),
        }
        sleep(Duration::from_secs(10));
        if netlink::index(card).is_err() {
            client.log("the interface is gone");
            return ExitCode::FAILURE;
        }
    }
}

// ---- the program that starts it ------------------------------------------

pub fn start(card: &str, stateless: bool, dns: bool) -> io::Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args([ARGUMENT, card]);
    if stateless {
        command.arg("--stateless");
    }
    if !dns {
        command.arg("--no-dns");
    }
    command
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
}

/// The lease as text, once there is one: `address`, `nameserver` and `search`
/// lines.
pub fn lease_text(card: &str) -> Option<String> {
    fs::read_to_string(lease_file(card)).ok()
}

/// Say that nobody waits for the leases any more.
pub fn on_their_own() -> io::Result<()> {
    fs::create_dir_all(LEASES)?;
    fs::write(ON_THEIR_OWN, "")
}

/// End the clients of an earlier configuration of this boot.
pub fn stop_all() {
    let name = std::env::current_exe().ok();
    let name = name.as_deref().and_then(Path::file_name);
    for process in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let pid = process
            .file_name()
            .to_str()
            .and_then(|pid| pid.parse().ok());
        let Some(pid) = pid.filter(|pid| *pid > 1) else {
            continue;
        };
        let Ok(command) = fs::read_to_string(process.path().join("cmdline")) else {
            continue;
        };
        let mut words = command.split('\0');
        let program = words.next().map(Path::new).and_then(Path::file_name);
        if program.is_some() && program == name && words.next() == Some(ARGUMENT) {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
    fs::remove_dir_all(LEASES).ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    const IAID: [u8; 4] = [1, 2, 3, 4];

    fn reply(t1: u32, t2: u32, preferred: u32, valid: u32) -> Options {
        let mut inner = "fd00::9".parse::<Ipv6Addr>().unwrap().octets().to_vec();
        inner.extend_from_slice(&preferred.to_be_bytes());
        inner.extend_from_slice(&valid.to_be_bytes());
        let mut ia = [IAID, t1.to_be_bytes(), t2.to_be_bytes()].concat();
        put(&mut ia, IA_ADDRESS, &inner);
        vec![(SERVER_ID, vec![7]), (IA_NA, ia)]
    }

    #[test]
    fn options_round_trip() {
        let mut bytes = Vec::new();
        put(&mut bytes, 1, b"abc");
        put(&mut bytes, 7, &[]);
        let found = options(&bytes).unwrap();
        assert_eq!(found, [(1, b"abc".to_vec()), (7, vec![])]);
        assert_eq!(options(&bytes[..bytes.len() - 1]), None);
        assert_eq!(options(&[0, 1, 0, 9, 1]), None);
    }

    #[test]
    fn leases() {
        let held = lease(&reply(10, 20, 30, 40), IAID).unwrap();
        assert_eq!((held.renew, held.rebind), (10, 20));
        assert_eq!(held.addresses[0].ip.to_string(), "fd00::9");
        assert_eq!(held.addresses[0].valid, 40);
        let times = |answer: Options| lease(&answer, IAID).map(|l| (l.renew, l.rebind));
        assert_eq!(times(reply(0, 0, 100, 200)), Some((50, 80)));
        assert_eq!(times(reply(30, 20, 100, 200)), Some((50, 80)));
        assert_eq!(
            times(reply(0, 0, FOREVER, FOREVER)),
            Some((FOREVER, FOREVER))
        );
        assert_eq!(times(reply(1, 2, 3, 0)), None);
        assert_eq!(lease(&reply(1, 2, 3, 4), [0; 4]), None);
        let mut refused = reply(1, 2, 3, 4);
        refused.push((STATUS, vec![0, 2]));
        assert_eq!(times(refused), None);
    }

    #[test]
    fn name_servers() {
        let server: Ipv6Addr = "fd00::53".parse().unwrap();
        let answer = vec![
            (DNS_SERVERS, server.octets().to_vec()),
            (DOMAIN_LIST, b"\x01a\x07example\0\x01b\0\x03c\nd\0".to_vec()),
        ];
        assert_eq!(
            resolver_lines(&answer),
            "nameserver fd00::53\nsearch a.example\nsearch b\n"
        );
        assert_eq!(resolver_lines(&[(DOMAIN_LIST, vec![9, b'a'])]), "");
    }
}
