//! nakedboxd: the brain inside nakedbox.
//!
//! It speaks JSON lines with the nakedbox host (a terminal on your computer, or a browser tab)
//! over a virtio port (or a second serial port in the tab). Every request is one line:
//!   {"id":1,"op":"run","cmd":"ls -la"}
//! and every answer is one line with the same id.
//!
//! Every step that can change files is wrapped in a checkpoint, so any step can be undone,
//! and each answer says exactly which files the step changed.
//!
//! A box is either plain (BusyBox, nakedeye and the agent's own files) or made from an image
//! (python:3.12, node:22, ubuntu ...): then the agent works inside the image, which is shared
//! read-only by every box made from it, with the box's own changes on top.

mod door;
mod mux;
mod ns;
mod snap;
mod unpack;

use serde_json::{json, Value};
use snap::{Changes, Layout, Snaps, Tree, KEEP_STEPS};
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const AGENT_UID: u32 = 1000;
const AGENT_GID: u32 = 1000;
/// Most bytes of file contents kept in memory for all checkpoints together (plain box).
const STORE_CAP: usize = 160 << 20;
/// Bytes kept from the start and from the end of each output stream.
const OUT_HALF: usize = 64 << 10;
const PATH_ENV: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
/// What Debian, Ubuntu and most images use when they say nothing.
const PATH_IMAGE: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// An image box: the box's disk, its own changes to the image, and the image itself.
const DISK: &str = "/nb/disk";
const UPPER: &str = "/nb/disk/upper";
const LOWER: &str = "/nb/base/root";
const COPIES: &str = "/nb/disk/nb/copies";
const WALK_CACHE: &str = "/nb/disk/nb/walk.tsv";

// ---------------------------------------------------------------- helpers

fn ticks() -> u64 {
    let s = fs::read_to_string("/proc/uptime").unwrap_or_default();
    let secs: f64 = s.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    (secs * 100.0) as u64
}

fn uptime_ms() -> u64 {
    ticks() * 10
}

/// When a program started, if any of it still runs. (One that has ended stays in the list until
/// its parent asks how it went, and its first thread can end before the others.)
fn alive_since(pid: u32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let f: Vec<&str> = s[s.rfind(')')? + 2..].split_whitespace().collect();
    if matches!(*f.first()?, "Z" | "X") && f.get(17)?.parse::<u64>().ok()? <= 1 {
        return None;
    }
    f.get(19)?.parse().ok()
}

fn read_env_file() -> Vec<(String, String)> {
    fs::read_to_string("/etc/nakedbox/env")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let l = l.trim().trim_start_matches("export ");
            let (k, v) = l.split_once('=')?;
            Some((k.to_string(), v.trim_matches('"').to_string()))
        })
        .collect()
}

/// Memory for checkpoint copies: nb.store=MB on the kernel command line, else 160 MB.
fn store_cap() -> usize {
    let c = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    c.split_whitespace()
        .find_map(|w| w.strip_prefix("nb.store="))
        .and_then(|v| v.parse::<usize>().ok())
        .map(|mb| mb.clamp(8, 4096) << 20)
        .unwrap_or(STORE_CAP)
}

fn cmdline_has(flag: &str) -> bool {
    fs::read_to_string("/proc/cmdline").unwrap_or_default().split_whitespace().any(|w| w == flag)
}

fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string()
}

fn disk_size(path: &str) -> (u64, u64) {
    let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
    let p = CString::new(path).unwrap_or_default();
    if unsafe { libc::statvfs(p.as_ptr(), &mut sv) } == 0 {
        (sv.f_blocks as u64 * sv.f_frsize as u64, sv.f_bavail as u64 * sv.f_frsize as u64)
    } else {
        (0, 0)
    }
}

/// Is this an image box? (init says so once the image is in place)
fn image_box() -> bool {
    fs::read_to_string("/run/nb/kind").map(|s| s.trim() == "image").unwrap_or(false)
}

/// The list of trusted certificates that also holds the extra ones from the door (if any).
fn ca_list() -> Option<&'static str> {
    static LIST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| fs::read_to_string(ns::CA_LIST).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())).as_deref()
}

/// An image box's settings for a program: the image's own, then what every image box gets on
/// top (no questions, no update nags, the network door for Node's own fetch too, and the extra
/// certificates for every tool that keeps its own list).
fn image_env(img: &ns::Image, proxy: bool, root: bool) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = img.env.clone();
    // the image's Node, if it says (the official node images do)
    let node = v.iter().find(|(k, _)| k == "NODE_VERSION").and_then(|(_, x)| x.split('.').next()?.parse::<u32>().ok());
    let mut add = |k: &str, val: &str| {
        if !v.iter().any(|(x, _)| x == k) {
            v.push((k.to_string(), val.to_string()));
        }
    };
    add("PATH", PATH_IMAGE);
    add("LANG", "C.UTF-8");
    for (k, val) in [
        ("DEBIAN_FRONTEND", "noninteractive"),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
        ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
        ("NPM_CONFIG_FUND", "false"),
        ("GIT_TERMINAL_PROMPT", "0"),
    ] {
        add(k, val);
    }
    if root {
        add("PIP_ROOT_USER_ACTION", "ignore");
    }
    if proxy {
        // Node's own fetch() through the door too (Node 22.21 and up read this)
        add("NODE_USE_ENV_PROXY", "1");
        if let Some(list) = ca_list() {
            for k in ["SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "PIP_CERT", "CURL_CA_BUNDLE", "GIT_SSL_CAINFO", "CARGO_HTTP_CAINFO", "DENO_CERT"] {
                add(k, list);
            }
            add("NODE_EXTRA_CA_CERTS", ns::CA_OWN);
        }
        // ...without a warning on every run that this is new. Only where the image says its
        // Node is 22 or newer: an older Node refuses to start with the flag.
        if node.is_some_and(|m| m >= 22) {
            let quiet = "--disable-warning=UNDICI-EHPA";
            match v.iter_mut().find(|(k, _)| k == "NODE_OPTIONS") {
                Some((_, o)) if !o.contains(quiet) => *o = format!("{o} {quiet}").trim().to_string(),
                Some(_) => {}
                None => v.push(("NODE_OPTIONS".into(), quiet.into())),
            }
        }
    }
    v
}

/// Keeps the first and the last OUT_HALF bytes of a stream.
struct Cap {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    dropped: u64,
}

impl Cap {
    fn new() -> Self {
        Cap { head: vec![], tail: VecDeque::new(), dropped: 0 }
    }
    fn push(&mut self, d: &[u8]) {
        for &b in d {
            if self.head.len() < OUT_HALF {
                self.head.push(b);
            } else {
                self.tail.push_back(b);
                if self.tail.len() > OUT_HALF {
                    self.tail.pop_front();
                    self.dropped += 1;
                }
            }
        }
    }
    fn text(&self) -> String {
        let mut s = String::from_utf8_lossy(&self.head).into_owned();
        if self.dropped > 0 {
            s.push_str(&format!("\n... [{} bytes cut] ...\n", self.dropped));
        }
        let t: Vec<u8> = self.tail.iter().copied().collect();
        s.push_str(&String::from_utf8_lossy(&t));
        s
    }
}

fn pump<R: Read + Send + 'static>(mut r: R, cap: Arc<Mutex<Cap>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => cap.lock().unwrap().push(&buf[..n]),
            }
        }
    })
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64enc(d: &[u8]) -> String {
    let mut o = String::with_capacity(d.len().div_ceil(3) * 4);
    for c in d.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        o.push(B64[(n >> 18) as usize & 63] as char);
        o.push(B64[(n >> 12) as usize & 63] as char);
        o.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        o.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    o
}

fn b64dec(s: &str) -> Result<Vec<u8>, String> {
    let mut map = [255u8; 256];
    for (i, &c) in B64.iter().enumerate() {
        map[c as usize] = i as u8;
    }
    map[b'-' as usize] = 62;
    map[b'_' as usize] = 63;
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0;
    for &c in s.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = map[c as usize];
        if v == 255 {
            return Err("bad base64".into());
        }
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- browser

struct Browser {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    id: u64,
}

impl Browser {
    fn start(env: &[(String, String)]) -> io::Result<Browser> {
        // the box's own browser: it runs outside the agent's view, as the agent's user
        let mut c = Command::new("/usr/bin/nakedeye");
        c.env_clear().env("PATH", PATH_ENV).env("HOME", "/home/agent").env("USER", "agent").env("LANG", "C.UTF-8").env("TERM", "dumb");
        for (k, v) in env {
            c.env(k, v);
        }
        c.uid(AGENT_UID).gid(AGENT_GID);
        c.arg("mcp").current_dir("/home/agent").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = c.spawn()?;
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut b = Browser { child, stdin, out, id: 0 };
        b.rpc("initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"nakedboxd","version":VERSION}}))?;
        writeln!(b.stdin, "{}", json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        Ok(b)
    }

    fn rpc(&mut self, method: &str, params: Value) -> io::Result<Value> {
        self.id += 1;
        let id = self.id;
        writeln!(self.stdin, "{}", json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        self.stdin.flush()?;
        loop {
            let mut line = String::new();
            if self.out.read_line(&mut line)? == 0 {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "browser stopped"));
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                return Ok(v);
            }
        }
    }
}

// ---------------------------------------------------------------- state

struct State {
    out: Mutex<File>,
    snaps: Mutex<Snaps>,
    step_lock: Mutex<()>,
    browser: Mutex<Option<Browser>>,
    browser_pid: AtomicU32,
    timeline: Mutex<Vec<Value>>,
    /// the network door, for programs in the box
    env: Vec<(String, String)>,
    allow_root: bool,
    /// the agent's files are on the box's own disk (not in memory)
    on_disk: bool,
    started: Instant,
    /// the agent's own view of the box, and its id
    ns: Option<(File, u64)>,
    image: Option<ns::Image>,
    agent: ns::User,
    root_user: ns::User,
    /// where the agent works: /work, or the folder the image names
    workdir: String,
    /// the agent's shell, and whether it starts as a login shell
    shell: (String, bool),
}

impl State {
    fn send(&self, v: &Value) {
        let mut s = serde_json::to_string(v).unwrap_or_else(|_| "{}".into());
        s.push('\n');
        let mut o = self.out.lock().unwrap();
        let _ = o.write_all(s.as_bytes());
        let _ = o.flush();
    }

    fn note(&self, mut v: Value) {
        v["t_ms"] = json!(uptime_ms());
        let mut t = self.timeline.lock().unwrap();
        t.push(v);
        let n = t.len();
        if n > 2000 {
            t.drain(0..n - 2000);
        }
    }

    /// A path as nakedboxd sees it (the agent's view of an image box is mounted at /nb/root).
    fn view(&self, p: &str) -> String {
        if self.image.is_some() {
            format!("{}{p}", ns::ROOT)
        } else {
            p.to_string()
        }
    }

    fn resolve(&self, path: &str) -> String {
        if path.starts_with('/') {
            path.to_string()
        } else if self.workdir == "/" {
            format!("/{path}")
        } else {
            format!("{}/{path}", self.workdir)
        }
    }

    /// A program run as the agent (or as root), inside the agent's view of the box.
    fn agent_cmd(&self, prog: &str, root: bool, extra_env: &[(String, String)], cwd: &str) -> Command {
        let u = if root { &self.root_user } else { &self.agent };
        let mut c = Command::new(prog);
        c.env_clear();
        match &self.image {
            Some(img) => {
                let proxy = self.env.iter().any(|(k, _)| k == "https_proxy");
                c.envs(image_env(img, proxy, u.uid == 0));
            }
            None => {
                c.env("PATH", PATH_ENV).env("SHELL", "/bin/sh").env("LANG", "C.UTF-8");
            }
        }
        c.env("HOME", &u.home).env("USER", &u.name).env("LOGNAME", &u.name).env("TERM", "dumb").env("HOSTNAME", hostname());
        for (k, v) in extra_env {
            c.env(k, v);
        }
        let nsfd = self.ns.as_ref().map(|(f, _)| f.as_raw_fd()).unwrap_or(-1);
        let dir = CString::new(cwd).unwrap_or_default();
        let (uid, gid, groups) = (u.uid, u.gid, u.groups.clone());
        unsafe {
            c.pre_exec(move || {
                // into the agent's view first: after this, every path is the agent's
                if nsfd >= 0 && libc::setns(nsfd, libc::CLONE_NEWNS) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::chdir(dir.as_ptr()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setgroups(groups.len(), groups.as_ptr()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        c
    }

    /// Run `f` as a numbered step: checkpoint before, report changed files after.
    fn step<F: FnOnce(&State) -> Result<Value, String>>(&self, what: Value, f: F) -> Result<Value, String> {
        let _g = self.step_lock.lock().unwrap();
        let cleared = make_room(self);
        let (n, pre, drift) = {
            let mut s = self.snaps.lock().unwrap();
            s.step += 1;
            let n = s.step;
            let pre = s.take(&format!("step-{n}"), n, &what.to_string());
            let drift = s.last_post.clone().map(|lp| s.diff(&lp, &pre));
            s.undo_base = None;
            (n, pre, drift)
        };
        let t0 = Instant::now();
        let res = f(self);
        let ch = {
            let mut s = self.snaps.lock().unwrap();
            let post = s.walk();
            s.last_post = Some(post.clone());
            s.diff(&pre, &post)
        };
        let mut entry = json!({"step": n, "ms": t0.elapsed().as_millis() as u64, "changes": ch.short()});
        if cleared > 0 {
            entry["stopped_first"] = json!(cleared);
        }
        if let Value::Object(m) = &what {
            for (k, v) in m {
                entry[k] = v.clone();
            }
        }
        match res {
            Ok(mut v) => {
                v["step"] = json!(n);
                v["changes"] = ch.json();
                if cleared > 0 {
                    v["stopped_first"] = json!(cleared);
                }
                if let Some(d) = drift.filter(|d: &Changes| !d.is_empty()) {
                    v["background_changes"] = d.json();
                    entry["background_changes"] = json!(d.short());
                }
                if let Some(c) = v.get("code") {
                    entry["code"] = c.clone();
                }
                if v.get("timed_out") == Some(&json!(true)) {
                    entry["timed_out"] = json!(true);
                }
                self.note(entry);
                Ok(v)
            }
            Err(e) => {
                entry["error"] = json!(e);
                self.note(entry);
                Err(e)
            }
        }
    }
}

// ---------------------------------------------------------------- ops

fn s<'a>(r: &'a Value, k: &str) -> Option<&'a str> {
    r.get(k).and_then(|v| v.as_str())
}

fn op_run(st: &State, r: &Value) -> Result<Value, String> {
    let cmd = s(r, "cmd").ok_or("cmd is required")?.to_string();
    let timeout = r.get("timeout").and_then(|v| v.as_f64()).unwrap_or(60.0).clamp(0.1, 3600.0);
    let root = r.get("root").and_then(|v| v.as_bool()).unwrap_or(false);
    if root && !st.allow_root {
        return Err("root is turned off for this box (start nakedbox with --root to allow it)".into());
    }
    let cwd = st.resolve(s(r, "cwd").unwrap_or(&st.workdir));
    if !fs::metadata(st.view(&cwd)).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(format!("folder not found: {cwd}"));
    }
    let stdin_data = s(r, "stdin").map(|x| x.to_string());
    let what = json!({"op":"run","cmd":cmd});
    st.step(what, move |st| {
        let mut env = st.env.clone();
        env.push(("PWD".into(), cwd.clone()));
        if let Some(Value::Object(m)) = r.get("env") {
            for (k, v) in m {
                if let Some(v) = v.as_str() {
                    env.push((k.clone(), v.to_string()));
                }
            }
        }
        let (sh, login) = &st.shell;
        let mut c = st.agent_cmd(sh, root, &env, &cwd);
        if *login {
            c.arg("-l");
        }
        c.arg("-c").arg(&cmd).process_group(0);
        c.stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() });
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        let t0 = Instant::now();
        let mut child = c.spawn().map_err(|e| format!("could not start the command: {e}"))?;
        let pid = child.id() as i32;
        if let (Some(mut i), Some(d)) = (child.stdin.take(), stdin_data) {
            std::thread::spawn(move || {
                let _ = i.write_all(d.as_bytes());
            });
        }
        let out = Arc::new(Mutex::new(Cap::new()));
        let err = Arc::new(Mutex::new(Cap::new()));
        let h1 = pump(child.stdout.take().unwrap(), out.clone());
        let h2 = pump(child.stderr.take().unwrap(), err.clone());
        let mut timed_out = false;
        let mut wait = Duration::from_millis(1);
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) => {}
                Err(_) => break None,
            }
            if t0.elapsed().as_secs_f64() > timeout {
                timed_out = true;
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                break child.wait().ok();
            }
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_millis(20));
        };
        // Background jobs may keep the pipes open: wait a moment, then answer anyway.
        let until = Instant::now() + Duration::from_millis(250);
        while (!h1.is_finished() || !h2.is_finished()) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let ms = t0.elapsed().as_millis() as u64;
        use std::os::unix::process::ExitStatusExt;
        let code = status.and_then(|s| s.code());
        let signal = status.and_then(|s| s.signal());
        let o = out.lock().unwrap();
        let e = err.lock().unwrap();
        Ok(json!({
            "code": code, "signal": signal, "timed_out": timed_out, "ms": ms,
            "stdout": o.text(), "stderr": e.text(),
            "truncated": o.dropped > 0 || e.dropped > 0,
        }))
    })
}

fn helper_cmd(st: &State, args: &[&str]) -> Command {
    // nakedboxd itself, run as the agent inside its view (/proc/self/exe works from anywhere)
    let mut c = st.agent_cmd("/proc/self/exe", false, &st.env, &st.workdir);
    c.args(args);
    c
}

fn op_read(st: &State, r: &Value) -> Result<Value, String> {
    let path = st.resolve(s(r, "path").ok_or("path is required")?);
    if let Ok(_g) = st.step_lock.try_lock() {
        make_room(st);
    }
    let max = r.get("max_bytes").and_then(|v| v.as_u64()).unwrap_or(4 << 20).min(64 << 20);
    let o = helper_cmd(st, &["--helper-read", &path, &max.to_string()]).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
    }
    let data = o.stdout;
    if let Some(rest) = data.strip_prefix(b"DIR\n") {
        return Ok(json!({"path": path, "dir": true, "entries": String::from_utf8_lossy(rest)}));
    }
    let size = fs::metadata(st.view(&path)).map(|m| m.len()).unwrap_or(data.len() as u64);
    let truncated = (data.len() as u64) < size;
    let force_b64 = s(r, "encoding") == Some("base64");
    match (force_b64, std::str::from_utf8(&data)) {
        (false, Ok(t)) => Ok(json!({"path": path, "size": size, "encoding": "utf8", "content": t, "truncated": truncated})),
        _ => Ok(json!({"path": path, "size": size, "encoding": "base64", "content": b64enc(&data), "truncated": truncated})),
    }
}

fn op_write(st: &State, r: &Value) -> Result<Value, String> {
    let path = st.resolve(s(r, "path").ok_or("path is required")?);
    let content = s(r, "content").unwrap_or("");
    let data = if s(r, "encoding") == Some("base64") { b64dec(content)? } else { content.as_bytes().to_vec() };
    let append = r.get("append").and_then(|v| v.as_bool()).unwrap_or(false);
    let mode = s(r, "mode").unwrap_or("-").to_string();
    let what = json!({"op":"write","path":path,"bytes":data.len()});
    st.step(what, move |st| {
        let mut child = helper_cmd(st, &["--helper-write", &path, if append { "1" } else { "0" }, &mode])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut i = child.stdin.take().unwrap();
        let n = data.len();
        let w = std::thread::spawn(move || {
            let _ = i.write_all(&data);
        });
        let o = child.wait_with_output().map_err(|e| e.to_string())?;
        let _ = w.join();
        if !o.status.success() {
            return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
        }
        Ok(json!({"path": path, "bytes": n}))
    })
}

/// The agent's programs that run, but for those in `known`: everything living in its view of
/// the box (the browser and the box's own machinery live outside it).
fn agent_pids(st: &State, known: &HashMap<u32, u64>) -> Vec<(u32, u64)> {
    let me = std::process::id();
    let mut v = vec![];
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            if pid == me || pid == 1 || known.contains_key(&pid) {
                continue;
            }
            let mine = match &st.ns {
                Some((_, ino)) => ns::mnt_of(pid) == Some(*ino),
                None => fs::metadata(format!("/proc/{pid}")).map(|m| m.uid() == AGENT_UID).unwrap_or(false),
            };
            if mine {
                if let Some(t) = alive_since(pid) {
                    v.push((pid, t));
                }
            }
        }
    }
    v
}

/// Stop the agent's programs that started at `t` or later, and come back when they are gone: one
/// on its way out could still finish a write, over a file that was just put back.
///
/// One that starts copies of itself all the time is faster than any single look at the list. So
/// they are all held still first, until a look finds nobody new, and only then ended. A copy that
/// was in the making just then is found by the next round.
fn kill_after(st: &State, t: u64) -> usize {
    let bpid = st.browser_pid.load(Ordering::SeqCst);
    let until = Instant::now() + Duration::from_secs(10);
    let mut ended: HashMap<u32, u64> = HashMap::new();
    loop {
        let mut held = HashMap::new();
        loop {
            let new: Vec<_> = agent_pids(st, &held).into_iter().filter(|(pid, start)| *start >= t && *pid != bpid).collect();
            if new.is_empty() || Instant::now() > until {
                break;
            }
            for (pid, start) in new {
                unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
                held.insert(pid, start);
            }
        }
        for pid in held.keys() {
            unsafe { libc::kill(*pid as i32, libc::SIGKILL) };
        }
        let quiet = held.is_empty();
        ended.extend(held);
        if (quiet && ended.iter().all(|(pid, start)| alive_since(*pid) != Some(*start))) || Instant::now() > until {
            return ended.len();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A script that starts itself over and over fills the box with programs until nothing new can
/// start, not even the agent's next step. So when the box is nearly full of them, the agent's
/// are stopped before that step (and it is told). Says how many.
fn make_room(st: &State) -> usize {
    let number = |p: &str| fs::read_to_string(p).ok().and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(32768);
    let full = || {
        let mut i: libc::sysinfo = unsafe { std::mem::zeroed() };
        unsafe { libc::sysinfo(&mut i) };
        // (one user may have half of what the box can hold, and never more than there are numbers)
        let most = (number("/proc/sys/kernel/threads-max") / 2).min(number("/proc/sys/kernel/pid_max"));
        i.procs as u64 * 4 > most * 3
    };
    if !full() {
        return 0;
    }
    let n = kill_after(st, 0);
    // (it takes them a moment to go)
    let until = Instant::now() + Duration::from_secs(10);
    while full() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    n
}

fn do_rewind(st: &State, target: Arc<Tree>, t: u64, label: &str) -> Result<Value, String> {
    let _g = st.step_lock.lock().unwrap();
    let t0 = Instant::now();
    let killed = kill_after(st, t);
    let mut s = st.snaps.lock().unwrap();
    let before = s.walk();
    let (restored, removed, failed) = s.restore(&target);
    let after = s.walk();
    s.last_post = Some(after.clone());
    let left = s.diff(&target, &after);
    let undone = s.diff(&before, &after);
    drop(s);
    let v = json!({
        "rewound_to": label, "restored": restored, "removed": removed, "stopped_processes": killed,
        "ms": t0.elapsed().as_millis() as u64, "undone": undone.json(),
        "exact": left.is_empty() && failed.is_empty(),
        "problems": failed.iter().take(20).collect::<Vec<_>>(),
    });
    st.note(json!({"op":"rewind","to":label,"undone":undone.short(),"stopped_processes":killed,"exact":v["exact"]}));
    Ok(v)
}

fn op_rewind(st: &State, r: &Value) -> Result<Value, String> {
    let (tree, t, label) = {
        let s = st.snaps.lock().unwrap();
        let snap = match s_name(r) {
            Some(n) => s.find(n).ok_or_else(|| format!("no checkpoint named {n}. Use checkpoints to list them."))?,
            None => s.last_named(),
        };
        (snap.tree.clone(), snap.ticks, snap.name.clone())
    };
    do_rewind(st, tree, t, &label)
}

fn s_name(r: &Value) -> Option<&str> {
    s(r, "to").or(s(r, "name")).or(s(r, "since")).filter(|x| !x.is_empty())
}

fn op_undo(st: &State, r: &Value) -> Result<Value, String> {
    let k = r.get("steps").and_then(|v| v.as_u64()).unwrap_or(1).max(1);
    let (tree, t, label, target) = {
        let s = st.snaps.lock().unwrap();
        let base = s.undo_base.unwrap_or(s.step + 1);
        if base <= 1 {
            return Err("nothing to undo".into());
        }
        let target = base.saturating_sub(k).max(1);
        let snap = s
            .list
            .iter()
            .find(|x| x.step == target)
            .ok_or_else(|| format!("step {target} is too old to undo (the box keeps the last {KEEP_STEPS} steps); use rewind to a checkpoint or to boot"))?;
        (snap.tree.clone(), snap.ticks, format!("before step {target}"), target)
    };
    let v = do_rewind(st, tree, t, &label)?;
    st.snaps.lock().unwrap().undo_base = Some(target);
    Ok(v)
}

fn op_checkpoint(st: &State, r: &Value) -> Result<Value, String> {
    let name = s(r, "name").unwrap_or("").trim();
    let name = if name.is_empty() { format!("cp{}", st.snaps.lock().unwrap().list.iter().filter(|s| s.step == 0).count()) } else { name.to_string() };
    if name == "boot" || name.starts_with("step-") || name.len() > 60 || name.contains(|c: char| c.is_whitespace() || c == '/') {
        return Err("pick another name (no spaces or slashes, not boot or step-N)".into());
    }
    let _g = st.step_lock.lock().unwrap();
    let mut s = st.snaps.lock().unwrap();
    let t0 = Instant::now();
    let tree = s.take(&name, 0, "");
    let files = tree.values().filter(|e| matches!(e.kind, snap::Kind::File { .. })).count();
    let bytes = s.bytes();
    drop(s);
    st.note(json!({"op":"checkpoint","name":name}));
    Ok(json!({"name": name, "files": files, "kept_bytes_total": bytes, "ms": t0.elapsed().as_millis() as u64}))
}

fn op_checkpoints(st: &State) -> Result<Value, String> {
    let s = st.snaps.lock().unwrap();
    let named: Vec<Value> = s.list.iter().filter(|x| x.step == 0).map(|x| json!({"name": x.name, "at_ms": x.ticks * 10})).collect();
    let steps: Vec<Value> = s.list.iter().filter(|x| x.step > 0).rev().take(20).map(|x| json!({"name": x.name, "before": x.note, "at_ms": x.ticks * 10})).collect();
    Ok(json!({"checkpoints": named, "recent_steps": steps, "kept_bytes_total": s.bytes(), "undo_possible_steps": s.list.iter().filter(|x| x.step > 0).count()}))
}

fn op_changes(st: &State, r: &Value) -> Result<Value, String> {
    let with_diff = r.get("diff").and_then(|v| v.as_bool()).unwrap_or(true);
    let _g = st.step_lock.lock().unwrap();
    let mut s = st.snaps.lock().unwrap();
    let (base, label) = {
        let snap = match s_name(r) {
            Some(n) => s.find(n).ok_or_else(|| format!("no checkpoint named {n}"))?,
            None => s.last_named(),
        };
        (snap.tree.clone(), snap.name.clone())
    };
    let now = s.walk();
    let ch = s.diff(&base, &now);
    let mut v = json!({"since": label, "changes": ch.json()});
    if with_diff {
        v["diff"] = json!(s.unified(&base, &now));
    }
    Ok(v)
}

fn op_web(st: &State, r: &Value) -> Result<Value, String> {
    let tool = s(r, "tool").ok_or("tool is required")?.to_string();
    let args = r.get("args").cloned().unwrap_or(json!({}));
    let t0 = Instant::now();
    let mut g = st.browser.lock().unwrap();
    let mut last_err = String::new();
    for _ in 0..2 {
        if g.is_none() {
            match Browser::start(&st.env) {
                Ok(b) => {
                    st.browser_pid.store(b.child.id(), Ordering::SeqCst);
                    *g = Some(b);
                }
                Err(e) => return Err(format!("could not start nakedeye: {e}")),
            }
        }
        let b = g.as_mut().unwrap();
        match b.rpc("tools/call", json!({"name": tool, "arguments": args})) {
            Ok(v) => {
                let res = v.get("result").cloned().unwrap_or(json!({}));
                let text = res["content"][0]["text"].as_str().unwrap_or("").to_string();
                let is_err = res.get("isError").and_then(|x| x.as_bool()).unwrap_or(false) || v.get("error").is_some();
                let text = if text.is_empty() { v["error"]["message"].as_str().unwrap_or("").to_string() } else { text };
                let mut note = json!({"op":"web","tool":tool,"error":is_err,"ms":t0.elapsed().as_millis() as u64});
                if let Some(u) = args.get("url").or(args.get("query")) {
                    note["arg"] = u.clone();
                }
                st.note(note);
                return Ok(json!({"text": text, "is_error": is_err}));
            }
            Err(e) => {
                last_err = e.to_string();
                if let Some(mut b) = g.take() {
                    let _ = b.child.kill();
                    let _ = b.child.wait();
                }
            }
        }
    }
    Err(format!("browser failed: {last_err}"))
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64 (64-bit Intel/AMD)",
        "aarch64" => "aarch64 (64-bit ARM)",
        "x86" => "i686 (32-bit x86)",
        other => other,
    }
}

fn op_info(st: &State) -> Result<Value, String> {
    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let kb = |k: &str| -> u64 {
        mem.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|x| x.parse().ok()).unwrap_or(0)
    };
    let disk_kind = fs::read_to_string("/run/disk").unwrap_or_default().trim().to_string();
    let (dtot, dfree) = disk_size(if st.image.is_some() { DISK } else { "/work" });
    let cpus = fs::read_to_string("/proc/cpuinfo").unwrap_or_default().lines().filter(|l| l.starts_with("processor")).count();
    let procs = fs::read_dir("/proc").map(|r| r.flatten().filter(|e| e.file_name().to_str().map(|s| s.parse::<u32>().is_ok()).unwrap_or(false)).count()).unwrap_or(0);
    let s = st.snaps.lock().unwrap();
    let on_disk = disk_kind == "disk";
    let (you, note) = match &st.image {
        Some(img) => (
            format!("{} (uid {}) in the {} image, home {}, work folder {}", st.agent.name, st.agent.uid, img.name, st.agent.home, st.workdir),
            if on_disk { "everything you change in the image is on the box's own disk" } else { "your changes live in memory" },
        ),
        None => (
            "agent (uid 1000), home /home/agent, work folder /work".to_string(),
            if on_disk { "/work is on the box's own disk and survives restarts" } else { "the whole disk lives in memory" },
        ),
    };
    let mut v = json!({
        "nakedbox": VERSION,
        "kernel": fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim(),
        "arch": arch(),
        "uptime_ms": uptime_ms(),
        "memory_mb": {"total": kb("MemTotal:") / 1024, "available": kb("MemAvailable:") / 1024},
        "disk_mb": {"total": dtot >> 20, "free": dfree >> 20, "kind": if on_disk { "disk" } else { "memory" }, "note": note},
        "cpus": cpus,
        "hostname": hostname(),
        "checkpoint_mb": {"used": s.used >> 20, "limit": s.cap >> 20, "kept_on": if st.image.is_some() { "disk" } else { "memory" }},
        "network": fs::read_to_string("/run/net").unwrap_or_default().trim(),
        "processes": procs,
        "you_are": you,
        "work_folder": st.workdir,
        "steps": s.step,
        "checkpoints": s.list.iter().filter(|x| x.step == 0).map(|x| x.name.clone()).collect::<Vec<_>>(),
        "daemon_up_ms": st.started.elapsed().as_millis() as u64,
    });
    if let Some(img) = &st.image {
        v["image"] = json!({"name": img.name, "digest": img.digest, "os": os_name()});
    }
    Ok(v)
}

/// The image's own name for its system, like "Debian GNU/Linux 13 (trixie)".
fn os_name() -> String {
    let root = Path::new(ns::ROOT);
    for f in ["etc/os-release", "usr/lib/os-release"] {
        if let Ok(t) = fs::read_to_string(root.join(f)) {
            for l in t.lines() {
                if let Some(v) = l.strip_prefix("PRETTY_NAME=") {
                    return v.trim().trim_matches('"').trim_matches('\'').to_string();
                }
            }
        }
    }
    String::new()
}

fn op_timeline(st: &State, r: &Value) -> Result<Value, String> {
    let last = r.get("last").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
    let t = st.timeline.lock().unwrap();
    let start = t.len().saturating_sub(last);
    Ok(json!({"timeline": t[start..].to_vec(), "total": t.len()}))
}

/// Write the agent's files out to the box's disk now. A box can be cut off at any moment (its
/// computer shuts down, the emulator is killed), and without this the last half minute of
/// finished work would still be only in memory.
fn flush_work(st: &State) {
    let dir = if st.image.is_some() { DISK } else { "/work" };
    if let Ok(f) = File::open(dir) {
        unsafe {
            libc::syncfs(f.as_raw_fd());
        }
    }
}

fn handle(st: &State, r: &Value) -> Result<Value, String> {
    let op = s(r, "op").unwrap_or("");
    let out = handle_op(st, op, r);
    if st.on_disk && matches!(op, "run" | "write" | "rewind" | "undo") {
        flush_work(st);
    }
    out
}

fn handle_op(st: &State, op: &str, r: &Value) -> Result<Value, String> {
    match op {
        "ping" | "hello" => Ok(json!({"pong": true, "version": VERSION, "uptime_ms": uptime_ms()})),
        "run" => op_run(st, r),
        "read" => op_read(st, r),
        "write" => op_write(st, r),
        "checkpoint" => op_checkpoint(st, r),
        "checkpoints" => op_checkpoints(st),
        "rewind" => op_rewind(st, r),
        "undo" => op_undo(st, r),
        "changes" => op_changes(st, r),
        "web" => op_web(st, r),
        "info" => op_info(st),
        "timeline" => op_timeline(st, r),
        "poweroff" => {
            if st.image.is_some() && st.on_disk {
                // the next start then knows which copies go with which files
                if let Ok(s) = st.snaps.try_lock() {
                    s.save_cache(Path::new(WALK_CACHE));
                }
            }
            let disk = if st.image.is_some() { DISK } else { "/work" };
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                unsafe {
                    // Stop every program, write everything out and close the disk cleanly.
                    libc::kill(-1, libc::SIGKILL);
                    libc::sync();
                    let d = CString::new(disk).unwrap();
                    libc::mount(std::ptr::null(), d.as_ptr(), std::ptr::null(), libc::MS_REMOUNT | libc::MS_RDONLY, std::ptr::null());
                    libc::sync();
                    libc::reboot(libc::RB_AUTOBOOT);
                }
            });
            Ok(json!({"bye": true}))
        }
        other => Err(format!("unknown op {other}")),
    }
}

// ---------------------------------------------------------------- helpers run as the agent

fn helper(args: &[String]) -> i32 {
    match args[1].as_str() {
        "--helper-read" => {
            let path = &args[2];
            let max: u64 = args.get(3).and_then(|x| x.parse().ok()).unwrap_or(4 << 20);
            let md = match fs::metadata(path) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("{path}: {e}");
                    return 1;
                }
            };
            let mut o = io::stdout().lock();
            if md.is_dir() {
                let mut v: Vec<String> = match fs::read_dir(path) {
                    Ok(rd) => rd
                        .flatten()
                        .map(|e| {
                            let m = e.metadata().ok();
                            let kind = match e.file_type() {
                                Ok(t) if t.is_dir() => "dir",
                                Ok(t) if t.is_symlink() => "link",
                                _ => "file",
                            };
                            format!("{}\t{}\t{}", e.file_name().to_string_lossy(), kind, m.map(|m| m.len()).unwrap_or(0))
                        })
                        .collect(),
                    Err(e) => {
                        eprintln!("{path}: {e}");
                        return 1;
                    }
                };
                v.sort();
                let _ = write!(o, "DIR\n{}", v.join("\n"));
                return 0;
            }
            match File::open(path) {
                Ok(f) => {
                    let mut b = vec![];
                    let _ = f.take(max).read_to_end(&mut b);
                    let _ = o.write_all(&b);
                    0
                }
                Err(e) => {
                    eprintln!("{path}: {e}");
                    1
                }
            }
        }
        "--helper-write" => {
            let path = std::path::Path::new(&args[2]);
            let append = args.get(3).map(|x| x == "1").unwrap_or(false);
            if let Some(p) = path.parent() {
                if let Err(e) = fs::create_dir_all(p) {
                    eprintln!("{}: {e}", p.display());
                    return 1;
                }
            }
            let mut data = vec![];
            let _ = io::stdin().read_to_end(&mut data);
            let mut oo = OpenOptions::new();
            oo.create(true).write(true);
            if append {
                oo.append(true);
            } else {
                oo.truncate(true);
            }
            if let Some(m) = args.get(4).and_then(|m| u32::from_str_radix(m, 8).ok()) {
                oo.mode(m);
            }
            match oo.open(path).and_then(|mut f| f.write_all(&data)) {
                Ok(_) => {
                    if let Some(m) = args.get(4).and_then(|m| u32::from_str_radix(m, 8).ok()) {
                        let _ = fs::set_permissions(path, fs::Permissions::from_mode(m));
                    }
                    0
                }
                Err(e) => {
                    eprintln!("{}: {e}", path.display());
                    1
                }
            }
        }
        _ => 2,
    }
}

fn make_raw(fd: i32) {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) == 0 {
            libc::cfmakeraw(&mut t);
            libc::cfsetispeed(&mut t, libc::B115200);
            libc::cfsetospeed(&mut t, libc::B115200);
            t.c_cflag |= libc::CLOCAL | libc::CREAD;
            t.c_cflag &= !libc::CRTSCTS;
            libc::tcsetattr(fd, libc::TCSANOW, &t);
        }
    }
}

// ---------------------------------------------------------------- start-up

/// The image box's few files of its own, written before the agent's view is made: names for
/// this box (hosts, hostname), the network's name server, and the agent's work folder.
fn prepare_image_root() {
    let r = ns::ROOT;
    let real_dir = |p: &str| fs::symlink_metadata(p).map(|m| m.file_type().is_dir()).unwrap_or(false);
    let etc = format!("{r}/etc");
    if !real_dir(&etc) {
        let _ = fs::remove_file(&etc);
        let _ = fs::create_dir(&etc);
    }
    let put = |name: &str, text: &str| {
        let p = format!("{etc}/{name}");
        let _ = fs::remove_file(&p);
        if let Ok(mut f) = OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(0o644).open(&p) {
            let _ = f.write_all(text.as_bytes());
        }
    };
    let host = hostname();
    put("hostname", &format!("{host}\n"));
    put("hosts", &format!("127.0.0.1\tlocalhost\n127.0.1.1\t{host}\n"));
    if let Ok(rc) = fs::read_to_string("/etc/resolv.conf") {
        put("resolv.conf", &rc);
    }
    // a fresh /tmp at every start, as on any computer (init cleared the old one)
    let tmp = format!("{r}/tmp");
    if !real_dir(&tmp) {
        let _ = fs::remove_file(&tmp);
        let _ = fs::create_dir(&tmp);
    }
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o1777));
    if let Some(img) = ns::image() {
        let u = ns::user(r, &img.user);
        let wd = if img.workdir.is_empty() { "/work".to_string() } else { img.workdir.clone() };
        let p = format!("{r}{wd}");
        if fs::symlink_metadata(&p).is_err() && fs::create_dir_all(&p).is_ok() {
            let _ = std::os::unix::fs::lchown(&p, Some(u.uid), Some(u.gid));
        }
        let home = format!("{r}{}", u.home);
        if u.uid != 0 && fs::symlink_metadata(&home).is_err() && fs::create_dir_all(&home).is_ok() {
            let _ = std::os::unix::fs::lchown(&home, Some(u.uid), Some(u.gid));
        }
    }
}

/// The box's name server, at 127.0.0.1:53. The box looks no names up itself (the door does,
/// for each request through it), so every question gets "no such name" at once: a program
/// that tries anyway fails in a moment instead of waiting for many seconds.
fn name_server() {
    let sock = match std::net::UdpSocket::bind("127.0.0.1:53") {
        Ok(s) => s,
        Err(e) => {
            eprintln!("nakedboxd: name server: {e}");
            std::thread::sleep(Duration::from_secs(5));
            return;
        }
    };
    let mut b = [0u8; 1500];
    loop {
        let Ok((n, from)) = sock.recv_from(&mut b) else { continue };
        if let Some(r) = no_such_name(&b[..n]) {
            let _ = sock.send_to(&r, from);
        }
    }
}

/// The answer "no such name" (NXDOMAIN) to a DNS question. Not "refused": musl's resolver
/// (Alpine) ignores that answer and waits for its time-out.
fn no_such_name(q: &[u8]) -> Option<Vec<u8>> {
    if q.len() < 12 || q[2] & 0x80 != 0 {
        return None;
    }
    let qd = u16::from_be_bytes([q[4], q[5]]);
    // the first question: a name, then its type and class
    let mut i = 12;
    if qd > 0 {
        loop {
            let l = *q.get(i)? as usize;
            i += 1;
            if l == 0 {
                break;
            }
            if l & 0xc0 != 0 {
                return None;
            }
            i += l;
        }
        i += 4;
        if i > q.len() {
            return None;
        }
    }
    let mut r = Vec::with_capacity(i);
    r.extend_from_slice(&q[..2]);
    r.push(0x80 | (q[2] & 0x79));
    r.push(0x83);
    r.extend_from_slice(&u16::from(qd > 0).to_be_bytes());
    r.extend_from_slice(&[0; 6]);
    r.extend_from_slice(&q[12..i]);
    Some(r)
}

/// An image box's console: a root shell for you, in the agent's view of the box.
fn console() -> i32 {
    let img = ns::image().unwrap_or_default();
    let Some((f, _)) = ns::open() else {
        eprintln!("nakedboxd: the agent's view of the box is not ready");
        return 1;
    };
    let r = ns::ROOT;
    let shell = if Path::new(&format!("{r}/bin/bash")).exists() { "/bin/bash" } else { "/bin/sh" };
    let wd = if img.workdir.is_empty() { "/work".to_string() } else { img.workdir.clone() };
    let term = std::env::var("TERM").ok().filter(|t| !t.is_empty() && t != "linux" && t != "vt102").unwrap_or_else(|| "xterm-256color".into());
    let mut c = Command::new(shell);
    c.arg("-i").env_clear();
    let proxy = read_env_file();
    c.envs(image_env(&img, proxy.iter().any(|(k, _)| k == "https_proxy"), true));
    c.env("HOME", "/root").env("USER", "root").env("LOGNAME", "root").env("TERM", term).env("HOSTNAME", hostname());
    for (k, v) in proxy {
        c.env(k, v);
    }
    if let Err(e) = ns::enter(&f) {
        eprintln!("nakedboxd: {e}");
        return 1;
    }
    let _ = std::env::set_current_dir(&wd).or_else(|_| std::env::set_current_dir("/"));
    let e = c.exec();
    eprintln!("nakedboxd: {shell}: {e}");
    1
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let a1 = args.get(1).map(|s| s.as_str()).unwrap_or("");
    if a1.starts_with("--helper-") {
        std::process::exit(helper(&args));
    }
    match a1 {
        "--version" => {
            println!("nakedboxd {VERSION}");
            return;
        }
        "--setup-ns" => {
            let image = args.get(2).map(|s| s == "image").unwrap_or(false);
            if image {
                prepare_image_root();
            }
            match ns::setup(image) {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    eprintln!("nakedboxd: {e}");
                    std::process::exit(1);
                }
            }
        }
        "--build" if args.len() >= 4 => std::process::exit(unpack::build(&args[2], &args[3])),
        "--console" => std::process::exit(console()),
        "--dns" => {
            name_server();
            std::process::exit(1);
        }
        "--door" if args.len() >= 3 => std::process::exit(door::serve(&args[2], args.get(3).map(|s| s == "listen").unwrap_or(false))),
        "--door-fetch" if args.len() >= 5 => std::process::exit(door::fetch(&args[2], &args[3], &args[4])),
        _ => {}
    }
    let dev = args.get(1).cloned().unwrap_or_else(|| "/dev/ttyS1".into());
    let port = match OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(&dev) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("nakedboxd: cannot open {dev}: {e}");
            std::process::exit(1);
        }
    };
    make_raw(port.as_raw_fd());
    let image = if image_box() { ns::image() } else { None };
    let on_disk = fs::read_to_string("/run/disk").map(|s| s.trim() == "disk").unwrap_or(false);
    let (snaps, agent, workdir, shell, allow_root) = match &image {
        Some(img) => {
            let (total, _) = disk_size(DISK);
            // copies may use a quarter of the box's disk (256 MB to 8 GB)
            let cap = ((total / 4) as usize).clamp(256 << 20, 8 << 30);
            let lay = Layout {
                walk: UPPER.into(),
                view: ns::ROOT.into(),
                lower: Some(LOWER.into()),
                store: Some(PathBuf::from(COPIES)),
            };
            let mut s = Snaps::new(cap, false, lay);
            s.load_cache(Path::new(WALK_CACHE));
            let u = ns::user(ns::ROOT, &img.user);
            let wd = if img.workdir.is_empty() { "/work".to_string() } else { img.workdir.clone() };
            let sh = if Path::new(&format!("{}/bin/bash", ns::ROOT)).exists() { "/bin/bash" } else { "/bin/sh" };
            (s, u, wd, (sh.to_string(), false), true)
        }
        None => {
            let root = cmdline_has("nb.root=1");
            let lay = Layout::default();
            let agent = ns::User { name: "agent".into(), uid: AGENT_UID, gid: AGENT_GID, groups: vec![], home: "/home/agent".into() };
            (Snaps::new(store_cap(), !root, lay), agent, "/work".to_string(), ("/bin/sh".to_string(), true), root)
        }
    };
    let st = Arc::new(State {
        out: Mutex::new(port.try_clone().expect("dup port")),
        snaps: Mutex::new(snaps),
        step_lock: Mutex::new(()),
        browser: Mutex::new(None),
        browser_pid: AtomicU32::new(0),
        timeline: Mutex::new(vec![]),
        env: read_env_file(),
        allow_root,
        on_disk,
        started: Instant::now(),
        ns: ns::open(),
        image,
        agent,
        root_user: ns::User::root(),
        workdir,
        shell,
    });
    let t0 = Instant::now();
    let files = {
        let mut s = st.snaps.lock().unwrap();
        let t = s.take("boot", 0, "");
        s.last_post = Some(t.clone());
        if st.image.is_some() {
            // copies left from before that no file needs any more
            s.gc();
            if st.on_disk {
                s.save_cache(Path::new(WALK_CACHE));
            }
        }
        t.len()
    };
    let mut ready = json!({
        "event": "ready", "version": VERSION, "uptime_ms": uptime_ms(),
        "boot_snapshot_ms": t0.elapsed().as_millis() as u64, "files": files,
        "network": fs::read_to_string("/run/net").unwrap_or_default().trim(),
        "root_allowed": st.allow_root, "arch": arch(), "work_folder": st.workdir,
    });
    if let Some(img) = &st.image {
        ready["image"] = json!({"name": img.name, "digest": img.digest, "user": st.agent.name, "os": os_name()});
    }
    st.send(&ready);
    st.note(json!({"op":"boot","files":files}));
    let mut rd = BufReader::with_capacity(1 << 20, port);
    let mut line = Vec::new();
    loop {
        line.clear();
        match rd.read_until(b'\n', &mut line) {
            Ok(0) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Ok(_) => {}
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        }
        let l: &[u8] = {
            let mut l = &line[..];
            while let Some((&last, rest)) = l.split_last() {
                if last == b'\n' || last == b'\r' {
                    l = rest;
                } else {
                    break;
                }
            }
            l
        };
        if l.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_slice(l) {
            Ok(v) => v,
            Err(e) => {
                st.send(&json!({"id": null, "ok": false, "error": format!("bad request: {e}")}));
                continue;
            }
        };
        let st = st.clone();
        std::thread::spawn(move || {
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let res = handle(&st, &req);
            let v = match res {
                Ok(mut v) => {
                    v["id"] = id;
                    v["ok"] = json!(true);
                    v
                }
                Err(e) => json!({"id": id, "ok": false, "error": e}),
            };
            st.send(&v);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(env: &[(&str, &str)]) -> ns::Image {
        ns::Image {
            name: "node:22".into(),
            digest: "sha256:0".into(),
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            workdir: "/work".into(),
            user: "root".into(),
        }
    }

    fn get<'a>(v: &'a [(String, String)], k: &str) -> Option<&'a str> {
        v.iter().find(|(x, _)| x == k).map(|(_, y)| y.as_str())
    }

    #[test]
    fn a_program_that_ended_does_not_count_as_running() {
        assert!(alive_since(std::process::id()).is_some());
        let mut c = Command::new("sleep").arg("60").spawn().unwrap();
        let started = alive_since(c.id());
        assert!(started.is_some());
        // held still is not gone
        unsafe { libc::kill(c.id() as i32, libc::SIGSTOP) };
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(alive_since(c.id()), started);
        // ended, and still in the list because nobody has asked how it went
        unsafe { libc::kill(c.id() as i32, libc::SIGKILL) };
        let t0 = Instant::now();
        while alive_since(c.id()).is_some() && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(fs::metadata(format!("/proc/{}", c.id())).is_ok());
        assert_eq!(alive_since(c.id()), None);
        c.wait().unwrap();
        assert_eq!(alive_since(c.id()), None);
    }

    #[test]
    fn image_settings_keep_the_images_own() {
        let v = image_env(&img(&[("PATH", "/opt/bin:/usr/bin"), ("LANG", "de_DE.UTF-8")]), true, true);
        assert_eq!(get(&v, "PATH"), Some("/opt/bin:/usr/bin"));
        assert_eq!(get(&v, "LANG"), Some("de_DE.UTF-8"));
        assert_eq!(get(&v, "PIP_ROOT_USER_ACTION"), Some("ignore"));
        assert_eq!(get(&v, "NODE_USE_ENV_PROXY"), Some("1"));
        // no door, no proxy settings
        let v = image_env(&img(&[]), false, false);
        assert_eq!(get(&v, "NODE_USE_ENV_PROXY"), None);
        assert_eq!(get(&v, "PIP_ROOT_USER_ACTION"), None);
        assert_eq!(get(&v, "PATH"), Some(PATH_IMAGE));
    }

    #[test]
    fn node_proxy_warning_is_quiet_only_where_node_takes_the_flag() {
        let v = image_env(&img(&[("NODE_VERSION", "22.24.0")]), true, true);
        assert_eq!(get(&v, "NODE_OPTIONS"), Some("--disable-warning=UNDICI-EHPA"));
        let v = image_env(&img(&[("NODE_VERSION", "24.1.0"), ("NODE_OPTIONS", "--max-old-space-size=512")]), true, true);
        assert_eq!(get(&v, "NODE_OPTIONS"), Some("--max-old-space-size=512 --disable-warning=UNDICI-EHPA"));
        // Node 18 would refuse to start with it
        let v = image_env(&img(&[("NODE_VERSION", "18.20.8")]), true, true);
        assert_eq!(get(&v, "NODE_OPTIONS"), None);
        let v = image_env(&img(&[]), true, true);
        assert_eq!(get(&v, "NODE_OPTIONS"), None);
    }

    #[test]
    fn names_get_no_such_name_at_once() {
        // a question for pypi.org, type A, class IN, with the "recursion desired" bit
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        q.extend_from_slice(b"\x04pypi\x03org\x00\x00\x01\x00\x01");
        let r = no_such_name(&q).unwrap();
        assert_eq!(&r[..2], &[0x12, 0x34]);
        assert_eq!(r[2], 0x81);
        assert_eq!(r[3] & 0x0f, 3);
        assert_eq!(&r[4..6], &[0, 1]);
        assert_eq!(&r[12..], &q[12..]);
        // an answer is not a question; a broken name gets nothing
        assert!(no_such_name(&r).is_none());
        assert!(no_such_name(&q[..20]).is_none());
    }
}
