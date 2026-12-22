//! A small HTTPS client for pulling images: TLS checked against the public roots (plus a
//! company bundle in SSL_CERT_FILE), through your proxy when HTTPS_PROXY says so, following
//! redirects, with Content-Length or chunked bodies read as a stream.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Trusted certificates: the public roots, and also a company or system bundle when this
/// computer points to one (SSL_CERT_FILE).
#[allow(deprecated)]
pub fn tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for var in ["SSL_CERT_FILE", "NAKEDBOX_CA"] {
            if let Ok(p) = std::env::var(var) {
                use rustls::pki_types::{pem::PemObject, CertificateDer};
                if let Ok(iter) = CertificateDer::pem_file_iter(&p) {
                    for c in iter.flatten() {
                        let _ = roots.add(c);
                    }
                }
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

pub enum Conn {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Conn {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(b),
            Conn::Tls(s) => match s.read(b) {
                // many servers close without a TLS goodbye
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                r => r,
            },
        }
    }
}

impl Write for Conn {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(b),
            Conn::Tls(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

/// Who asked for a download.
#[derive(Clone, Debug)]
pub enum Asked {
    /// you did: any address, with your logins
    You,
    /// an agent did, by naming an image: the internet only, as for its box (and the hosts that
    /// you let its box reach), and never with your logins
    Agent(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Url {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// path and query, starting with /
    pub path: String,
}

impl Url {
    pub fn parse(u: &str) -> Result<Url, String> {
        // (such an address could end a request early and start another one)
        if u.chars().any(char::is_control) {
            return Err("an address with characters that do not belong in one".into());
        }
        let (tls, rest) = if let Some(r) = u.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = u.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(format!("not an http(s) address: {u}"));
        };
        let (hp, path) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_string()),
        };
        let hp = hp.rsplit_once('@').map(|(_, h)| h).unwrap_or(hp);
        let (host, port) = match hp.rsplit_once(':') {
            Some((h, _)) if !h.ends_with(']') && h.contains(':') => (hp.to_string(), if tls { 443 } else { 80 }),
            Some((h, p)) => (h.to_string(), p.parse().map_err(|_| format!("bad port in {u}"))?),
            None => (hp.to_string(), if tls { 443 } else { 80 }),
        };
        if host.is_empty() {
            return Err(format!("no host in {u}"));
        }
        Ok(Url { tls, host: host.trim_matches(|c| c == '[' || c == ']').to_string(), port, path: path.replace(' ', "%20") })
    }

    pub fn origin(&self) -> String {
        let def = if self.tls { 443 } else { 80 };
        let h = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        let scheme = if self.tls { "https" } else { "http" };
        if self.port == def {
            format!("{scheme}://{h}")
        } else {
            format!("{scheme}://{h}:{}", self.port)
        }
    }

    /// Where a redirect (Location) points, from here.
    pub fn join(&self, loc: &str) -> Result<Url, String> {
        if loc.starts_with("http://") || loc.starts_with("https://") {
            Url::parse(loc)
        } else if let Some(rest) = loc.strip_prefix("//") {
            Url::parse(&format!("{}://{rest}", if self.tls { "https" } else { "http" }))
        } else if loc.starts_with('/') {
            Url::parse(&format!("{}{loc}", self.origin()))
        } else {
            let base = self.path.split('?').next().unwrap_or("/");
            let dir = &base[..base.rfind('/').map(|i| i + 1).unwrap_or(0)];
            Url::parse(&format!("{}{dir}{loc}", self.origin()))
        }
    }
}

fn host_header(u: &Url) -> String {
    let h = if u.host.contains(':') { format!("[{}]", u.host) } else { u.host.clone() };
    if u.port == if u.tls { 443 } else { 80 } {
        h
    } else {
        format!("{h}:{}", u.port)
    }
}

/// Open a connection to the address's host.
fn connect(u: &Url, asked: &Asked) -> Result<Conn, String> {
    let tcp = match asked {
        Asked::You => reach(u)?,
        // the same checks as for a connection that comes out of a box
        Asked::Agent(allow) => crate::proxy::dial(&u.host, u.port, allow)?.0,
    };
    tcp.set_read_timeout(Some(Duration::from_secs(90))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(90))).ok();
    tcp.set_nodelay(true).ok();
    if !u.tls {
        return Ok(Conn::Plain(tcp));
    }
    let name = rustls::pki_types::ServerName::try_from(u.host.trim_end_matches('.').to_string()).map_err(|e| format!("{}: {e}", u.host))?;
    let c = rustls::ClientConnection::new(tls_config(), name).map_err(|e| e.to_string())?;
    Ok(Conn::Tls(Box::new(rustls::StreamOwned::new(c, tcp))))
}

/// Reach a host for you, directly or through your proxy.
fn reach(u: &Url) -> Result<TcpStream, String> {
    let to = Duration::from_secs(20);
    Ok(match crate::proxy::upstream_for(&u.host).filter(|_| u.tls) {
        Some(up) => {
            let ua: SocketAddr = up.addr.to_socket_addrs().map_err(|e| format!("your proxy {}: {e}", up.addr))?.next().ok_or("your proxy has no address")?;
            let mut s = TcpStream::connect_timeout(&ua, to).map_err(|e| format!("your proxy {}: {e}", up.addr))?;
            let target = host_header(&Url { port: u.port, tls: false, ..u.clone() });
            let target = if target.contains(':') && !target.ends_with(']') { target } else { format!("{target}:{}", u.port) };
            let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
            if let Some(a) = &up.auth {
                req.push_str(&format!("Proxy-Authorization: Basic {a}\r\n"));
            }
            req.push_str("\r\n");
            s.write_all(req.as_bytes()).map_err(|e| format!("your proxy: {e}"))?;
            s.set_read_timeout(Some(Duration::from_secs(60))).ok();
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                let n = s.read(&mut b).map_err(|e| format!("your proxy: {e}"))?;
                if n == 0 || head.len() > 16384 {
                    return Err("your proxy closed the connection".into());
                }
                head.push(b[0]);
            }
            let line = String::from_utf8_lossy(&head);
            if line.split_whitespace().nth(1) != Some("200") {
                return Err(format!("your proxy said {}", line.lines().next().unwrap_or("")));
            }
            s
        }
        None => {
            let addrs: Vec<SocketAddr> = (u.host.as_str(), u.port).to_socket_addrs().map_err(|e| format!("cannot find {}: {e}", u.host))?.collect();
            let mut last = format!("cannot find {}", u.host);
            let mut got = None;
            for a in addrs {
                match TcpStream::connect_timeout(&a, to) {
                    Ok(s) => {
                        got = Some(s);
                        break;
                    }
                    Err(e) => last = format!("{}: {e}", u.host),
                }
            }
            got.ok_or(last)?
        }
    })
}

/// One line of an answer (added to `line`). A server does not get to fill this computer's
/// memory with a line that never ends.
fn read_line(r: &mut BufReader<Conn>, line: &mut String) -> io::Result<usize> {
    const MAX: u64 = 64 << 10;
    let n = r.by_ref().take(MAX).read_line(line)?;
    if n as u64 == MAX && !line.ends_with('\n') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the server sent a line that never ends"));
    }
    Ok(n)
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    body: Body,
}

enum Body {
    Length(BufReader<Conn>, u64),
    Chunked(BufReader<Conn>, u64, bool),
    Close(BufReader<Conn>),
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The whole answer, if it is not bigger than `max` bytes.
    pub fn bytes(mut self, max: u64) -> Result<Vec<u8>, String> {
        let mut v = Vec::new();
        self.by_ref().take(max + 1).read_to_end(&mut v).map_err(|e| e.to_string())?;
        if v.len() as u64 > max {
            return Err(format!("an answer of more than {} MB", max >> 20));
        }
        Ok(v)
    }
}

impl Read for Response {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match &mut self.body {
            Body::Length(r, left) => {
                if *left == 0 {
                    return Ok(0);
                }
                let cap = (*left).min(b.len() as u64) as usize;
                let n = r.read(&mut b[..cap])?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the server stopped sending early"));
                }
                *left -= n as u64;
                Ok(n)
            }
            Body::Chunked(r, left, done) => {
                if *done {
                    return Ok(0);
                }
                if *left == 0 {
                    let mut line = String::new();
                    read_line(r, &mut line)?;
                    if line.trim().is_empty() {
                        // the end of the previous chunk
                        line.clear();
                        read_line(r, &mut line)?;
                    }
                    let hex = line.trim().split(';').next().unwrap_or("");
                    let n = u64::from_str_radix(hex, 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk"))?;
                    if n == 0 {
                        // trailers, up to the empty line
                        loop {
                            line.clear();
                            if read_line(r, &mut line)? == 0 || line.trim().is_empty() {
                                break;
                            }
                        }
                        *done = true;
                        return Ok(0);
                    }
                    *left = n;
                }
                let cap = (*left).min(b.len() as u64) as usize;
                let n = r.read(&mut b[..cap])?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the server stopped sending early"));
                }
                *left -= n as u64;
                Ok(n)
            }
            Body::Close(r) => r.read(b),
        }
    }
}

/// One request, following redirects. Your login goes to the first server only: a redirect to
/// another one (a download server, or another port of the same computer) does not get it.
pub fn request(method: &str, url: &str, headers: &[(&str, &str)], asked: &Asked) -> Result<Response, String> {
    let mut u = Url::parse(url)?;
    let first = u.origin();
    if headers.iter().any(|(_, v)| v.contains(['\r', '\n'])) {
        return Err(format!("{}: a header that does not fit on one line", u.host));
    }
    for _ in 0..10 {
        let mut c = connect(&u, asked)?;
        let mut req = format!("{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: nakedbox/{}\r\nConnection: close\r\n", u.path, host_header(&u), env!("CARGO_PKG_VERSION"));
        for (k, v) in headers {
            if u.origin() != first && k.eq_ignore_ascii_case("authorization") {
                continue;
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        c.write_all(req.as_bytes()).and_then(|_| c.flush()).map_err(|e| format!("{}: {e}", u.host))?;
        let mut r = BufReader::with_capacity(256 << 10, c);
        let mut line = String::new();
        read_line(&mut r, &mut line).map_err(|e| format!("{}: {e}", u.host))?;
        let status: u16 = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| format!("{}: no answer", u.host))?;
        let mut hs = vec![];
        loop {
            line.clear();
            if read_line(&mut r, &mut line).map_err(|e| format!("{}: {e}", u.host))? == 0 {
                break;
            }
            if hs.len() > 500 {
                return Err(format!("{}: too many headers", u.host));
            }
            let l = line.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                hs.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let get = |n: &str| hs.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.clone());
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = get("location") {
                let to = u.join(&loc)?;
                if u.tls && !to.tls {
                    return Err(format!("{} sent us on to an address without encryption ({})", u.host, to.host));
                }
                u = to;
                continue;
            }
        }
        let body = if method == "HEAD" || status == 204 || status == 304 {
            Body::Length(r, 0)
        } else if get("transfer-encoding").map(|t| t.to_ascii_lowercase().contains("chunked")).unwrap_or(false) {
            Body::Chunked(r, 0, false)
        } else if let Some(n) = get("content-length").and_then(|v| v.parse().ok()) {
            Body::Length(r, n)
        } else {
            Body::Close(r)
        };
        return Ok(Response { status, headers: hs, body });
    }
    Err(format!("too many redirects from {url}"))
}

pub fn get(url: &str, headers: &[(&str, &str)], asked: &Asked) -> Result<Response, String> {
    request("GET", url, headers, asked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_parse_and_join() {
        let u = Url::parse("https://registry-1.docker.io/v2/library/python/manifests/3.12").unwrap();
        assert_eq!((u.tls, u.host.as_str(), u.port, u.path.as_str()), (true, "registry-1.docker.io", 443, "/v2/library/python/manifests/3.12"));
        let l = Url::parse("http://localhost:5000").unwrap();
        assert_eq!((l.tls, l.host.as_str(), l.port, l.path.as_str()), (false, "localhost", 5000, "/"));
        assert_eq!(u.join("/artifacts/x?y=1").unwrap().path, "/artifacts/x?y=1");
        assert_eq!(u.join("https://cdn.example.com/a").unwrap().host, "cdn.example.com");
        assert_eq!(u.join("blob").unwrap().path, "/v2/library/python/manifests/blob");
        assert_eq!(Url::parse("https://[::1]:8443/x").unwrap().host, "::1");
        assert_eq!(Url::parse("https://h?q=1").unwrap().path, "/?q=1");
        assert_eq!(u.join("/a file").unwrap().path, "/a%20file");
        // an address that would write a request of its own
        for bad in ["https://h/x HTTP/1.1\r\nHost: y", "https://h/\rx", "http://h\n.example.com/", "https://h/\0"] {
            assert!(Url::parse(bad).is_err(), "{bad:?}");
            assert!(u.join(bad.trim_start_matches("https://h")).is_err(), "{bad:?}");
        }
    }

    /// A server that gives these answers, one for each connection, and says what it was asked.
    fn server(answers: Vec<String>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let t = std::thread::spawn(move || {
            let mut asked = vec![];
            for a in answers {
                let (s, _) = l.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut head = String::new();
                while r.read_line(&mut head).unwrap() > 2 {}
                asked.push(head);
                (&s).write_all(a.as_bytes()).unwrap();
            }
            asked
        });
        (port, t)
    }

    #[test]
    fn a_login_goes_to_one_server_only() {
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_string();
        let to = |a: String| format!("HTTP/1.1 302 Found\r\nLocation: {a}\r\nContent-Length: 0\r\n\r\n");
        // another port of the same computer is another server; another page of this one is not
        let (other, seen_there) = server(vec![ok.clone()]);
        let (first, seen_here) = server(vec![to("/moved".into()), to(format!("http://127.0.0.1:{other}/x"))]);
        let r = get(&format!("http://127.0.0.1:{first}/"), &[("Authorization", "Basic c2VjcmV0"), ("Accept", "a/b")], &Asked::You).unwrap();
        assert_eq!(r.bytes(10).unwrap(), b"ok");
        assert!(seen_here.join().unwrap().iter().all(|h| h.contains("c2VjcmV0")));
        let there = seen_there.join().unwrap().remove(0);
        assert!(there.contains("Accept: a/b") && !there.contains("Authorization"), "{there}");
        // an answer that is too long is an error, not half an answer
        let (p, t) = server(vec![ok]);
        assert!(get(&format!("http://127.0.0.1:{p}/"), &[], &Asked::You).unwrap().bytes(1).is_err());
        t.join().unwrap();
        assert!(get("http://127.0.0.1:1/", &[("Authorization", "a\r\nb: c")], &Asked::You).is_err());
    }

    #[test]
    fn downloads_for_an_agent_stay_on_the_internet() {
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_string();
        let (port, t) = server(vec![ok]);
        for host in ["127.0.0.1", "localhost", "127.1", "[::1]", "[::ffff:127.0.0.1]"] {
            let e = get(&format!("http://{host}:{port}/"), &[], &Asked::Agent(vec![])).err().unwrap();
            assert!(e.contains("your computer") || e.contains("cannot find"), "{host}: {e}");
        }
        assert!(get("https://192.168.1.1/", &[], &Asked::Agent(vec![])).err().unwrap().contains("home or office"));
        // unless you let the agent's box reach it
        let r = get(&format!("http://127.0.0.1:{port}/"), &[], &Asked::Agent(vec![format!("127.0.0.1:{port}")])).unwrap();
        assert_eq!(r.bytes(10).unwrap(), b"ok");
        t.join().unwrap();
    }
}
