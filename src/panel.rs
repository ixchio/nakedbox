//! The control panel: every box on one live page in your browser.
//!
//! It listens only on 127.0.0.1, answers only requests that name it by that
//! address (so other web pages cannot reach it through DNS tricks), and its
//! data needs the secret that `nakedbox panel` prints inside the link.

use crate::fleet::{self, NewBoxes};
use crate::{flight, vm};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

const PAGE: &str = include_str!("panel.html");
const WHO: &str = "you (panel)";

struct Ctx {
    port: u16,
    token: String,
}

/// The panel's key. No key at all is better than one somebody could guess.
fn random_hex(n: usize) -> Option<String> {
    let mut b = vec![0u8; n];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).ok()?;
    Some(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn open_url(url: &str) {
    if cfg!(target_os = "linux") && std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    if let Ok(mut c) = Command::new(opener).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        std::thread::spawn(move || {
            let _ = c.wait();
        });
    }
}

pub fn serve(port: Option<u16>, open: bool) -> i32 {
    // the panel's address and key live in the run folder: only trust one that is really ours
    let base = match vm::run_base_ready() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("nakedbox: {e}");
            return 1;
        }
    };
    let info = base.join("panel.json");
    if let Ok(s) = std::fs::read_to_string(&info) {
        if let Ok(v) = serde_json::from_str::<Value>(&s) {
            let pid = v["pid"].as_u64().unwrap_or(0) as i32;
            let p = v["port"].as_u64().unwrap_or(0) as u16;
            if pid > 0 && unsafe { libc::kill(pid, 0) } == 0 && (port.is_none() || port == Some(p)) && TcpStream::connect(("127.0.0.1", p)).is_ok() {
                let url = format!("http://127.0.0.1:{p}/#t={}", v["token"].as_str().unwrap_or(""));
                println!("The nakedbox panel is already open: {url}");
                if open {
                    open_url(&url);
                }
                return 0;
            }
        }
    }
    let ports: Vec<u16> = match port {
        Some(p) => vec![p],
        None => (7878..7898).collect(),
    };
    let Some(l) = ports.into_iter().find_map(|p| TcpListener::bind(("127.0.0.1", p)).ok()) else {
        eprintln!("nakedbox: could not open the panel on 127.0.0.1 (those ports are taken); try --port 9000");
        return 1;
    };
    let port = l.local_addr().map(|a| a.port()).unwrap_or(0);
    let Some(token) = random_hex(16) else {
        eprintln!("nakedbox: could not make a key for the panel (/dev/urandom cannot be read)");
        return 1;
    };
    let _ = std::fs::write(&info, json!({"port": port, "token": token, "pid": std::process::id()}).to_string());
    let url = format!("http://127.0.0.1:{port}/#t={token}");
    println!("nakedbox panel: {url}");
    println!("Only this computer can open it, and only with this link. Ctrl-C closes the panel; your boxes keep running.");
    if open {
        open_url(&url);
    }
    let ctx = Arc::new(Ctx { port, token });
    for c in l.incoming() {
        let Ok(c) = c else { continue };
        let ctx = ctx.clone();
        std::thread::spawn(move || handle(c, &ctx));
    }
    0
}

struct Req {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Req {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

fn read_req(s: &mut TcpStream) -> Option<Req> {
    s.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 8192];
    let end = loop {
        let n = s.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))).collect();
    let len: usize = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    if len > 1 << 20 {
        return None;
    }
    let mut body = buf[end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    Some(Req { method, path, headers, body })
}

fn respond(s: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    let mut h = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\n",
        body.len()
    );
    if ctype.starts_with("text/html") {
        h.push_str("Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n");
    }
    h.push_str("\r\n");
    let _ = s.write_all(h.as_bytes());
    let _ = s.write_all(body);
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn handle(mut s: TcpStream, ctx: &Ctx) {
    let Some(r) = read_req(&mut s) else { return };
    let hosts = [format!("127.0.0.1:{}", ctx.port), format!("localhost:{}", ctx.port)];
    let host = r.header("host").unwrap_or("");
    if !hosts.iter().any(|h| h == host) {
        return respond(&mut s, 403, "text/plain", b"open the panel at the address nakedbox panel printed");
    }
    let path = r.path.split('?').next().unwrap_or("/").to_string();
    if r.method == "GET" && (path == "/" || path == "/index.html") {
        return respond(&mut s, 200, "text/html; charset=utf-8", PAGE.as_bytes());
    }
    if !path.starts_with("/api/") {
        return respond(&mut s, 404, "text/plain", b"not found");
    }
    if !same(r.header("x-nakedbox-token").unwrap_or("").as_bytes(), ctx.token.as_bytes()) {
        return respond(&mut s, 403, "application/json", json!({"error":"open the link that nakedbox panel printed (it carries the panel's key)"}).to_string().as_bytes());
    }
    if let Some(o) = r.header("origin") {
        if !hosts.iter().any(|h| o == format!("http://{h}")) {
            return respond(&mut s, 403, "application/json", br#"{"error":"wrong origin"}"#);
        }
    }
    let body: Value = serde_json::from_slice(&r.body).unwrap_or(json!({}));
    match api(&r.method, &path, &body) {
        Ok(v) => respond(&mut s, 200, "application/json", v.to_string().as_bytes()),
        Err((code, e)) => respond(&mut s, code, "application/json", json!({"error": e}).to_string().as_bytes()),
    }
}

type ApiResult = Result<Value, (u16, String)>;

fn bad(e: String) -> (u16, String) {
    (400, e)
}

fn api(method: &str, path: &str, b: &Value) -> ApiResult {
    match (method, path) {
        ("GET", "/api/state") => Ok(json!({"host": fleet::host_info(), "boxes": fleet::all_boxes(), "version": env!("CARGO_PKG_VERSION"), "now": flight::now(),
            "limits": {"cpus": vm::MAX_CPUS, "mem_mb": [vm::MEM_RANGE.0, vm::MEM_RANGE.1], "disk_mb": [vm::DISK_RANGE.0, vm::DISK_RANGE.1], "count": fleet::MAX_COUNT},
            "images": crate::images::all().iter().filter_map(|i| i["names"][0].as_str().map(String::from)).collect::<Vec<_>>()})),
        ("POST", "/api/new") => {
            let image = b["image"].as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            let (mem, disk) = if image.is_some() { (vm::IMAGE_MEM, vm::IMAGE_DISK_MB) } else { (256, fleet::DEFAULT_DISK_MB) };
            let req = NewBoxes {
                prefix: b["name"].as_str().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()),
                count: b["count"].as_u64().unwrap_or(1).min(10_000) as u32,
                cpus: b["cpus"].as_u64().unwrap_or(1).min(1000) as u32,
                mem: b["mem_mb"].as_u64().unwrap_or(mem as u64).min(1 << 20) as u32,
                disk_mb: b["disk_mb"].as_u64().unwrap_or(disk),
                net: b["net"].as_bool().unwrap_or(true),
                root: false,
                allow: vec![],
                only: vec![],
                share: crate::image::home(),
                image,
            };
            let names = fleet::create(&req).map_err(bad)?;
            let start = names.clone();
            std::thread::spawn(move || {
                let _ = fleet::start(&start);
            });
            Ok(json!({"names": names}))
        }
        (m, p) if p.starts_with("/api/box/") => {
            let (name, action) = p["/api/box/".len()..].split_once('/').ok_or_else(|| bad("which box?".into()))?;
            if !fleet::valid_name(name) {
                return Err(bad(format!("{name} is not a box name")));
            }
            if m == "GET" {
                box_info(name, action)
            } else if m == "POST" {
                box_action(name, action, b)
            } else {
                Err((404, "not found".into()))
            }
        }
        _ => Err((404, "not found".into())),
    }
}

fn guest(name: &str, req: Value, timeout: f64) -> ApiResult {
    fleet::guest(name, req, timeout, WHO).map(|(v, _)| v).map_err(bad)
}

fn box_action(name: &str, action: &str, b: &Value) -> ApiResult {
    match action {
        "start" => match fleet::start(&[name.to_string()]).into_iter().next() {
            Some((_, Ok(st), t)) => Ok(json!({"stats": st, "seconds": t})),
            Some((_, Err(e), _)) => Err(bad(e)),
            None => Err(bad("could not start".into())),
        },
        "stop" => fleet::stop_box(name).map(|_| json!({})).map_err(bad),
        "restart" => {
            if fleet::stats(name).is_some() {
                fleet::stop_box(name).map_err(bad)?;
            }
            box_action(name, "start", b)
        }
        "remove" => fleet::remove_box(name).map(|_| json!({})).map_err(bad),
        "pause" => fleet::pause_box(name, true, WHO).map(|_| json!({})).map_err(bad),
        "resume" => fleet::pause_box(name, false, WHO).map(|_| json!({})).map_err(bad),
        "checkpoint" => {
            let n = b["name"].as_str().map(String::from).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| format!("panel-{}", flight::local(flight::now(), "%H%M%S")));
            guest(name, json!({"op":"checkpoint","name":n}), 120.0)
        }
        "rewind" => guest(name, json!({"op":"rewind","to":b["to"].as_str().unwrap_or("")}), 180.0),
        "undo" => guest(name, json!({"op":"undo","steps":b["steps"].as_u64().unwrap_or(1)}), 180.0),
        "run" => {
            let cmd = b["cmd"].as_str().unwrap_or("").to_string();
            if cmd.trim().is_empty() {
                return Err(bad("type a command".into()));
            }
            let t = b["timeout"].as_f64().unwrap_or(60.0).clamp(1.0, 600.0);
            let mut req = json!({"op":"run","cmd":cmd,"timeout":t});
            if b["root"] == json!(true) {
                req["root"] = json!(true);
            }
            guest(name, req, t + 30.0)
        }
        _ => Err((404, format!("unknown action {action}"))),
    }
}

fn box_info(name: &str, what: &str) -> ApiResult {
    match what {
        "checkpoints" => guest(name, json!({"op":"checkpoints"}), 30.0),
        "info" => guest(name, json!({"op":"info"}), 30.0),
        "log" => {
            let st = fleet::stats(name).ok_or_else(|| bad(format!("box {name} is not running")))?;
            let p = PathBuf::from(st["flight"].as_str().unwrap_or(""));
            let dir = flight::dir().canonicalize().unwrap_or_else(|_| flight::dir());
            let real = p.canonicalize().map_err(|_| bad("no recording yet".into()))?;
            if !real.starts_with(&dir) {
                return Err(bad("no recording yet".into()));
            }
            let s = std::fs::read_to_string(&real).map_err(|e| bad(e.to_string()))?;
            let lines: Vec<Value> = s.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v.get("flight").is_none()).collect();
            let from = lines.len().saturating_sub(60);
            Ok(json!({"path": real, "entries": lines[from..].to_vec(), "total": lines.len()}))
        }
        _ => Err((404, format!("unknown {what}"))),
    }
}
