//! The box's only door to the internet.
//!
//! A box has no network card. A program in it connects to 10.0.2.100:3128, an address
//! inside the box itself; nakedboxd carries that connection over the box's network line to
//! nakedbox here (see mux.rs), and each one lands in `conn`. This speaks plain HTTP proxy
//! (CONNECT for https, absolute URLs for http), refuses anything on your computer or your
//! home network, keeps to the box's list of sites when it has one, and writes every request
//! to the log. It runs in nakedbox itself, never in QEMU.

use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
            } else if o == [168, 63, 129, 16] {
                // looks like any public address, but on Azure it is the machine's own host
                Some("cloud host address (Azure)")
            } else if (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2)) || (o[0] == 198 && (o[1] & 0xfe) == 18) || (o[0] == 198 && o[1] == 51 && o[2] == 100) || (o[0] == 203 && o[1] == 0 && o[2] == 113) {
                // (192.0.0.192 is a metadata address on Oracle's cloud)
                Some("reserved address, not part of the internet")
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
            } else if (s[0] & 0xffc0) == 0xfec0 {
                Some("site-local IPv6 address")
            } else if (s[0] & 0xff00) == 0xff00 {
                Some("multicast address")
            } else if let Some(v4) = v.to_ipv4_mapped() {
                blocked_ip(&IpAddr::V4(v4))
            } else if s[..6] == [0, 0, 0, 0, 0, 0] || (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0]) {
                // an IPv4 address written the old way (::a.b.c.d) or through a NAT64 gateway
                let v4 = std::net::Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
                blocked_ip(&IpAddr::V4(v4))
            } else if s[0] == 0x2002 {
                // 6to4: the IPv4 address sits right after the prefix
                let v4 = std::net::Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
                blocked_ip(&IpAddr::V4(v4))
            } else if s[..3] == [0x64, 0xff9b, 1] || s[..4] == [0x100, 0, 0, 0] || s[..2] == [0x2001, 0] || s[..2] == [0x2001, 0xdb8] || (s[0] & 0xfff0) == 0x3ff0 || s[0] == 0x5f00 {
                // local NAT64, discard, Teredo tunnels, documentation, segment routing
                Some("reserved address, not part of the internet")
            } else {
                None
            }
        }
    }
}

/// This computer's own addresses. A server's can be public ones, and so are most home
/// computers' IPv6 addresses, so the ranges above do not cover them.
fn own_addresses() -> Vec<IpAddr> {
    let mut v = vec![];
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return v;
        }
        let mut i = list;
        while !i.is_null() {
            let a = (*i).ifa_addr;
            if !a.is_null() {
                match (*a).sa_family as i32 {
                    libc::AF_INET => v.push(IpAddr::V4(u32::from_be((*(a as *const libc::sockaddr_in)).sin_addr.s_addr).into())),
                    libc::AF_INET6 => v.push(IpAddr::V6((*(a as *const libc::sockaddr_in6)).sin6_addr.s6_addr.into())),
                    _ => {}
                }
            }
            i = (*i).ifa_next;
        }
        libc::freeifaddrs(list);
    }
    v
}

/// Is this one of `own` addresses, or (IPv6) one of its neighbours? Every device in a home
/// has a public IPv6 address with the same first half.
fn own_or_near(ip: &IpAddr, own: &[IpAddr]) -> Option<&'static str> {
    let ip = match ip {
        IpAddr::V6(v) => v.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(*ip),
        _ => *ip,
    };
    if own.contains(&ip) {
        return Some("this computer's own address");
    }
    let IpAddr::V6(v) = ip else { return None };
    let near = own.iter().any(|o| matches!(o, IpAddr::V6(o) if o.segments()[..4] == v.segments()[..4] && !o.is_loopback()));
    near.then_some("a device on your own network (same IPv6 prefix as this computer)")
}

/// Why the door refuses an address, if it does.
fn refused(ip: &IpAddr) -> Option<&'static str> {
    blocked_ip(ip).or_else(|| own_or_near(ip, &own_addresses()))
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

/// A host and port against a list of sites (the box's --only list). An entry is a name
/// (pypi.org), a name with a port (pypi.org:443), every name under one (*.pythonhosted.org),
/// or a name and everything under it (.pythonhosted.org).
fn on_list(list: &[String], host: &str, port: u16) -> bool {
    let host = host.trim_matches(|c| c == '[' || c == ']').trim_end_matches('.').to_ascii_lowercase();
    list.iter().any(|e| {
        let e = e.trim().to_ascii_lowercase();
        let (name, want_port) = match e.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() && (!h.contains(':') || h.starts_with('[')) => (h.to_string(), p.parse::<u16>().ok()),
            _ => (e.clone(), None),
        };
        let name = name.trim_matches(|c| c == '[' || c == ']').trim_end_matches('.').to_string();
        if name.is_empty() || want_port.map(|p| p != port).unwrap_or(false) {
            return false;
        }
        if let Some(under) = name.strip_prefix("*.") {
            host.len() > under.len() + 1 && host.ends_with(under) && host.as_bytes()[host.len() - under.len() - 1] == b'.'
        } else if let Some(under) = name.strip_prefix('.') {
            host == under || (host.len() > under.len() + 1 && host.ends_with(under) && host.as_bytes()[host.len() - under.len() - 1] == b'.')
        } else {
            host == name
        }
    })
}

/// Is this a plain host name or address, and nothing else? The box writes it, so anything odd
/// in it (a user name, a `#`, a `%`, another address) is refused before anything looks at it.
fn valid_host(h: &str) -> bool {
    if let Some(v6) = h.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        return v6.parse::<std::net::Ipv6Addr>().is_ok();
    }
    !h.is_empty() && h.len() <= 254 && h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// What the door lets through for one box (its run folder's policy.json).
struct Policy {
    /// false: this box has no internet at all
    net: bool,
    /// hosts on your computer or network that this box may reach all the same
    allow: Vec<String>,
    /// when not empty: the only sites this box may reach
    only: Vec<String>,
}

fn policy(rundir: &Path) -> Policy {
    let v = fs::read_to_string(rundir.join("policy.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).unwrap_or(Value::Null);
    let list = |k: &str| v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    // a policy that cannot be read lets nothing through
    Policy { net: v["net"].as_bool().unwrap_or(false), allow: list("allow"), only: list("only") }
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

/// The most the door's log of one box takes on this computer (twice this, with the part
/// before it). The box decides how many requests it makes and how long they are.
const LOG_MAX: u64 = 4 << 20;
const LOG_FIELD: usize = 600;

/// Text from the box, cut to a length that is safe to keep.
fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn log(rundir: &Path, mut v: Value) {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    for k in ["method", "host", "url", "reason", "error"] {
        if let Some(t) = v[k].as_str() {
            if t.len() > LOG_FIELD {
                v[k] = json!(clip(t, LOG_FIELD));
            }
        }
    }
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let p = rundir.join("net.jsonl");
    if fs::metadata(&p).map(|m| m.len() > LOG_MAX).unwrap_or(false) {
        // full: what is there becomes the older part (replacing the one before it)
        let _ = fs::rename(&p, rundir.join("net.jsonl.1"));
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{v}");
    }
}

/// Connect to host:port directly or through the upstream proxy, after the safety checks.
pub fn dial(host: &str, port: u16, allow: &[String]) -> Result<(TcpStream, String), String> {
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
    if port == 25 && !explicitly {
        return Err("port 25 is for mail servers talking to each other (spam sent from a box would come from your address)".into());
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if let Some(why) = refused(&ip) {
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
                if let Some(why) = refused(&a.ip()) {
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
        if let Some(why) = refused(&a.ip()) {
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

/// How long one side may stay silent once the other has said all it had to say.
const LAST_WORDS: Duration = Duration::from_secs(120);

/// Carry what `from` says to `to`, until one of them is done.
///
/// A box has a fixed number of places at the door, so none may be held for nothing. This also
/// ends when `to` has hung up (a site that never answers would otherwise keep the place of a
/// program that is long gone), and when `from` says nothing for `patience` after the other
/// direction ended (`other_done`).
fn pipe<A: AsRawFd, B: AsRawFd>(from: &A, to: &B, count: &AtomicU64, other_done: &AtomicBool, patience: Option<Duration>)
where
    for<'a> &'a A: Read,
    for<'a> &'a B: Write,
{
    let (mut reader, mut writer) = (from, to);
    let mut b = vec![0u8; 32 * 1024];
    let mut silent_since: Option<Instant> = None;
    loop {
        // (asking for nothing still tells when the other end is gone)
        let mut p = [(from.as_raw_fd(), libc::POLLIN), (to.as_raw_fd(), 0)].map(|(fd, events)| libc::pollfd { fd, events, revents: 0 });
        let n = unsafe { libc::poll(p.as_mut_ptr(), 2, 5000) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if p[1].revents != 0 {
            break;
        }
        if p[0].revents == 0 {
            if let (true, Some(patience)) = (other_done.load(Ordering::SeqCst), patience) {
                if silent_since.get_or_insert_with(Instant::now).elapsed() >= patience {
                    break;
                }
            }
            continue;
        }
        silent_since = None;
        match reader.read(&mut b) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if writer.write_all(&b[..n]).is_err() {
                    break;
                }
                count.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }
}

/// One connection from the box. `guest` is the box's end of it.
pub fn conn(rundir: &Path, mut guest: UnixStream) {
    let pol = policy(rundir);
    let allow = &pol.allow;
    let t0 = Instant::now();
    // a connection that never asks for anything does not get to sit here forever
    guest.set_read_timeout(Some(Duration::from_secs(120))).ok();
    let Ok((head, body)) = read_head(&mut guest) else { return };
    guest.set_read_timeout(None).ok();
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
    // A line end inside a line would let the box hide a second header from the checks here.
    if text.replace("\r\n", "").contains(['\r', '\n', '\0']) {
        deny(&mut guest, "that is not a proper http request", "", 0, "");
        return;
    }
    if !valid_host(&host) {
        deny(&mut guest, "that is not a host name", &host, port, &url);
        return;
    }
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
    if !pol.net {
        deny(&mut guest, "this box has no internet (it was started with --no-net)", &host, port, &url);
        return;
    }
    if !pol.only.is_empty() && !on_list(&pol.only, &host, port) && !allowed_by_policy(allow, host.trim_end_matches('.'), port) {
        deny(&mut guest, &format!("{} is not on this box's list of sites (--only)", host.trim_end_matches('.')), &host, port, &url);
        return;
    }
    let https_origin = !connect && target.starts_with("https://");
    let (mut remote, via) = match dial(&host, port, allow) {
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
        let rest = target.strip_prefix("http://").or_else(|| target.strip_prefix("https://")).unwrap_or("");
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        // The Host header always names the site that was asked for (and checked). What the box
        // wrote there is dropped, as HTTP says a proxy must: it could name another site.
        let mut out = format!("{method} {path} {version}\r\nHost: {authority}\r\n");
        for l in lines {
            if l.is_empty() || l.starts_with([' ', '\t']) {
                continue;
            }
            let name = l.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
            if name.starts_with("proxy-") || matches!(name.as_str(), "host" | "connection" | "keep-alive") {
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
        // (first: the box has said all, second: the site has)
        let done = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
        let (upc, done2) = (up.clone(), done.clone());
        let t = std::thread::Builder::new().name("nb-door-up".into()).spawn(move || {
            pipe(&g2, &r2, &upc, &done2[1], Some(LAST_WORDS));
            let _ = r2.shutdown(Shutdown::Write);
            done2[0].store(true, Ordering::SeqCst);
        });
        if let Ok(t) = t {
            // (a program that still waits for its answer may wait as long as it likes; macOS
            // does not tell whether it still does)
            pipe(&remote, &guest, &down, &done[0], if cfg!(target_os = "linux") { None } else { Some(LAST_WORDS) });
            let _ = guest.shutdown(Shutdown::Write);
            done[1].store(true, Ordering::SeqCst);
            let _ = t.join();
        }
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
        for ip in ["127.0.0.1", "10.0.2.2", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "fe80::1", "fd00::1", "::ffff:192.168.1.1",
            // clouds' own addresses: AWS over IPv6, Alibaba, Oracle, Azure
            "fd00:ec2::254", "100.100.100.200", "192.0.0.192", "168.63.129.16", "::ffff:168.63.129.16",
            // not part of the internet
            "198.18.0.1", "192.0.2.1", "198.51.100.7", "203.0.113.9", "2001:db8::1", "64:ff9b:1::a00:1", "2001:0:4136:e378:8000:63bf:3fff:fdd2"] {
            assert!(blocked_ip(&ip.parse().unwrap()).is_some(), "{ip} should be blocked");
        }
        for ip in ["1.1.1.1", "151.101.0.223", "8.8.8.8", "2606:4700::1111", "168.63.129.17", "192.0.1.1", "198.20.0.1", "2001:4860:4860::8888", "2a04:4e42::223"] {
            assert!(blocked_ip(&ip.parse().unwrap()).is_none(), "{ip} should be allowed");
        }
    }

    #[test]
    fn blocks_ipv4_addresses_dressed_up_as_ipv6() {
        for ip in ["::127.0.0.1", "::10.0.0.1", "64:ff9b::7f00:1", "64:ff9b::c0a8:101", "2002:7f00:1::", "2002:c0a8:101::1", "fec0::1", "ff02::1", "::ffff:169.254.169.254"] {
            assert!(blocked_ip(&ip.parse().unwrap()).is_some(), "{ip} should be blocked");
        }
        for ip in ["64:ff9b::808:808", "2002:808:808::1", "2a00:1450:4001::200e"] {
            assert!(blocked_ip(&ip.parse().unwrap()).is_none(), "{ip} should be allowed");
        }
    }

    #[test]
    fn this_computer_and_its_neighbours_are_refused_even_at_public_addresses() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        // a server with a public IPv4 address, at home behind one IPv6 prefix
        let own = [ip("127.0.0.1"), ip("::1"), ip("198.41.0.4"), ip("2a01:4f8:1:2:a00:27ff:fe4e:66a1"), ip("fe80::1")];
        for no in ["198.41.0.4", "::ffff:198.41.0.4", "2a01:4f8:1:2:a00:27ff:fe4e:66a1", "2a01:4f8:1:2::beef"] {
            assert!(own_or_near(&ip(no), &own).is_some(), "{no} should be refused");
        }
        for yes in ["198.41.0.5", "2a01:4f8:1:3::1", "2606:4700::1111", "1.1.1.1"] {
            assert!(own_or_near(&ip(yes), &own).is_none(), "{yes} should be allowed");
        }
        // and the real list has at least the loopback in it
        assert!(own_addresses().iter().any(|a| a.is_loopback()), "{:?}", own_addresses());
    }

    #[test]
    fn the_request_log_has_a_limit() {
        let d = std::env::temp_dir().join(format!("nb-doorlog-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let long = "x".repeat(20_000);
        for i in 0..20_000 {
            log(&d, json!({"n": i, "host": "example.com", "url": format!("http://example.com/{long}"), "allowed": true}));
        }
        let size = |f: &str| fs::metadata(d.join(f)).map(|m| m.len()).unwrap_or(0);
        let (now, before) = (size("net.jsonl"), size("net.jsonl.1"));
        let last = fs::read_to_string(d.join("net.jsonl")).unwrap();
        let _ = fs::remove_dir_all(&d);
        assert!(now > 0 && now <= LOG_MAX + 4096 && before <= LOG_MAX + 4096, "{now} and {before} bytes");
        assert!(last.lines().last().unwrap().contains("\"n\":19999"), "the latest request is always there");
    }

    #[test]
    fn no_place_at_the_door_is_held_for_nothing() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::time::{Duration, Instant};
        let n = AtomicU64::new(0);
        let short = Some(Duration::from_secs(1));
        // the site is silent, and the box's end hangs up: over at once
        if cfg!(target_os = "linux") {
            let ((_site, site2), (guest, program)) = (UnixStream::pair().unwrap(), UnixStream::pair().unwrap());
            let t = Instant::now();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                drop(program);
            });
            pipe(&site2, &guest, &n, &AtomicBool::new(true), None);
            assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        }
        // one side is done and the other says nothing: over after a while, not before
        let ((_site, site2), (guest, _program)) = (UnixStream::pair().unwrap(), UnixStream::pair().unwrap());
        let t = Instant::now();
        pipe(&site2, &guest, &n, &AtomicBool::new(true), short);
        assert!(t.elapsed() >= Duration::from_secs(1) && t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
        // the other side is not done: no hurry
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_secs(7));
                (&_site).write_all(b"at last").unwrap();
                _site.shutdown(Shutdown::Write).unwrap();
            });
            pipe(&site2, &guest, &n, &done, short);
        });
        assert_eq!(n.load(Ordering::SeqCst), 7);
        let mut b = [0u8; 7];
        (&_program).read_exact(&mut b).unwrap();
        assert_eq!(&b, b"at last");
    }

    #[test]
    fn odd_host_names_are_refused() {
        for ok in ["pypi.org", "PyPI.org.", "a-b_c.example", "127.0.0.1", "[2001:db8::1]", "xn--bcher-kva.example", "localhost"] {
            assert!(super::valid_host(ok), "{ok}");
        }
        for bad in ["", "pypi.org@127.0.0.1", "127.0.0.1#.pypi.org", "127.0.0.1%23.pypi.org", "a b", "a\\b", "[::1", "::1", "[fe80::1%eth0]", "[not-an-address]", "exam\u{440}le.com", "a/b", "a?b", "a\0b"] {
            assert!(!super::valid_host(bad), "{bad:?}");
        }
    }

    #[test]
    fn only_list_matches_names_ports_and_subdomains() {
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let list = l(&["pypi.org", "*.pythonhosted.org", ".npmjs.org", "example.com:8443", "[2606:4700::1111]:443"]);
        for (h, p) in [("pypi.org", 443), ("PyPI.org.", 80), ("files.pythonhosted.org", 443), ("npmjs.org", 443), ("registry.npmjs.org", 443), ("example.com", 8443), ("2606:4700::1111", 443), ("[2606:4700::1111]", 443)] {
            assert!(on_list(&list, h, p), "{h}:{p} should be on the list");
        }
        for (h, p) in [("evilpypi.org", 443), ("pypi.org.evil.com", 443), ("pythonhosted.org", 443), ("xpythonhosted.org", 443), ("notnpmjs.org", 443), ("example.com", 443), ("2606:4700::1111", 80), ("", 80)] {
            assert!(!on_list(&list, h, p), "{h}:{p} should not be on the list");
        }
        assert!(!on_list(&[], "pypi.org", 443));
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
