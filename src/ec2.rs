//! EC2 instance-metadata-service (IMDS) datasource.
//!
//! Talks plain HTTP/1.1 to 169.254.169.254. IMDSv2 (session token) is tried first; if the
//! token request is answered but refused, falls back to IMDSv1.

use crate::datasource::Seed;
use crate::http;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(2);

fn imds_addr() -> SocketAddr {
    SocketAddr::from(([169, 254, 169, 254], 80))
}

/// Try to fetch a seed from IMDS, retrying until `total_wait` has elapsed or
/// `cancel` is set. Returns None if the service never becomes reachable
/// (i.e. not on EC2).
pub fn fetch(total_wait: Duration, cancel: &AtomicBool) -> Option<Seed> {
    let deadline = Instant::now() + total_wait;
    loop {
        if let Some(seed) = attempt() {
            return Some(seed);
        }
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn attempt() -> Option<Seed> {
    let token = match request(
        "PUT",
        "/latest/api/token",
        &[
            ("X-aws-ec2-metadata-token-ttl-seconds", "21600"),
            ("Content-Length", "0"),
        ],
    ) {
        Ok((200, body)) => Some(String::from_utf8_lossy(&body).trim().to_string()),
        // IMDS answered but refused the token request: fall back to IMDSv1.
        Ok(_) => None,
        // Nothing listening — not EC2 (or network not up yet).
        Err(_) => return None,
    };
    let token = token.as_deref();

    let instance_id = get("/latest/meta-data/instance-id", token)?;
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return None;
    }
    let mut meta_data = format!("instance-id: {instance_id}\n");
    if let Some(h) = get("/latest/meta-data/local-hostname", token) {
        let h = h.trim();
        if !h.is_empty() {
            meta_data.push_str(&format!("local-hostname: {h}\n"));
        }
    }
    let user_data = get("/latest/user-data", token);
    Some(Seed {
        source: format!(
            "ec2-imds{} (169.254.169.254)",
            if token.is_some() { "v2" } else { "v1" }
        ),
        meta_data,
        user_data,
        ..Default::default()
    })
}

fn get(path: &str, token: Option<&str>) -> Option<String> {
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(t) = token {
        headers.push(("X-aws-ec2-metadata-token", t));
    }
    match request("GET", path, &headers) {
        Ok((200, body)) => Some(String::from_utf8_lossy(&body).into_owned()),
        _ => None,
    }
}

fn request(method: &str, path: &str, headers: &[(&str, &str)]) -> Result<(u16, Vec<u8>), String> {
    http::request(
        &[imds_addr()],
        "169.254.169.254",
        method,
        path,
        headers,
        TIMEOUT,
    )
    .map(|r| (r.code, r.body))
}
