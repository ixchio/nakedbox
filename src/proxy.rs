//! The box's only door to the internet.
//!
//! QEMU starts `nakedbox __proxy RUNDIR` for every connection the box opens to
//! 10.0.2.100:3128, with the connection as stdin and stdout. This speaks plain
//! HTTP proxy (CONNECT for https, absolute URLs for http), refuses anything on
//! your computer or your home network, and writes every request to the log.

use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::io::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The door's own name, for the box (a .invalid name can never be a real site).
pub const DOOR_HOST: &str = "nakedbox.invalid";

/// Certificates to hand to a box: those in NAKEDBOX_CA, or else the ones in SSL_CERT_FILE
/// that are not public roots (a company proxy that looks inside https signs with those, and
/// programs in the box would otherwise refuse every https site). NAKEDBOX_CA=off hands none.
pub fn extra_ca_pem() -> Option<&'static str> {
    static PEM: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PEM.get_or_init(|| {
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        let own = std::env::var("NAKEDBOX_CA").ok().filter(|v| !v.is_empty());
        if matches!(own.as_deref(), Some("off" | "none" | "0")) {
            return None;
        }
        let path = own.clone().or_else(|| std::env::var("SSL_CERT_FILE").ok().filter(|v| !v.is_empty()))?;
        let public: std::collections::HashSet<(&[u8], &[u8])> =
            webpki_roots::TLS_SERVER_ROOTS.iter().map(|t| (t.subject.as_ref(), t.subject_public_key_info.as_ref())).collect();
        let mut out = String::new();
        for c in CertificateDer::pem_file_iter(&path).ok()?.flatten() {
            let keep = own.is_some()
                || webpki::anchor_from_trusted_cert(&c).map(|t| !public.contains(&(t.subject.as_ref(), t.subject_public_key_info.as_ref()))).unwrap_or(false);
            if keep {
                out.push_str(&pem(&c));
            }
        }
        (!out.is_empty()).then_some(out)
    })
    .as_deref()
}

fn pem(der: &[u8]) -> String {
    let b = crate::b64(der);
    let mut s = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in b.as_bytes().chunks(64) {
        s.push_str(std::str::from_utf8(line).unwrap_or(""));
        s.push('\n');
    }
    s.push_str("-----END CERTIFICATE-----\n");
    s
}

/// Put the certificates where this box's door finds them. True when there are any.
pub fn write_extra_ca(rundir: &Path) -> bool {
    match extra_ca_pem() {
        Some(p) => fs::write(rundir.join("ca.pem"), p).is_ok(),
        None => false,
    }
}

pub fn blocked_ip(ip: &IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            if o[0] == 10 && o[1] == 0 && o[2] == 2 {
                Some("your computer, seen from inside the box")
            } else if v.is_loopback() {
                Some("your computer (loopback)")
            } else if v.is_private() {
                Some("your home or office network")
            } else if v.is_link_local() {
                Some("link-local or cloud metadata address")
            } else if o[0] == 100 && (o[1] & 0xc0) == 64 {
                Some("carrier/VPN network (100.64.0.0/10)")
            } else if v.is_unspecified() || o[0] == 0 {
                Some("unspecified address")
            } else if v.is_multicast() || v.is_broadcast() || o[0] >= 240 {
                Some("multicast or reserved address")
            } else {
                None
            }
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            if v.is_loopback() || v.is_unspecified() {
                Some("your computer (loopback)")
            } else if (s[0] & 0xfe00) == 0xfc00 {
                Some("private IPv6 network")
            } else if (s[0] & 0xffc0) == 0xfe80 {
                Some("link-local IPv6 address")
            } else if let Some(v4) = v.to_ipv4_mapped() {
                blocked_ip(&IpAddr::V4(v4))
            } else {
                None
            }
        }
    }
}

fn allowed_by_policy(allow: &[String], host: &str, port: u16) -> bool {
    let host = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    allow.iter().any(|a| {
        let a = a.trim().to_ascii_lowercase();
        match a.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() && !h.contains(':') => h == host && p.parse::<u16>().ok() == Some(port),
            _ => a == host,
        }
    })
}

fn no_proxy_match(host: &str) -> bool {
    let np = std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")).unwrap_or_default();
    let host = host.to_ascii_lowercase();
    np.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).any(|e| {
        if e == "*" {
            return true;
        }
        let e = e.trim_start_matches("*.").trim_start_matches('.');
        host == e || host.ends_with(&format!(".{e}"))
    })
}

pub struct Upstream {
    pub addr: String,
    pub auth: Option<String>,
}

/// Your own proxy, when this computer reaches the internet through one (HTTPS_PROXY).
pub fn upstream_for(host: &str) -> Option<Upstream> {
    if no_proxy_match(host) {
        return None;
    }
    let raw = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))?;
    let rest = raw.strip_prefix("http://").unwrap_or(&raw);
    let rest = rest.trim_end_matches('/');
    let (auth, hp) = match rest.rsplit_once('@') {
        Some((a, h)) => (Some(crate::b64(a.as_bytes())), h.to_string()),
        None => (None, rest.to_string()),
    };
    let hp = if hp.contains(':') { hp } else { format!("{hp}:80") };
    Some(Upstream { addr: hp, auth })
}

fn read_head(s: &mut UnixStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut b = [0u8; 4096];
    loop {
        let n = s.read(&mut b)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"));
        }
        buf.extend_from_slice(&b[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(i + 4);
            return Ok((buf, rest));
        }
        if buf.len() > 32 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "request too big"));
        }
    }
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn log(rundir: &Path, v: Value) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(rundir.join("net.jsonl")) {
        let _ = writeln!(f, "{v}");
    }
}

/// Connect to host:port directly or through the upstream proxy, after the safety checks.
fn dial(host: &str, port: u16, allow: &[String]) -> Result<(TcpStream, String), String> {
    let norm = host.trim_matches(|c| c == '[' || c == ']').trim_end_matches('.').to_ascii_lowercase();
    let bare = norm.as_str();
    if bare.is_empty() {
        return Err("empty host name".into());
    }
    let explicitly = allowed_by_policy(allow, bare, port);
    let lower = bare.to_string();
    if !explicitly
        && (lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") || lower.ends_with(".internal") || lower.ends_with(".lan") || lower.ends_with(".home.arpa"))
    {
        return Err(format!("{bare} is a local name (your computer or network)"));
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if let Some(why) = blocked_ip(&ip) {
            if !explicitly {
                return Err(format!("{bare} is {why}"));
            }
        }
    }
    let to = Duration::from_secs(15);
    if let Some(up) = upstream_for(bare) {
        // When the name resolves here, still refuse private answers.
        if let Ok(addrs) = (bare, port).to_socket_addrs() {
            for a in addrs {
                if let Some(why) = blocked_ip(&a.ip()) {
                    if !explicitly {
                        return Err(format!("{bare} points to {} ({why})", a.ip()));
                    }
                }
            }
        }
        let ua: SocketAddr = up.addr.to_socket_addrs().map_err(|e| format!("upstream proxy: {e}"))?.next().ok_or("upstream proxy has no address")?;
        let mut s = TcpStream::connect_timeout(&ua, to).map_err(|e| format!("upstream proxy: {e}"))?;
        let target = if bare.contains(':') { format!("[{bare}]:{port}") } else { format!("{bare}:{port}") };
        let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
        if let Some(a) = &up.auth {
            req.push_str(&format!("Proxy-Authorization: Basic {a}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        s.set_read_timeout(Some(Duration::from_secs(60))).ok();
        while !head.ends_with(b"\r\n\r\n") {
            let n = s.read(&mut b).map_err(|e| format!("upstream proxy: {e}"))?;
            if n == 0 || head.len() > 16384 {
                return Err("upstream proxy closed".into());
            }
            head.push(b[0]);
        }
        s.set_read_timeout(None).ok();
        let line = String::from_utf8_lossy(&head);
        let code = line.split_whitespace().nth(1).unwrap_or("");
        if code != "200" {
            return Err(format!("upstream proxy said {}", line.lines().next().unwrap_or("")));
        }
        return Ok((s, "via upstream proxy".into()));
    }
    let addrs: Vec<SocketAddr> = (bare, port).to_socket_addrs().map_err(|e| format!("cannot find {bare}: {e}"))?.collect();
    let mut last = format!("cannot find {bare}");
    for a in addrs {
        if let Some(why) = blocked_ip(&a.ip()) {
            if !explicitly {
                last = format!("{bare} points to {} ({why})", a.ip());
                continue;
            }
        }
        match TcpStream::connect_timeout(&a, to) {
            Ok(s) => return Ok((s, a.ip().to_string())),
            Err(e) => last = format!("{a}: {e}"),
        }
    }
    Err(last)
}

fn pipe(mut from: impl Read, mut to: impl Write, count: Arc<AtomicU64>) {
    let mut b = vec![0u8; 32 * 1024];
    loop {
        match from.read(&mut b) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&b[..n]).is_err() {
                    break;
                }
                count.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }
}

pub fn conn(rundir: &str) {
    let rundir = Path::new(rundir);
    // stdin, stdout and stderr are all the same socket to the box.
    let mut guest = unsafe { UnixStream::from_raw_fd(0) };
    let allow: Vec<String> = fs::read_to_string(rundir.join("policy.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["allow"].as_array().cloned())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let t0 = Instant::now();
    let Ok((head, body)) = read_head(&mut guest) else { return };
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("").to_string();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    let deny = |guest: &mut UnixStream, why: &str, host: &str, port: u16, url: &str| {
        let body = format!("nakedbox blocked this request: {why}\n");
        let _ = guest.write_all(format!("HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
        log(rundir, json!({"t": now_secs(), "method": method, "host": host, "port": port, "url": url, "allowed": false, "reason": why}));
    };
    let (host, port, url, connect) = if method.eq_ignore_ascii_case("CONNECT") {
        let (h, p) = match target.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().unwrap_or(443)),
            None => (target.clone(), 443),
        };
        (h, p, String::new(), true)
    } else {
        let tls = target.starts_with("https://");
        let Some(rest) = target.strip_prefix("http://").or_else(|| target.strip_prefix("https://")) else {
            deny(&mut guest, "only http:// and https:// are allowed through the box's door", "", 0, &target);
            return;
        };
        let (hp, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (h, p) = match hp.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap_or(80)),
            _ => (hp.to_string(), if tls { 443 } else { 80 }),
        };
        let _ = path;
        (h, p, target.clone(), false)
    };
    if host.trim_end_matches('.').eq_ignore_ascii_case(DOOR_HOST) {
        // the door's own page: certificates the box should trust (asked for once, at boot)
        let (code, body) = match fs::read(rundir.join("ca.pem")) {
            Ok(b) => ("200 OK", b),
            Err(_) => ("404 Not Found", b"no extra certificates\n".to_vec()),
        };
        let _ = guest.write_all(format!("HTTP/1.1 {code}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
        let _ = guest.write_all(&body);
        log(rundir, json!({"t": now_secs(), "method": method, "host": host, "port": port, "url": url, "allowed": true, "via": "the door itself", "down": body.len()}));
        return;
    }
    let https_origin = !connect && target.starts_with("https://");
    let (mut remote, via) = match dial(&host, port, &allow) {
        Ok(x) => x,
        Err(why) => {
            deny(&mut guest, &why, &host, port, &url);
            return;
        }
    };
    if connect {
        let _ = guest.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
    } else {
        // Plain http (or https that the box asked us to fetch): send the request on in origin form.
        let path = {
            let rest = target.strip_prefix("http://").or_else(|| target.strip_prefix("https://")).unwrap_or("");
            rest.find('/').map(|i| rest[i..].to_string()).unwrap_or_else(|| "/".into())
        };
        let mut out = format!("{method} {path} {version}\r\n");
        for l in lines {
            if l.is_empty() {
                continue;
            }
            let lower = l.to_ascii_lowercase();
            if lower.starts_with("proxy-") || lower.starts_with("connection:") || lower.starts_with("keep-alive:") {
                continue;
            }
            out.push_str(l);
            out.push_str("\r\n");
        }
        out.push_str("Connection: close\r\n\r\n");
        if https_origin {
            let (up, down, err) = fetch_tls(&host, remote, out.as_bytes(), &body, &mut guest, &text);
            if let Some(e) = &err {
                let msg = format!("nakedbox could not fetch this https page: {e}\n");
                if down == 0 {
                    let _ = guest.write_all(format!("HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}", msg.len()).as_bytes());
                }
            }
            log(rundir, json!({"t": now_secs(), "method": method, "host": host, "port": port, "url": url, "allowed": true, "via": via,
                "tls_by_door": true, "up": up, "down": down, "error": err, "ms": t0.elapsed().as_millis() as u64}));
            return;
        }
        if remote.write_all(out.as_bytes()).is_err() {
            return;
        }
    }
    let up = Arc::new(AtomicU64::new(0));
    let down = Arc::new(AtomicU64::new(0));
    if !body.is_empty() {
        let _ = remote.write_all(&body);
        up.fetch_add(body.len() as u64, Ordering::Relaxed);
    }
    let g2 = guest.try_clone();
    let r2 = remote.try_clone();
    if let (Ok(g2), Ok(r2)) = (g2, r2) {
        let upc = up.clone();
        let t = std::thread::spawn(move || {
            pipe(&g2, &r2, upc);
            let _ = r2.shutdown(Shutdown::Write);
        });
        pipe(&remote, &guest, down.clone());
        let _ = guest.shutdown(Shutdown::Write);
        let _ = t.join();
    }
    log(
        rundir,
        json!({"t": now_secs(), "method": method, "host": host, "port": port, "url": url, "allowed": true, "via": via,
               "up": up.load(Ordering::Relaxed), "down": down.load(Ordering::Relaxed), "ms": t0.elapsed().as_millis() as u64}),
    );
}


/// The box asked for an https:// address in plain form (busybox wget does this):
/// make the TLS connection here, checking the certificate, and pass the bytes on.
fn fetch_tls(host: &str, tcp: TcpStream, head: &[u8], body: &[u8], guest: &mut UnixStream, raw_head: &str) -> (u64, u64, Option<String>) {
    let name = match rustls::pki_types::ServerName::try_from(host.trim_end_matches('.').to_string()) {
        Ok(n) => n,
        Err(e) => return (0, 0, Some(format!("bad host name: {e}"))),
    };
    let conn = match rustls::ClientConnection::new(crate::http::tls_config(), name) {
        Ok(c) => c,
        Err(e) => return (0, 0, Some(e.to_string())),
    };
    tcp.set_read_timeout(Some(Duration::from_secs(120))).ok();
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let mut up = 0u64;
    if let Err(e) = tls.write_all(head) {
        return (0, 0, Some(e.to_string()));
    }
    up += head.len() as u64;
    // Send the request body (Content-Length) before reading the answer.
    let want: u64 = raw_head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    if !body.is_empty() {
        if tls.write_all(body).is_err() {
            return (up, 0, Some("upload failed".into()));
        }
        up += body.len() as u64;
    }
    let mut left = want.saturating_sub(body.len() as u64);
    let mut b = vec![0u8; 32 * 1024];
    while left > 0 {
        let cap = left.min(b.len() as u64) as usize;
        let n = match guest.read(&mut b[..cap]) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if tls.write_all(&b[..n]).is_err() {
            return (up, 0, Some("upload failed".into()));
        }
        up += n as u64;
        left -= n as u64;
    }
    let _ = tls.flush();
    let mut down = 0u64;
    loop {
        match tls.read(&mut b) {
            Ok(0) => break,
            Ok(n) => {
                if guest.write_all(&b[..n]).is_err() {
                    break;
                }
                down += n as u64;
            }
            Err(e) => {
                // Servers often close without a TLS goodbye after Connection: close.
                if down > 0 && e.kind() == io::ErrorKind::UnexpectedEof {
                    break;
                }
                return (up, down, Some(e.to_string()));
            }
        }
    }
    let _ = guest.shutdown(Shutdown::Write);
    (up, down, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_local_and_private_addresses() {
        for ip in ["127.0.0.1", "10.0.2.2", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "fe80::1", "fd00::1", "::ffff:192.168.1.1"] {
            assert!(blocked_ip(&ip.parse().unwrap()).is_some(), "{ip} should be blocked");
        }
        for ip in ["1.1.1.1", "151.101.0.223", "8.8.8.8", "2606:4700::1111"] {
            assert!(blocked_ip(&ip.parse().unwrap()).is_none(), "{ip} should be allowed");
        }
    }

    #[test]
    fn allow_list_matches_host_and_port() {
        let allow = vec!["localhost:3000".to_string(), "192.168.1.5".to_string()];
        assert!(allowed_by_policy(&allow, "localhost", 3000));
        assert!(!allowed_by_policy(&allow, "localhost", 3001));
        assert!(allowed_by_policy(&allow, "192.168.1.5", 80));
        assert!(!allowed_by_policy(&allow, "192.168.1.6", 80));
    }

    #[test]
    fn local_names_are_refused() {
        for h in ["localhost", "localhost.", "printer.local", "db.internal", "LOCALHOST", "127.0.0.1", "[::1]"] {
            assert!(dial(h, 80, &[]).is_err(), "{h} should be refused");
        }
    }
}
