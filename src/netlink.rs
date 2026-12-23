//! Setting up network interfaces: addresses and routes over rtnetlink, the
//! link itself with the interface ioctls. No `ip` command is needed.

use std::io;
use std::net::IpAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;

const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_DUMP: u16 = 0x300;
const NLM_F_REPLACE: u16 = 0x100;
const NLM_F_CREATE: u16 = 0x400;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_BROADCAST: u16 = 4;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_STATIC: u8 = 4;
const RT_SCOPE_LINK: u8 = 253;
const RTN_UNICAST: u8 = 1;
const RTNH_F_ONLINK: u32 = 4;

const SIOCGIFFLAGS: libc::Ioctl = 0x8913;
const SIOCSIFFLAGS: libc::Ioctl = 0x8914;
const SIOCSIFMTU: libc::Ioctl = 0x8922;
const SIOCSIFNAME: libc::Ioctl = 0x8923;
const SIOCSIFHWADDR: libc::Ioctl = 0x8924;
const IFF_UP: u16 = 1;

#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub to: (IpAddr, u8),
    pub via: Option<IpAddr>,
    pub metric: Option<u32>,
    pub on_link: bool,
}

fn checked(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn socket(domain: libc::c_int, kind: libc::c_int) -> io::Result<OwnedFd> {
    let fd = checked(unsafe { libc::socket(domain, kind | libc::SOCK_CLOEXEC, 0) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn family_and_bytes(ip: IpAddr) -> (u8, Vec<u8>) {
    match ip {
        IpAddr::V4(ip) => (libc::AF_INET as u8, ip.octets().to_vec()),
        IpAddr::V6(ip) => (libc::AF_INET6 as u8, ip.octets().to_vec()),
    }
}

fn put_attr(message: &mut Vec<u8>, kind: u16, data: &[u8]) {
    message.extend_from_slice(&(data.len() as u16 + 4).to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(data);
    message.resize(message.len().next_multiple_of(4), 0);
}

fn attr(mut bytes: &[u8], wanted: u16) -> Option<&[u8]> {
    while bytes.len() >= 4 {
        let len = u16::from_ne_bytes([bytes[0], bytes[1]]) as usize;
        let kind = u16::from_ne_bytes([bytes[2], bytes[3]]) & 0x3fff;
        let data = bytes.get(4..len)?;
        if kind == wanted {
            return Some(data);
        }
        bytes = bytes.get(len.next_multiple_of(4)..)?;
    }
    None
}

/// Send one request and collect the messages of the answer.
fn request(kind: u16, flags: u16, payload: &[u8]) -> io::Result<Vec<Vec<u8>>> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "malformed netlink answer");
    let fd = socket(libc::AF_NETLINK, libc::SOCK_RAW)?;
    let timeout = libc::timeval {
        tv_sec: 5,
        tv_usec: 0,
    };
    checked(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const timeout).cast(),
            std::mem::size_of_val(&timeout) as libc::socklen_t,
        )
    })?;
    let mut message = Vec::with_capacity(16 + payload.len());
    message.extend_from_slice(&(16 + payload.len() as u32).to_ne_bytes());
    message.extend_from_slice(&kind.to_ne_bytes());
    message.extend_from_slice(&(flags | NLM_F_REQUEST).to_ne_bytes());
    message.extend_from_slice(&1u32.to_ne_bytes());
    message.extend_from_slice(&0u32.to_ne_bytes());
    message.extend_from_slice(payload);
    let sent = unsafe { libc::send(fd.as_raw_fd(), message.as_ptr().cast(), message.len(), 0) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut rows = Vec::new();
    let mut buffer = vec![0u8; 64 << 10];
    loop {
        let got = unsafe {
            libc::recv(
                fd.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                0,
            )
        };
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut rest = &buffer[..got as usize];
        if rest.is_empty() {
            return Err(malformed());
        }
        while rest.len() >= 16 {
            let len = u32::from_ne_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
            let kind = u16::from_ne_bytes([rest[4], rest[5]]);
            let body = rest.get(16..len).ok_or_else(malformed)?;
            match kind {
                NLMSG_DONE => return Ok(rows),
                NLMSG_ERROR => {
                    let code = body.get(..4).ok_or_else(malformed)?;
                    let code = i32::from_ne_bytes([code[0], code[1], code[2], code[3]]);
                    return match code {
                        0 => Ok(rows),
                        _ => Err(io::Error::from_raw_os_error(-code)),
                    };
                }
                _ => rows.push(body.to_vec()),
            }
            rest = rest.get(len.next_multiple_of(4)..).unwrap_or_default();
        }
    }
}

fn index(name: &str) -> io::Result<u32> {
    let text = std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex"))?;
    text.trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad interface index"))
}

pub fn add_address(name: &str, (ip, prefix): (IpAddr, u8)) -> io::Result<()> {
    let (family, bytes) = family_and_bytes(ip);
    let mut payload = vec![family, prefix, 0, 0];
    payload.extend_from_slice(&index(name)?.to_ne_bytes());
    put_attr(&mut payload, IFA_LOCAL, &bytes);
    put_attr(&mut payload, IFA_ADDRESS, &bytes);
    if let IpAddr::V4(v4) = ip {
        if prefix < 31 {
            let broadcast = u32::from(v4) | (u32::MAX >> prefix);
            put_attr(&mut payload, IFA_BROADCAST, &broadcast.to_be_bytes());
        }
    }
    let flags = NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE;
    request(RTM_NEWADDR, flags, &payload).map(|_| ())
}

/// Remove the IPv4 addresses of an interface except `keep`. Their routes go
/// with them.
pub fn remove_other_ipv4(name: &str, keep: &[(IpAddr, u8)]) -> io::Result<()> {
    let index = index(name)?;
    let mut query = vec![libc::AF_INET as u8, 0, 0, 0];
    query.extend_from_slice(&0u32.to_ne_bytes());
    for row in request(RTM_GETADDR, NLM_F_DUMP, &query)? {
        if row.len() < 8 || row[0] != libc::AF_INET as u8 || row[4..8] != index.to_ne_bytes() {
            continue;
        }
        let local = attr(&row[8..], IFA_LOCAL).or_else(|| attr(&row[8..], IFA_ADDRESS));
        let Some(&[a, b, c, d]) = local else { continue };
        if keep.contains(&(IpAddr::from([a, b, c, d]), row[1])) {
            continue;
        }
        let mut payload = vec![libc::AF_INET as u8, row[1], 0, 0];
        payload.extend_from_slice(&index.to_ne_bytes());
        put_attr(&mut payload, IFA_LOCAL, &[a, b, c, d]);
        match request(RTM_DELADDR, NLM_F_ACK, &payload) {
            // It went with the first address of its network.
            Err(e) if e.raw_os_error() != Some(libc::EADDRNOTAVAIL) => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Add or replace a route. Without a `name` the gateway's network decides on
/// the interface.
pub fn add_route(name: Option<&str>, route: &Route) -> io::Result<()> {
    let (family, to) = family_and_bytes(route.to.0);
    let scope = if route.via.is_none() && route.to.0.is_ipv4() {
        RT_SCOPE_LINK
    } else {
        0
    };
    let mut payload = vec![
        family,
        route.to.1,
        0,
        0,
        RT_TABLE_MAIN,
        RTPROT_STATIC,
        scope,
        RTN_UNICAST,
    ];
    let flags = if route.on_link { RTNH_F_ONLINK } else { 0 };
    payload.extend_from_slice(&flags.to_ne_bytes());
    if route.to.1 > 0 {
        put_attr(&mut payload, RTA_DST, &to);
    }
    if let Some(via) = route.via {
        put_attr(&mut payload, RTA_GATEWAY, &family_and_bytes(via).1);
    }
    if let Some(name) = name {
        put_attr(&mut payload, RTA_OIF, &index(name)?.to_ne_bytes());
    }
    if let Some(metric) = route.metric {
        put_attr(&mut payload, RTA_PRIORITY, &metric.to_ne_bytes());
    }
    let flags = NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE;
    request(RTM_NEWROUTE, flags, &payload).map(|_| ())
}

/// struct ifreq: the name, then a union.
fn ifreq(name: &str, value: &[u8]) -> io::Result<[u8; 40]> {
    if name.is_empty() || name.len() > 15 || name.contains(['/', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{name}' is not an interface name"),
        ));
    }
    let mut request = [0u8; 40];
    request[..name.len()].copy_from_slice(name.as_bytes());
    request[16..16 + value.len()].copy_from_slice(value);
    Ok(request)
}

fn ioctl(request: libc::Ioctl, ifreq: &mut [u8; 40]) -> io::Result<()> {
    let fd = socket(libc::AF_INET, libc::SOCK_DGRAM)?;
    checked(unsafe { libc::ioctl(fd.as_raw_fd(), request, ifreq.as_mut_ptr()) }).map(|_| ())
}

pub fn set_up(name: &str, up: bool) -> io::Result<()> {
    let mut request = ifreq(name, &[])?;
    ioctl(SIOCGIFFLAGS, &mut request)?;
    let flags = u16::from_ne_bytes([request[16], request[17]]);
    let flags = if up { flags | IFF_UP } else { flags & !IFF_UP };
    ioctl(SIOCSIFFLAGS, &mut ifreq(name, &flags.to_ne_bytes())?)
}

pub fn set_mtu(name: &str, mtu: u32) -> io::Result<()> {
    ioctl(SIOCSIFMTU, &mut ifreq(name, &mtu.to_ne_bytes())?)
}

/// The interface has to be down for these two.
pub fn set_mac(name: &str, mac: [u8; 6]) -> io::Result<()> {
    let mut value = libc::ARPHRD_ETHER.to_ne_bytes().to_vec();
    value.extend_from_slice(&mac);
    ioctl(SIOCSIFHWADDR, &mut ifreq(name, &value)?)
}

pub fn rename(name: &str, new: &str) -> io::Result<()> {
    ifreq(new, &[])?;
    ioctl(SIOCSIFNAME, &mut ifreq(name, new.as_bytes())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_round_trip() {
        let mut message = Vec::new();
        put_attr(&mut message, 1, &[9]);
        put_attr(&mut message, 2, &[1, 2, 3, 4]);
        assert_eq!(message.len(), 16);
        assert_eq!(attr(&message, 1), Some([9].as_slice()));
        assert_eq!(attr(&message, 2), Some([1, 2, 3, 4].as_slice()));
        assert_eq!(attr(&message, 3), None);
        assert_eq!(attr(&[255, 0, 1, 0], 1), None);
    }

    #[test]
    fn the_kernel_lists_loopback() {
        let rows = request(RTM_GETADDR, NLM_F_DUMP, &[2, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let lo = rows.iter().any(|row| attr(&row[8..], IFA_LOCAL) == Some(&[127, 0, 0, 1]));
        assert!(lo, "{rows:?}");
        assert!(index("lo").is_ok());
    }

    #[test]
    fn interface_names() {
        assert!(ifreq("eth0", &[]).is_ok());
        for bad in ["", "a/b", "sixteen-letters-"] {
            assert!(ifreq(bad, &[]).is_err(), "{bad}");
        }
    }
}
