//! nakedboxd: the brain inside nakedbox.
//!
//! It speaks JSON lines over a serial port with the nakedbox host (a terminal
//! on your computer, or a browser tab). Every request is one line:
//!   {"id":1,"op":"run","cmd":"ls -la"}
//! and every answer is one line with the same id.
//!
//! Every step that can change files is wrapped in a checkpoint, so any step can
//! be undone, and each answer says exactly which files the step changed.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{lchown, symlink, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const AGENT_UID: u32 = 1000;
const AGENT_GID: u32 = 1000;
/// Files bigger than this are watched (size and time) but their bytes are not kept.
const BIG: u64 = 8 << 20;
/// Most bytes of file contents kept for all checkpoints together.
const STORE_CAP: usize = 160 << 20;
/// Automatic step checkpoints kept for undo.
const KEEP_STEPS: usize = 100;
/// Bytes kept from the start and from the end of each output stream.
const OUT_HALF: usize = 64 << 10;
const PATH_ENV: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const SKIP: &[&str] = &["/proc", "/sys", "/dev"];
const DIFF_CAP: usize = 48 << 10;

// ---------------------------------------------------------------- snapshots

#[derive(Clone, PartialEq, Debug)]
enum Kind {
    Dir,
    File { hash: u64, size: u64, kept: bool },
    Link(String),
    Other,
}

#[derive(Clone, Debug)]
struct Ent {
    kind: Kind,
    mode: u32,
    uid: u32,
    gid: u32,
    ino: u64,
    mt: (i64, i64),
    ct: (i64, i64),
}

type Tree = BTreeMap<String, Ent>;

struct Snap {
    name: String,
    /// automatic checkpoint taken before step `step`
    step: u64,
    tree: Arc<Tree>,
    ticks: u64,
    note: String,
}

struct Snaps {
    blobs: HashMap<u64, Arc<Vec<u8>>>,
    /// bytes held in `blobs`
    used: usize,
    /// soft limit for kept copies (old automatic checkpoints are dropped above it)
    cap: usize,
    /// when the agent is not root, files it cannot change are not copied
    skip_base: bool,
    list: Vec<Snap>,
    cache: Option<Arc<Tree>>,
    /// the second in which the look that filled `cache` began (a little early, to be safe)
    cache_at: i64,
    last_post: Option<Arc<Tree>>,
    step: u64,
    undo_base: Option<u64>,
}

fn fnv(data: &[u8]) -> u64 {
    // FNV-1a, 8 bytes at a time would be faster but this is plenty for a tiny box.
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl Snaps {
    fn new(cap: usize, skip_base: bool) -> Self {
        Snaps { blobs: HashMap::new(), used: 0, cap, skip_base, list: vec![], cache: None, cache_at: i64::MIN, last_post: None, step: 0, undo_base: None }
    }

    fn walk(&mut self) -> Arc<Tree> {
        let mut t = Tree::new();
        let prev = self.cache.clone();
        let began = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let trust = self.cache_at;
        self.walk_dir("/", &mut t, prev.as_deref(), trust);
        let t = Arc::new(t);
        self.cache = Some(t.clone());
        self.cache_at = (began - 0.05).floor() as i64;
        t
    }

    /// `trust`: a file whose time stamps are older than this second is unchanged if its stamps
    /// are. A newer one is read again: a disk keeps time stamps to the second (memory to a few
    /// milliseconds), so two quick writes in a row can leave the very same stamp.
    fn walk_dir(&mut self, dir: &str, t: &mut Tree, prev: Option<&Tree>, trust: i64) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        let names: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
        for name in names {
            let Some(name) = name.to_str() else { continue };
            let path = if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") };
            if SKIP.contains(&path.as_str()) {
                continue;
            }
            let Ok(md) = fs::symlink_metadata(&path) else { continue };
            let ft = md.file_type();
            let mut e = Ent {
                kind: Kind::Other,
                mode: md.mode() & 0o7777,
                uid: md.uid(),
                gid: md.gid(),
                ino: md.ino(),
                mt: (md.mtime(), md.mtime_nsec()),
                ct: (md.ctime(), md.ctime_nsec()),
            };
            if ft.is_dir() {
                e.kind = Kind::Dir;
                t.insert(path.clone(), e);
                self.walk_dir(&path, t, prev, trust);
                continue;
            }
            if ft.is_symlink() {
                e.kind = Kind::Link(fs::read_link(&path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
            } else if ft.is_file() {
                let size = md.len();
                let reuse = prev
                    .and_then(|p| p.get(&path))
                    .filter(|p| p.ino == e.ino && p.mt == e.mt && p.ct == e.ct && e.mt.0 < trust && e.ct.0 < trust)
                    .and_then(|p| match &p.kind {
                        Kind::File { size: s, kept, hash } if *s == size && (!*kept || self.blobs.contains_key(hash)) => {
                            Some(p.kind.clone())
                        }
                        _ => None,
                    });
                e.kind = match reuse {
                    Some(k) => k,
                    None => self.capture(&path, &md),
                };
            }
            t.insert(path, e);
        }
    }

    fn capture(&mut self, path: &str, md: &fs::Metadata) -> Kind {
        let size = md.len();
        // The agent cannot change root's read-only files outside its own folders, so a
        // copy of them would only cost memory. With --root everything is kept.
        let base = self.skip_base
            && md.uid() == 0
            && md.mode() & 0o022 == 0
            && !(path.starts_with("/work/") || path.starts_with("/home/") || path.starts_with("/tmp/"));
        // Hard stop at twice the soft limit, so a huge disk cannot eat the box's memory.
        if size > BIG || base || self.used + size as usize > 2 * self.cap {
            let mut key = Vec::new();
            for x in [size as i64, md.mtime(), md.mtime_nsec(), md.ino() as i64] {
                key.extend_from_slice(&x.to_le_bytes());
            }
            return Kind::File { hash: fnv(&key) | 1, size, kept: false };
        }
        match fs::read(path) {
            Ok(data) => {
                let h = fnv(&data);
                let size = data.len() as u64;
                if !self.blobs.contains_key(&h) {
                    self.used += data.len();
                    self.blobs.insert(h, Arc::new(data));
                }
                Kind::File { hash: h, size, kept: true }
            }
            Err(_) => Kind::File { hash: 0, size, kept: false },
        }
    }

    fn take(&mut self, name: &str, step: u64, note: &str) -> Arc<Tree> {
        let tree = self.walk();
        if step == 0 {
            self.list.retain(|s| s.name != name);
        }
        self.list.push(Snap { name: name.to_string(), step, tree: tree.clone(), ticks: ticks(), note: note.to_string() });
        self.prune();
        tree
    }

    fn bytes(&self) -> usize {
        self.used
    }

    fn prune(&mut self) {
        loop {
            let autos: Vec<usize> = self.list.iter().enumerate().filter(|(_, s)| s.step > 0).map(|(i, _)| i).collect();
            let over_count = autos.len() > KEEP_STEPS;
            let over_bytes = autos.len() > 1 && self.bytes() > self.cap;
            if !(over_count || over_bytes) {
                break;
            }
            self.list.remove(autos[0]);
            self.gc();
        }
    }

    fn gc(&mut self) {
        let mut live: HashSet<u64> = HashSet::new();
        let trees = self.list.iter().map(|s| s.tree.clone()).chain(self.cache.clone()).chain(self.last_post.clone());
        for t in trees {
            for e in t.values() {
                if let Kind::File { hash, kept: true, .. } = e.kind {
                    live.insert(hash);
                }
            }
        }
        self.blobs.retain(|h, _| live.contains(h));
        self.used = self.blobs.values().map(|b| b.len()).sum();
    }

    fn find(&self, name: &str) -> Option<&Snap> {
        if let Some(n) = name.strip_prefix("step-") {
            let n: u64 = n.parse().ok()?;
            return self.list.iter().find(|s| s.step == n);
        }
        self.list.iter().rev().find(|s| s.name == name && s.step == 0)
    }

    fn last_named(&self) -> &Snap {
        self.list.iter().rev().find(|s| s.step == 0).expect("boot checkpoint")
    }

    fn blob(&self, k: &Kind) -> Option<Arc<Vec<u8>>> {
        match k {
            Kind::File { hash, kept: true, .. } => self.blobs.get(hash).cloned(),
            _ => None,
        }
    }

    /// Put the files back the way they were in `target`.
    fn restore(&mut self, target: &Tree) -> (usize, usize, Vec<String>) {
        let cur = self.walk();
        let mut removed = 0;
        let mut restored = 0;
        let mut failed = vec![];
        for (p, e) in cur.iter().rev() {
            let gone = match target.get(p) {
                None => true,
                Some(t) => std::mem::discriminant(&t.kind) != std::mem::discriminant(&e.kind),
            };
            if gone {
                let r = if matches!(e.kind, Kind::Dir) { fs::remove_dir_all(p) } else { fs::remove_file(p) };
                match r {
                    Ok(_) => removed += 1,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => failed.push(format!("{p}: {e}")),
                }
            }
        }
        for (p, t) in target.iter() {
            let now = fs::symlink_metadata(p).ok();
            let same = now.is_some() && cur.get(p).map(|c| c.kind == t.kind).unwrap_or(false);
            match &t.kind {
                Kind::Dir => {
                    if now.is_none() {
                        match fs::create_dir(p) {
                            Ok(_) => restored += 1,
                            Err(e) => failed.push(format!("{p}: {e}")),
                        }
                    }
                }
                Kind::File { kept, .. } => {
                    if !same {
                        if !*kept {
                            failed.push(format!("{p}: not kept in checkpoints (too big, or the copy budget was full)"));
                            continue;
                        }
                        if let Some(b) = self.blob(&t.kind) {
                            let _ = fs::remove_file(p);
                            match fs::write(p, &b[..]) {
                                Ok(_) => restored += 1,
                                Err(e) => failed.push(format!("{p}: {e}")),
                            }
                        }
                    }
                }
                Kind::Link(to) => {
                    if !same {
                        let _ = fs::remove_file(p);
                        match symlink(to, p) {
                            Ok(_) => restored += 1,
                            Err(e) => failed.push(format!("{p}: {e}")),
                        }
                    }
                }
                Kind::Other => {}
            }
        }
        for (p, t) in target.iter().rev() {
            if matches!(t.kind, Kind::Other) {
                continue;
            }
            let Ok(md) = fs::symlink_metadata(p) else { continue };
            if md.uid() != t.uid || md.gid() != t.gid {
                let _ = lchown(p, Some(t.uid), Some(t.gid));
            }
            if !matches!(t.kind, Kind::Link(_)) && (md.mode() & 0o7777) != t.mode {
                let _ = fs::set_permissions(p, fs::Permissions::from_mode(t.mode));
            }
        }
        (restored, removed, failed)
    }
}

struct Changes {
    added: Vec<String>,
    modified: Vec<String>,
    deleted: Vec<String>,
    n_added: usize,
    n_modified: usize,
    n_deleted: usize,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.n_added + self.n_modified + self.n_deleted == 0
    }
    fn json(&self) -> Value {
        let cap = |v: &Vec<String>| -> Value {
            let mut v: Vec<Value> = v.iter().take(40).map(|s| json!(s)).collect();
            if v.len() == 40 {
                v.push(json!("..."));
            }
            Value::Array(v)
        };
        json!({
            "added": cap(&self.added), "modified": cap(&self.modified), "deleted": cap(&self.deleted),
            "counts": {"added": self.n_added, "modified": self.n_modified, "deleted": self.n_deleted}
        })
    }
    fn short(&self) -> String {
        if self.is_empty() {
            return "no file changes".into();
        }
        format!("+{} ~{} -{}", self.n_added, self.n_modified, self.n_deleted)
    }
}

fn parent(p: &str) -> &str {
    match p.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &p[..i],
    }
}

fn diff_trees(a: &Tree, b: &Tree) -> Changes {
    let mut c = Changes { added: vec![], modified: vec![], deleted: vec![], n_added: 0, n_modified: 0, n_deleted: 0 };
    let show = |p: &str, e: &Ent| if matches!(e.kind, Kind::Dir) { format!("{p}/") } else { p.to_string() };
    for (p, e) in b {
        match a.get(p) {
            None => {
                c.n_added += 1;
                if a.contains_key(parent(p)) || parent(p) == "/" {
                    c.added.push(show(p, e));
                }
            }
            Some(o) => {
                let kind_changed = std::mem::discriminant(&o.kind) != std::mem::discriminant(&e.kind);
                let content = !matches!(e.kind, Kind::Dir) && o.kind != e.kind;
                let meta = o.mode != e.mode || o.uid != e.uid || o.gid != e.gid;
                if kind_changed || content || meta {
                    c.n_modified += 1;
                    c.modified.push(show(p, e));
                }
            }
        }
    }
    for (p, e) in a {
        if !b.contains_key(p) {
            c.n_deleted += 1;
            if b.contains_key(parent(p)) || parent(p) == "/" {
                c.deleted.push(show(p, e));
            }
        }
    }
    c
}

fn text_of(b: &Option<Arc<Vec<u8>>>) -> Option<&str> {
    match b {
        None => Some(""),
        Some(v) if v.len() <= 256 << 10 => std::str::from_utf8(v).ok(),
        _ => None,
    }
}

fn unified(s: &Snaps, a: &Tree, b: &Tree, ch: &Changes) -> String {
    let mut out = String::new();
    let mut paths: Vec<&String> = vec![];
    for (p, e) in b {
        if matches!(e.kind, Kind::File { .. }) && a.get(p).map(|o| o.kind != e.kind).unwrap_or(true) {
            paths.push(p);
        }
    }
    for (p, e) in a {
        if matches!(e.kind, Kind::File { .. }) && !b.contains_key(p) {
            paths.push(p);
        }
    }
    let _ = ch;
    for p in paths {
        if out.len() > DIFF_CAP {
            out.push_str("... (more changes, diff cut)\n");
            break;
        }
        let old = a.get(p).and_then(|e| s.blob(&e.kind));
        let new = b.get(p).and_then(|e| s.blob(&e.kind));
        let (Some(o), Some(n)) = (text_of(&old), text_of(&new)) else {
            out.push_str(&format!("Binary or big file changed: {p}\n"));
            continue;
        };
        let d = similar::TextDiff::from_lines(o, n);
        let u = d.unified_diff().context_radius(2).header(&format!("a{p}"), &format!("b{p}")).to_string();
        out.push_str(&u);
    }
    if out.len() > DIFF_CAP + 4096 {
        let mut cut = DIFF_CAP + 4096;
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("\n... (diff cut)\n");
    }
    out
}

// ---------------------------------------------------------------- helpers

fn ticks() -> u64 {
    let s = fs::read_to_string("/proc/uptime").unwrap_or_default();
    let secs: f64 = s.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
    (secs * 100.0) as u64
}

fn uptime_ms() -> u64 {
    ticks() * 10
}

fn proc_start(pid: u32) -> Option<u64> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 2..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

fn agent_pids() -> Vec<(u32, u64)> {
    let mut v = vec![];
    if let Ok(rd) = fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
            let Ok(md) = fs::metadata(format!("/proc/{pid}")) else { continue };
            if md.uid() == AGENT_UID {
                if let Some(st) = proc_start(pid) {
                    v.push((pid, st));
                }
            }
        }
    }
    v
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

fn agent_cmd(prog: &str, root: bool, extra_env: &[(String, String)]) -> Command {
    let mut c = Command::new(prog);
    let (home, user) = if root { ("/root", "root") } else { ("/home/agent", "agent") };
    c.env_clear()
        .env("PATH", PATH_ENV)
        .env("HOME", home)
        .env("USER", user)
        .env("LOGNAME", user)
        .env("SHELL", "/bin/sh")
        .env("TERM", "dumb")
        .env("LANG", "C.UTF-8")
        .env("HOSTNAME", "nakedbox");
    for (k, v) in extra_env {
        c.env(k, v);
    }
    if !root {
        c.uid(AGENT_UID).gid(AGENT_GID);
    }
    c
}

fn resolve(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/work/{path}")
    }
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
        let mut c = agent_cmd("/usr/bin/nakedeye", false, env);
        c.arg("mcp").current_dir("/work").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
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
    env: Vec<(String, String)>,
    allow_root: bool,
    /// /work is on the box's own disk (not in memory)
    on_disk: bool,
    started: Instant,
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

    /// Run `f` as a numbered step: checkpoint before, report changed files after.
    fn step<F: FnOnce(&State) -> Result<Value, String>>(&self, what: Value, f: F) -> Result<Value, String> {
        let _g = self.step_lock.lock().unwrap();
        let (n, pre, drift) = {
            let mut s = self.snaps.lock().unwrap();
            s.step += 1;
            let n = s.step;
            let pre = s.take(&format!("step-{n}"), n, &what.to_string());
            let drift = s.last_post.as_ref().map(|lp| diff_trees(lp, &pre));
            s.undo_base = None;
            (n, pre, drift)
        };
        let t0 = Instant::now();
        let res = f(self);
        let post = {
            let mut s = self.snaps.lock().unwrap();
            let post = s.walk();
            s.last_post = Some(post.clone());
            post
        };
        let ch = diff_trees(&pre, &post);
        let mut entry = json!({"step": n, "ms": t0.elapsed().as_millis() as u64, "changes": ch.short()});
        if let Value::Object(m) = &what {
            for (k, v) in m {
                entry[k] = v.clone();
            }
        }
        match res {
            Ok(mut v) => {
                v["step"] = json!(n);
                v["changes"] = ch.json();
                if let Some(d) = drift.filter(|d| !d.is_empty()) {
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
    let cwd = resolve(s(r, "cwd").unwrap_or("/work"));
    if !fs::metadata(&cwd).map(|m| m.is_dir()).unwrap_or(false) {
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
        let mut c = agent_cmd("/bin/sh", root, &env);
        c.arg("-l").arg("-c").arg(&cmd).current_dir(&cwd).process_group(0);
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
    let mut c = agent_cmd("/proc/self/exe", false, &st.env);
    c.args(args).current_dir("/work");
    c
}

fn op_read(st: &State, r: &Value) -> Result<Value, String> {
    let path = resolve(s(r, "path").ok_or("path is required")?);
    let max = r.get("max_bytes").and_then(|v| v.as_u64()).unwrap_or(4 << 20).min(64 << 20);
    let o = helper_cmd(st, &["--helper-read", &path, &max.to_string()])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
    }
    let data = o.stdout;
    if let Some(rest) = data.strip_prefix(b"DIR\n") {
        return Ok(json!({"path": path, "dir": true, "entries": String::from_utf8_lossy(rest)}));
    }
    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(data.len() as u64);
    let truncated = (data.len() as u64) < size;
    let force_b64 = s(r, "encoding") == Some("base64");
    match (force_b64, std::str::from_utf8(&data)) {
        (false, Ok(t)) => Ok(json!({"path": path, "size": size, "encoding": "utf8", "content": t, "truncated": truncated})),
        _ => Ok(json!({"path": path, "size": size, "encoding": "base64", "content": b64enc(&data), "truncated": truncated})),
    }
}

fn op_write(st: &State, r: &Value) -> Result<Value, String> {
    let path = resolve(s(r, "path").ok_or("path is required")?);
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

fn kill_after(st: &State, t: u64) -> usize {
    let bpid = st.browser_pid.load(Ordering::SeqCst);
    let mut n = 0;
    for (pid, start) in agent_pids() {
        if start >= t && pid != bpid {
            unsafe {
                libc::kill(pid as i32, libc::SIGKILL);
            }
            n += 1;
        }
    }
    n
}

fn do_rewind(st: &State, target: Arc<Tree>, t: u64, label: &str) -> Result<Value, String> {
    let _g = st.step_lock.lock().unwrap();
    let t0 = Instant::now();
    let killed = kill_after(st, t);
    if killed > 0 {
        std::thread::sleep(Duration::from_millis(30));
    }
    let mut s = st.snaps.lock().unwrap();
    let before = s.walk();
    let (restored, removed, failed) = s.restore(&target);
    let after = s.walk();
    s.last_post = Some(after.clone());
    let left = diff_trees(&target, &after);
    let undone = diff_trees(&before, &after);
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
    let files = tree.values().filter(|e| matches!(e.kind, Kind::File { .. })).count();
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
    let ch = diff_trees(&base, &now);
    let mut v = json!({"since": label, "changes": ch.json()});
    if with_diff {
        v["diff"] = json!(unified(&s, &base, &now, &ch));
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

fn op_info(st: &State) -> Result<Value, String> {
    let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let kb = |k: &str| -> u64 {
        mem.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|x| x.parse().ok()).unwrap_or(0)
    };
    let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
    let root = std::ffi::CString::new("/work").unwrap();
    let (dtot, dfree) = if unsafe { libc::statvfs(root.as_ptr(), &mut sv) } == 0 {
        ((sv.f_blocks as u64 * sv.f_frsize as u64) / 1024, (sv.f_bavail as u64 * sv.f_frsize as u64) / 1024)
    } else {
        (0, 0)
    };
    let disk_kind = fs::read_to_string("/run/disk").unwrap_or_default().trim().to_string();
    let cpus = fs::read_to_string("/proc/cpuinfo").unwrap_or_default().lines().filter(|l| l.starts_with("processor")).count();
    let procs = fs::read_dir("/proc").map(|r| r.flatten().filter(|e| e.file_name().to_str().map(|s| s.parse::<u32>().is_ok()).unwrap_or(false)).count()).unwrap_or(0);
    let s = st.snaps.lock().unwrap();
    Ok(json!({
        "nakedbox": VERSION,
        "kernel": fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default().trim(),
        "arch": "i686 (32-bit x86)",
        "uptime_ms": uptime_ms(),
        "memory_mb": {"total": kb("MemTotal:") / 1024, "available": kb("MemAvailable:") / 1024},
        "disk_mb": {"total": dtot / 1024, "free": dfree / 1024, "kind": if disk_kind == "disk" { "disk" } else { "memory" },
            "note": if disk_kind == "disk" { "/work is on the box's own disk and survives restarts" } else { "the whole disk lives in memory" }},
        "cpus": cpus,
        "hostname": fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim(),
        "checkpoint_mb": {"used": s.used >> 20, "limit": s.cap >> 20},
        "network": fs::read_to_string("/run/net").unwrap_or_default().trim(),
        "processes": procs,
        "you_are": "agent (uid 1000), home /home/agent, work folder /work",
        "steps": s.step,
        "checkpoints": s.list.iter().filter(|x| x.step == 0).map(|x| x.name.clone()).collect::<Vec<_>>(),
        "daemon_up_ms": st.started.elapsed().as_millis() as u64,
    }))
}

fn op_timeline(st: &State, r: &Value) -> Result<Value, String> {
    let last = r.get("last").and_then(|v| v.as_u64()).unwrap_or(100) as usize;
    let t = st.timeline.lock().unwrap();
    let start = t.len().saturating_sub(last);
    Ok(json!({"timeline": t[start..].to_vec(), "total": t.len()}))
}

/// Write /work out to the box's disk now. A box can be cut off at any moment (its
/// computer shuts down, the emulator is killed), and without this the last half
/// minute of finished work would still be only in memory.
fn flush_work() {
    if let Ok(f) = File::open("/work") {
        unsafe {
            libc::syncfs(f.as_raw_fd());
        }
    }
}

fn handle(st: &State, r: &Value) -> Result<Value, String> {
    let op = s(r, "op").unwrap_or("");
    let out = handle_op(st, op, r);
    if st.on_disk && matches!(op, "run" | "write" | "rewind" | "undo") {
        flush_work();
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
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                unsafe {
                    // Stop every program, write everything out and close the disk cleanly.
                    libc::kill(-1, libc::SIGKILL);
                    libc::sync();
                    let work = std::ffi::CString::new("/work").unwrap();
                    libc::mount(std::ptr::null(), work.as_ptr(), std::ptr::null(), libc::MS_REMOUNT | libc::MS_RDONLY, std::ptr::null());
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 && args[1].starts_with("--helper-") {
        std::process::exit(helper(&args));
    }
    if args.iter().any(|a| a == "--version") {
        println!("nakedboxd {VERSION}");
        return;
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
    let st = Arc::new(State {
        out: Mutex::new(port.try_clone().expect("dup port")),
        snaps: Mutex::new(Snaps::new(store_cap(), !cmdline_has("nb.root=1"))),
        step_lock: Mutex::new(()),
        browser: Mutex::new(None),
        browser_pid: AtomicU32::new(0),
        timeline: Mutex::new(vec![]),
        env: read_env_file(),
        allow_root: cmdline_has("nb.root=1"),
        on_disk: fs::read_to_string("/run/disk").map(|s| s.trim() == "disk").unwrap_or(false),
        started: Instant::now(),
    });
    let t0 = Instant::now();
    let files = {
        let mut s = st.snaps.lock().unwrap();
        let t = s.take("boot", 0, "");
        s.last_post = Some(t.clone());
        t.len()
    };
    st.send(&json!({
        "event": "ready", "version": VERSION, "uptime_ms": uptime_ms(),
        "boot_snapshot_ms": t0.elapsed().as_millis() as u64, "files": files,
        "network": fs::read_to_string("/run/net").unwrap_or_default().trim(),
        "root_allowed": st.allow_root,
    }));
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
