//! A minimal HTTP/1.1 client: plain `http://`, one request per connection.
//! It serves EC2's metadata service and NoCloud seeds, so that no HTTP or TLS
//! dependency is needed.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const MAX_RESPONSE: usize = 16 << 20;
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, PartialEq)]
pub struct Response {
    pub code: u16,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Url {
    /// Host name or address, an IPv6 address without its brackets.
    pub host: String,
    pub port: u16,
    /// Path and query, always starting with '/'.
    pub path: String,
}

impl Url {
    pub fn parse(url: &str) -> Result<Url, String> {
        let bad = |why: &str| format!("{url}: {why}");
        if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(bad("a URL has no spaces or control characters"));
        }
        let (scheme, rest) = url.split_once("://").ok_or_else(|| bad("not a URL"))?;
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(bad("only http:// is available (there is no TLS here)"));
        }
        let rest = rest.split('#').next().unwrap_or("");
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if authority.contains('@') {
            return Err(bad("a user name in the URL is not accepted"));
        }
        let (host, port) = match authority.strip_prefix('[') {
            Some(v6) => {
                let (host, after) = v6.split_once(']').ok_or_else(|| bad("no closing ']'"))?;
                match after.strip_prefix(':') {
                    Some(port) => (host, Some(port)),
                    None if after.is_empty() => (host, None),
                    None => return Err(bad("bad address")),
                }
            }
            None => match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            },
        };
        if host.is_empty() {
            return Err(bad("no host"));
        }
        let port = match port {
            None | Some("") => 80,
            Some(p) => p.parse().map_err(|_| bad("bad port"))?,
        };
        let path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        Ok(Url {
            host: host.to_string(),
            port,
            path,
        })
    }

    fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == 80 {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// Where a `Location` header seen at this URL points.
    fn join(&self, location: &str) -> Result<Url, String> {
        let authority = self.authority();
        let path = self.path.split('?').next().unwrap_or("/");
        let absolute = if location.contains("://") {
            location.to_string()
        } else if location.starts_with("//") {
            format!("http:{location}")
        } else if location.starts_with('/') {
            format!("http://{authority}{location}")
        } else {
            let dir = &path[..=path.rfind('/').unwrap_or(0)];
            format!("http://{authority}{dir}{location}")
        };
        Url::parse(&absolute)
    }
}

/// GET `url`, following redirects. `timeout` holds for each request.
pub fn get(url: &str, timeout: Duration) -> Result<Response, String> {
    let mut url = Url::parse(url)?;
    for _ in 0..=MAX_REDIRECTS {
        let addrs: Vec<SocketAddr> = (url.host.as_str(), url.port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve {}: {e}", url.host))?
            .collect();
        let response = request(&addrs, &url.authority(), "GET", &url.path, &[], timeout)?;
        match (response.code, &response.location) {
            (301 | 302 | 303 | 307 | 308, Some(location)) => url = url.join(location)?,
            _ => return Ok(response),
        }
    }
    Err(format!("more than {MAX_REDIRECTS} redirects"))
}

/// One request to the first of `addrs` that accepts the connection.
pub fn request(
    addrs: &[SocketAddr],
    host: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<Response, String> {
    let deadline = Instant::now() + timeout;
    let mut failure = "no address".to_string();
    let mut connected = None;
    for addr in addrs {
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(e) => failure = format!("connect to {addr}: {e}"),
        }
    }
    let mut stream = connected.ok_or(failure)?;
    stream.set_write_timeout(Some(timeout)).ok();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("send: {e}"))?;

    // The deadline bounds the whole answer, not each read of it.
    let mut raw = Vec::new();
    let mut buf = [0u8; 16 << 10];
    while !complete(&raw) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("recv: timed out".into());
        }
        stream.set_read_timeout(Some(left)).ok();
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("recv: {e}")),
        }
        if raw.len() > MAX_RESPONSE {
            return Err(format!("the answer is over {} MiB", MAX_RESPONSE >> 20));
        }
    }
    parse_response(&raw)
}

struct Head {
    code: u16,
    location: Option<String>,
    length: Option<usize>,
    chunked: bool,
    /// Where the body starts.
    body: usize,
}

/// The status line and headers, or None while they are not all there.
fn parse_head(raw: &[u8]) -> Result<Option<Head>, String> {
    let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&raw[..sep]);
    let mut lines = text.lines();
    let status_line = lines.next().ok_or("empty http response")?;
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line: {status_line}"))?;
    let mut head = Head {
        code,
        location: None,
        length: None,
        chunked: false,
        body: sep + 4,
    };
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "location" => head.location = Some(value.to_string()),
            "content-length" => {
                let n = value
                    .parse()
                    .map_err(|_| format!("bad content-length '{value}'"))?;
                head.length = Some(n);
            }
            "transfer-encoding" => {
                head.chunked = value.to_ascii_lowercase().contains("chunked");
            }
            _ => {}
        }
    }
    Ok(Some(head))
}

/// Whether the answer is all there, for a server that keeps the connection.
/// A chunked answer ends with the connection.
fn complete(raw: &[u8]) -> bool {
    match parse_head(raw) {
        Ok(Some(h)) if !h.chunked => h.length.is_some_and(|n| raw.len() - h.body >= n),
        _ => false,
    }
}

fn parse_response(raw: &[u8]) -> Result<Response, String> {
    let head = parse_head(raw)?.ok_or("malformed http response")?;
    let body = &raw[head.body..];
    let body = if head.chunked {
        dechunk(body)?
    } else {
        match head.length {
            // Half a cloud-config can still be valid YAML, so never use one.
            Some(n) if body.len() < n => {
                return Err(format!("truncated: {} of {n} bytes", body.len()));
            }
            Some(n) => body[..n].to_vec(),
            None => body.to_vec(),
        }
    };
    Ok(Response {
        code: head.code,
        location: head.location,
        body,
    })
}

fn dechunk(mut b: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let nl = b
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("truncated chunk header")?;
        let line = String::from_utf8_lossy(&b[..nl]);
        let digits = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(digits, 16)
            .map_err(|e| format!("bad chunk size '{line}': {e}"))?;
        b = &b[nl + 2..];
        if size == 0 {
            return Ok(out);
        }
        if size > MAX_RESPONSE || b.len() < size + 2 {
            return Err("truncated chunk body".into());
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

/// A server for tests: it answers each path with what `answers` lists for it,
/// one after the other, and the last one again and again.
#[cfg(test)]
pub fn test_server(answers: Vec<(&'static str, Vec<String>)>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut answers = answers;
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut req = Vec::new();
            let mut byte = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                req.push(byte[0]);
            }
            let req = String::from_utf8_lossy(&req).into_owned();
            let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
            let answer = match answers.iter_mut().find(|(p, _)| *p == path) {
                Some((_, list)) if list.len() > 1 => list.remove(0),
                Some((_, list)) => list[0].clone(),
                None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            };
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    base
}

#[cfg(test)]
pub fn test_ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_content_length_response() {
        let raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello";
        let r = parse_response(raw).unwrap();
        assert_eq!((r.code, r.body.as_slice()), (200, b"hello".as_slice()));
        assert!(complete(raw));
        assert!(!complete(&raw[..raw.len() - 1]));
    }

    #[test]
    fn parse_404_response() {
        let r = parse_response(b"HTTP/1.1 404 Not Found\r\n\r\n").unwrap();
        assert_eq!(r.code, 404);
        assert!(r.body.is_empty());
    }

    #[test]
    fn parse_chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse_response(raw).unwrap().body, b"hello world");
    }

    #[test]
    fn rejects_truncated_and_garbage() {
        assert!(dechunk(b"5\r\nhel").is_err());
        assert!(dechunk(b"zz\r\n").is_err());
        assert!(dechunk(b"ffffffffffffffff\r\nx").is_err());
        assert!(parse_response(b"not http").is_err());
        assert!(parse_response(b"HTTP/1.1 abc\r\n\r\n").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nhalf").is_err());
    }

    #[test]
    fn urls() {
        let u = Url::parse("http://forge.example/seeds/a/").unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.path.as_str()),
            ("forge.example", 80, "/seeds/a/")
        );
        let u = Url::parse("http://10.0.2.2:8080?f=user-data").unwrap();
        assert_eq!((u.port, u.path.as_str()), (8080, "/?f=user-data"));
        let u = Url::parse("http://[fd00::1]:81/x").unwrap();
        assert_eq!((u.host.as_str(), u.port), ("fd00::1", 81));
        assert_eq!(u.authority(), "[fd00::1]:81");
        for bad in [
            "https://x/",
            "ftp://x/",
            "/x",
            "http:///x",
            "http://a@b/",
            "http://h:port/",
            "http://h/a b",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn redirect_targets() {
        let u = Url::parse("http://h:81/a/b?q=1").unwrap();
        let to = |l: &str| {
            let u = u.join(l).unwrap();
            format!("{}{}", u.authority(), u.path)
        };
        assert_eq!(to("http://other/x"), "other/x");
        assert_eq!(to("//other/x"), "other/x");
        assert_eq!(to("/x"), "h:81/x");
        assert_eq!(to("c"), "h:81/a/c");
        assert!(u.join("https://other/x").is_err());
    }

    #[test]
    fn get_follows_a_redirect() {
        let moved = "HTTP/1.1 302 Found\r\nLocation: /new\r\nContent-Length: 0\r\n\r\n";
        let base = test_server(vec![
            ("/old", vec![moved.to_string()]),
            ("/new", vec![test_ok("here")]),
            (
                "/loop",
                vec!["HTTP/1.1 301 Moved\r\nLocation: /loop\r\nContent-Length: 0\r\n\r\n".into()],
            ),
        ]);
        let wait = Duration::from_secs(5);
        assert_eq!(get(&format!("{base}/old"), wait).unwrap().body, b"here");
        assert_eq!(get(&format!("{base}/none"), wait).unwrap().code, 404);
        assert!(get(&format!("{base}/loop"), wait).is_err());
    }
}
