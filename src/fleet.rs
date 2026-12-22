//! Many tiny computers on one machine.
//!
//! A named box (`nakedbox new web --cpus 2 --mem 1G --disk 10G`) is kept in
//! ~/.nakedbox/boxes/NAME and runs in the background under a small owner
//! process (`nakedbox __box NAME`). Every running box, named or started by an
//! agent through `nakedbox mcp`, answers on a control socket in
//! /tmp/nakedbox-UID, a folder only your user can open. That socket is how
//! `nakedbox ls`, the panel and agents find and steer each box.

use crate::flight::{self, Flight, NetTail};
use crate::vm::{self, fmt_mb, BoxVm, Opts};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Disk for a named box when you do not say (sparse: only what is written takes space).
pub const DEFAULT_DISK_MB: u64 = 2048;
/// Most boxes one `new` makes at once.
pub const MAX_COUNT: u32 = 200;

// ------------------------------------------------------------------ where things live

pub fn home_dir() -> PathBuf {
    match std::env::var_os("NAKEDBOX_HOME") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => crate::image::home().join(".nakedbox"),
    }
}

pub fn boxes_dir() -> PathBuf {
    home_dir().join("boxes")
}

pub fn box_dir(name: &str) -> PathBuf {
    boxes_dir().join(name)
}

pub fn sock_path(name: &str) -> PathBuf {
    vm::run_base().join(format!("{name}.sock"))
}

pub fn box_rundir(name: &str) -> PathBuf {
    vm::run_base().join(format!("box-{name}"))
}

/// Box names: a to z, 0 to 9 and dashes, up to 32 characters.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 32
        && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !n.starts_with('-')
        && !n.ends_with('-')
}

fn natural_key(s: &str) -> (String, u64, String) {
    let cut = s.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    (s[..cut].to_string(), s[cut..].parse().unwrap_or(0), s.to_string())
}

fn log(msg: &str) {
    eprintln!("{} {msg}", flight::local(flight::now(), "%Y-%m-%d %H:%M:%S"));
}

// ------------------------------------------------------------------ one runner per box

/// Held by whatever runs a box: its owner process, or an agent's `nakedbox mcp`.
pub struct Lock(#[allow(dead_code)] File);

pub fn try_lock(name: &str) -> Option<Lock> {
    if !valid_name(name) {
        return None;
    }
    let base = vm::run_base_ready().ok()?;
    let f = OpenOptions::new().create(true).truncate(false).write(true).open(base.join(format!("{name}.lock"))).ok()?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Some(Lock(f))
    } else {
        None
    }
}

pub fn in_use(name: &str) -> bool {
    try_lock(name).is_none()
}

// ------------------------------------------------------------------ what a named box is

#[derive(Clone, Debug)]
pub struct Spec {
    pub name: String,
    pub cpus: u32,
    pub mem: u32,
    pub disk_mb: u64,
    pub net: bool,
    pub root: bool,
    pub allow: Vec<String>,
    /// when not empty: the only sites this box may reach
    pub only: Vec<String>,
    pub share: PathBuf,
    pub created: f64,
    /// the image it works in (as asked for) and the exact one it was made from
    pub image: Option<String>,
    pub image_digest: Option<String>,
}

impl Spec {
    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "cpus": self.cpus, "mem_mb": self.mem, "disk_mb": self.disk_mb, "net": self.net,
               "root": self.root, "allow": self.allow, "only": self.only, "share": self.share, "created": self.created,
               "image": self.image, "image_digest": self.image_digest})
    }

    fn from_json(v: &Value) -> Option<Spec> {
        Some(Spec {
            name: v["name"].as_str()?.to_string(),
            cpus: v["cpus"].as_u64().unwrap_or(1) as u32,
            mem: v["mem_mb"].as_u64().unwrap_or(256) as u32,
            disk_mb: v["disk_mb"].as_u64().unwrap_or(0),
            net: v["net"].as_bool().unwrap_or(true),
            root: v["root"].as_bool().unwrap_or(false),
            allow: v["allow"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
            only: v["only"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
            share: v["share"].as_str().map(PathBuf::from).unwrap_or_else(crate::image::home),
            created: v["created"].as_f64().unwrap_or(0.0),
            image: v["image"].as_str().map(String::from),
            image_digest: v["image_digest"].as_str().map(String::from),
        })
    }

    pub fn disk_path(&self) -> Option<PathBuf> {
        (self.disk_mb > 0).then(|| box_dir(&self.name).join("disk.img"))
    }

    pub fn opts(&self) -> Opts {
        Opts {
            mem: self.mem,
            cpus: self.cpus,
            disk_mb: self.disk_mb,
            disk_path: self.disk_path(),
            name: Some(self.name.clone()),
            net: self.net,
            root: self.root,
            allow: self.allow.clone(),
            only: self.only.clone(),
            share: self.share.clone(),
            image: self.image.clone(),
            image_digest: self.image_digest.clone(),
            // a box starting in the background has nobody to tell
            progress: false,
            ..Opts::default()
        }
    }

    pub fn sizes(&self) -> String {
        sizes_text(self.cpus, self.mem, self.disk_mb)
    }
}

/// Named boxes and the image (digest) each was made from.
pub fn image_users() -> Vec<(String, String)> {
    registered().into_iter().filter_map(|n| load(&n).ok()).filter_map(|s| s.image_digest.map(|d| (s.name, d))).collect()
}

pub fn sizes_text(cpus: u32, mem: u32, disk_mb: u64) -> String {
    format!(
        "{cpus} CPU{}, {} memory, {}",
        if cpus == 1 { "" } else { "s" },
        fmt_mb(mem as u64),
        if disk_mb == 0 { "files in memory".to_string() } else { format!("{} disk", fmt_mb(disk_mb)) }
    )
}

pub fn load(name: &str) -> Result<Spec, String> {
    if !valid_name(name) {
        return Err(format!("there is no box called {name} (see nakedbox ls)"));
    }
    let p = box_dir(name).join("box.json");
    let s = fs::read_to_string(&p).map_err(|_| format!("there is no box called {name} (see nakedbox ls)"))?;
    let v: Value = serde_json::from_str(&s).map_err(|e| format!("{}: {e}", p.display()))?;
    Spec::from_json(&v).ok_or_else(|| format!("{} is damaged", p.display()))
}

fn save(s: &Spec) -> Result<(), String> {
    let d = box_dir(&s.name);
    crate::image::private_dir(&boxes_dir()).map_err(|e| format!("{}: {e}", boxes_dir().display()))?;
    fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let tmp = d.join("box.json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&s.to_json()).unwrap_or_default()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, d.join("box.json")).map_err(|e| e.to_string())
}

pub fn is_registered(name: &str) -> bool {
    valid_name(name) && box_dir(name).join("box.json").is_file()
}

/// Names of the boxes you made, in a natural order (box-2 before box-10).
pub fn registered() -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(boxes_dir())
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join("box.json").is_file())
                .filter_map(|e| e.file_name().to_str().map(String::from))
                .filter(|n| valid_name(n))
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|a| natural_key(a));
    v
}

/// Names of every box that has a control socket right now.
fn socket_names() -> Vec<String> {
    fs::read_dir(vm::run_base())
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".sock")).map(String::from))
                .filter(|n| valid_name(n))
                .collect()
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------------ this computer

/// (total, available) memory of this computer in MB.
pub fn host_mem_mb() -> (f64, f64) {
    #[cfg(target_os = "linux")]
    {
        let s = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let kb = |k: &str| -> f64 { s.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) };
        (kb("MemTotal:") / 1024.0, kb("MemAvailable:") / 1024.0)
    }
    #[cfg(target_os = "macos")]
    {
        let mut total: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        let name = std::ffi::CString::new("hw.memsize").unwrap();
        unsafe { libc::sysctlbyname(name.as_ptr(), &mut total as *mut u64 as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
        let out = Command::new("vm_stat").output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let page: f64 = out.lines().next().and_then(|l| l.split("page size of ").nth(1)).and_then(|x| x.split_whitespace().next()).and_then(|x| x.parse().ok()).unwrap_or(16384.0);
        let pages = |k: &str| -> f64 { out.lines().find(|l| l.starts_with(k)).and_then(|l| l.split(':').nth(1)).and_then(|x| x.trim().trim_end_matches('.').parse::<f64>().ok()).unwrap_or(0.0) };
        let avail = (pages("Pages free") + pages("Pages inactive") + pages("Pages speculative") + pages("Pages purgeable")) * page;
        (total as f64 / 1048576.0, avail / 1048576.0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (0.0, 0.0)
    }
}

/// CPU time a process has used, in seconds.
#[cfg_attr(target_os = "macos", allow(deprecated))] // libc would rather have us add a crate for the clock's unit
pub fn proc_cpu_seconds(pid: u32) -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = s.get(s.rfind(')')? + 2..)?;
        let f: Vec<&str> = rest.split_whitespace().collect();
        let ut: f64 = f.get(11)?.parse().ok()?;
        let st: f64 = f.get(12)?.parse().ok()?;
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        Some((ut + st) / hz.max(1.0))
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTASKINFO, 0, &mut info as *mut _ as *mut libc::c_void, sz) };
        if n < sz {
            return None;
        }
        let mut tb = libc::mach_timebase_info { numer: 0, denom: 0 };
        unsafe { libc::mach_timebase_info(&mut tb) };
        let ticks = (info.pti_total_user + info.pti_total_system) as f64;
        Some(ticks * tb.numer.max(1) as f64 / tb.denom.max(1) as f64 / 1e9)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Memory a process really holds, in MB (its fair share of pages shared with other boxes).
pub fn proc_mem_mb(pid: u32) -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let field = |file: &str, key: &str| -> Option<f64> {
            let s = fs::read_to_string(format!("/proc/{pid}/{file}")).ok()?;
            let l = s.lines().find(|l| l.starts_with(key))?;
            l[key.len()..].trim().trim_end_matches("kB").trim().parse::<f64>().ok().map(|kb| kb / 1024.0)
        };
        field("smaps_rollup", "Pss:").or_else(|| field("status", "VmRSS:"))
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let n = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTASKINFO, 0, &mut info as *mut _ as *mut libc::c_void, sz) };
        (n >= sz).then(|| info.pti_resident_size as f64 / 1048576.0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Space a sparse disk file really takes on your disk, in MB.
pub fn allocated_mb(p: &Path) -> f64 {
    fs::metadata(p).map(|m| m.blocks() as f64 * 512.0 / 1048576.0).unwrap_or(0.0)
}

/// Free space where boxes keep their disks, in MB.
pub fn host_disk_free_mb() -> f64 {
    let d = boxes_dir();
    let probe = if d.exists() { d } else { home_dir().parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/")) };
    let Ok(c) = std::ffi::CString::new(probe.to_string_lossy().as_bytes()) else { return 0.0 };
    let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut sv) } != 0 {
        return 0.0;
    }
    sv.f_bavail as f64 * sv.f_frsize as f64 / 1048576.0
}

pub fn host_info() -> Value {
    let (total, avail) = host_mem_mb();
    let (_, accel) = vm::accel();
    json!({
        "cpus": vm::host_cpus(),
        "mem_total_mb": total.round(),
        "mem_free_mb": avail.round(),
        "disk_free_mb": host_disk_free_mb().round(),
        "accel": accel,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    })
}

// ------------------------------------------------------------------ a running box, shared

#[derive(Clone, Default)]
pub struct Usage {
    pub cpu_pct: f64,
    pub mem_mb: f64,
    pub disk_used_mb: f64,
}

/// One running box as its runner sees it. The control socket, the usage
/// sampler and the agent (for boxes started by `nakedbox mcp`) all share it.
pub struct Shared {
    pub name: String,
    /// "box" for a named box, "agent" for a box an agent started with nakedbox mcp
    pub kind: &'static str,
    /// sizes, network and image (an agent can change its image with reset)
    pub spec: Mutex<Value>,
    pub vm: Mutex<Option<Arc<BoxVm>>>,
    pub flight: Mutex<Option<Flight>>,
    pub net: Mutex<NetTail>,
    pub client: Mutex<String>,
    pub state: Mutex<String>,
    pub error: Mutex<String>,
    pub stop: AtomicBool,
    pub removed: AtomicBool,
    pub usage: Mutex<Usage>,
    pub disk_path: Option<PathBuf>,
}

impl Shared {
    pub fn new(name: &str, kind: &'static str, spec: Value, disk_path: Option<PathBuf>) -> Arc<Shared> {
        Arc::new(Shared {
            name: name.to_string(),
            kind,
            spec: Mutex::new(spec),
            vm: Mutex::new(None),
            flight: Mutex::new(None),
            net: Mutex::new(NetTail::default()),
            client: Mutex::new(String::new()),
            state: Mutex::new("starting".into()),
            error: Mutex::new(String::new()),
            stop: AtomicBool::new(false),
            removed: AtomicBool::new(false),
            usage: Mutex::new(Usage::default()),
            disk_path,
        })
    }

    /// The running box, if there is one.
    pub fn vm(&self) -> Result<Arc<BoxVm>, String> {
        match self.vm.lock().unwrap().clone() {
            Some(v) if v.alive() => Ok(v),
            _ => Err(format!("box {} is not running", self.name)),
        }
    }

    pub fn set_state(&self, s: &str) {
        *self.state.lock().unwrap() = s.to_string();
    }

    /// Network requests the box made through its door since the last look.
    pub fn take_net(&self) -> Vec<Value> {
        let rd = self.vm.lock().unwrap().as_ref().map(|v| v.rundir.clone());
        match rd {
            Some(rd) => self.net.lock().unwrap().take(&rd),
            None => vec![],
        }
    }

    pub fn record(&self, v: Value) {
        if let Some(f) = self.flight.lock().unwrap().as_mut() {
            f.record(v);
        }
    }

    pub fn stats(&self) -> Value {
        let vm = self.vm.lock().unwrap().clone();
        let mut u = self.usage.lock().unwrap().clone();
        // just started: the once-a-second sampler has not seen the box yet
        if u.mem_mb == 0.0 {
            if let Some(vm) = &vm {
                u.mem_mb = proc_mem_mb(vm.qemu_pid).unwrap_or(0.0);
            }
        }
        let mut state = self.state.lock().unwrap().clone();
        let r1 = |x: f64| (x * 10.0).round() / 10.0;
        let spec = self.spec.lock().unwrap().clone();
        let mut v = json!({
            "name": self.name, "kind": self.kind, "pid": std::process::id(),
            "cpus": spec["cpus"], "mem_mb": spec["mem_mb"], "disk_mb": spec["disk_mb"],
            "net": spec["net"], "root": spec["root"], "allow": spec["allow"], "only": spec["only"], "image": spec["image"],
            "cpu_pct": r1(u.cpu_pct), "mem_used_mb": r1(u.mem_mb), "disk_used_mb": r1(u.disk_used_mb),
            "client": self.client.lock().unwrap().clone(),
            "error": self.error.lock().unwrap().clone(),
        });
        if let Some(f) = self.flight.lock().unwrap().as_ref() {
            v["flight"] = json!(f.path);
        }
        if let Some(vm) = vm {
            if state == "running" && !vm.alive() {
                state = "stopped".into();
            } else if state == "running" && vm.paused.load(Ordering::SeqCst) {
                state = "paused".into();
            }
            let a = vm.activity.lock().unwrap().clone();
            v["qemu_pid"] = json!(vm.qemu_pid);
            if let Some(img) = &vm.image {
                v["image"] = json!(img.name);
                v["image_digest"] = json!(img.digest);
            }
            v["boot_ms"] = json!(vm.boot_ms);
            v["accel"] = json!(vm.accel);
            // ports of the box opened on this computer: [here, in the box]
            v["ports"] = json!(vm.ports().iter().map(|(h, b)| json!([h, b])).collect::<Vec<_>>());
            v["up_s"] = json!(r1(flight::now() - vm.started_at));
            v["calls"] = json!(a.calls);
            v["last"] = json!(a.last);
            v["last_t"] = json!(a.last_t);
        }
        v["state"] = json!(state);
        v
    }
}

/// Measure CPU and memory of the box's QEMU every second.
pub fn start_sampler(sh: Arc<Shared>) {
    std::thread::spawn(move || {
        let mut prev: Option<(u32, f64, Instant)> = None;
        loop {
            let vm = sh.vm.lock().unwrap().clone();
            let mut u = Usage::default();
            if let Some(vm) = vm {
                let pid = vm.qemu_pid;
                if let Some(cpu) = proc_cpu_seconds(pid) {
                    if let Some((ppid, pcpu, pt)) = prev {
                        let dt = pt.elapsed().as_secs_f64();
                        if ppid == pid && dt > 0.0 {
                            u.cpu_pct = ((cpu - pcpu) / dt * 100.0).max(0.0);
                        }
                    }
                    prev = Some((pid, cpu, Instant::now()));
                }
                u.mem_mb = proc_mem_mb(pid).unwrap_or(0.0);
            }
            if let Some(p) = &sh.disk_path {
                u.disk_used_mb = allocated_mb(p);
            }
            *sh.usage.lock().unwrap() = u;
            std::thread::sleep(Duration::from_millis(1000));
        }
    });
}

// ------------------------------------------------------------------ the control socket

pub fn serve_ctl(sh: Arc<Shared>) -> Result<(), String> {
    vm::run_base_ready()?;
    let path = sock_path(&sh.name);
    let _ = fs::remove_file(&path);
    let l = UnixListener::bind(&path).map_err(|e| format!("control socket {}: {e}", path.display()))?;
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { continue };
            let sh = sh.clone();
            std::thread::spawn(move || ctl_conn(&sh, c));
        }
    });
    Ok(())
}

fn ctl_conn(sh: &Arc<Shared>, c: UnixStream) {
    let Ok(mut w) = c.try_clone() else { return };
    for line in BufReader::new(c).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let resp = match ctl_op(sh, &req) {
            Ok(mut v) => {
                v["ok"] = json!(true);
                v
            }
            Err(e) => json!({"ok": false, "error": e}),
        };
        if writeln!(w, "{resp}").is_err() {
            break;
        }
    }
}

/// One line saying how a request to the box went (for the recording).
pub fn brief(req: &Value, v: &Value) -> String {
    match req["op"].as_str().unwrap_or("") {
        "run" => {
            if v["timed_out"] == json!(true) {
                "stopped (timeout)".into()
            } else if let Some(c) = v["code"].as_i64() {
                format!("exit code {c}")
            } else {
                "killed".into()
            }
        }
        "write" => format!("wrote {} bytes", v["bytes"]),
        "read" => {
            if v["dir"] == json!(true) {
                "listed a folder".into()
            } else {
                format!("read {} bytes", v["size"])
            }
        }
        "checkpoint" => format!("checkpoint {} saved", v["name"].as_str().unwrap_or("")),
        "rewind" | "undo" => format!("rewound to {}", v["rewound_to"].as_str().unwrap_or("?")),
        "web" => v["text"].as_str().unwrap_or("").lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(120).collect(),
        _ => String::new(),
    }
}

fn changes_of(v: &Value) -> String {
    for k in ["changes", "undone"] {
        if v.get(k).map(|c| c.is_object()).unwrap_or(false) {
            return crate::mcp::short_changes(&v[k]);
        }
    }
    String::new()
}

fn ctl_op(sh: &Arc<Shared>, req: &Value) -> Result<Value, String> {
    let op = req["op"].as_str().unwrap_or("");
    let who = req["who"].as_str().unwrap_or("you").to_string();
    match op {
        "stats" => Ok(sh.stats()),
        "guest" => {
            let inner = req["req"].clone();
            if !inner.is_object() {
                return Err("guest needs req".into());
            }
            if inner["op"] == json!("poweroff") {
                return Err("use stop to stop a box".into());
            }
            let vm = sh.vm()?;
            let timeout = req["timeout"].as_f64().unwrap_or(120.0).clamp(1.0, 7200.0);
            let t0 = Instant::now();
            let r = vm.call(inner.clone(), Duration::from_secs_f64(timeout));
            // looking at a box (the panel, nakedbox ls) is not a step worth recording
            if matches!(inner["op"].as_str(), Some("info" | "ping" | "timeline" | "checkpoints" | "changes")) && req["tool"].is_null() {
                return r.map(|v| json!({"result": v, "net": []}));
            }
            std::thread::sleep(Duration::from_millis(15));
            let net = sh.take_net();
            if req["record"] == json!(false) {
                return r.map(|v| json!({"result": v, "net": net}));
            }
            let (ok, result, files) = match &r {
                Ok(v) => (true, brief(&inner, v), changes_of(v)),
                Err(e) => (false, e.clone(), String::new()),
            };
            sh.record(json!({
                "tool": req["tool"].as_str().or(inner["op"].as_str()).unwrap_or("?"),
                "what": req["what"].as_str().map(String::from).unwrap_or_else(|| vm::summary(&inner)),
                "who": who, "ok": ok, "ms": t0.elapsed().as_millis() as u64, "result": result, "files": files, "net": net,
            }));
            r.map(|v| json!({"result": v, "net": net}))
        }
        "pause" | "resume" => {
            let vm = sh.vm()?;
            if op == "pause" {
                vm.pause()?;
            } else {
                vm.resume()?;
            }
            sh.record(json!({"tool": op, "what": format!("{op}d by {who}"), "who": who, "ok": true}));
            Ok(json!({}))
        }
        "stop" | "remove" => {
            sh.stop.store(true, Ordering::SeqCst);
            if sh.kind == "agent" {
                // an agent's box keeps nothing: pull the plug now
                sh.removed.store(true, Ordering::SeqCst);
                let vm = sh.vm.lock().unwrap().take();
                if let Some(vm) = vm {
                    vm.stop();
                }
                sh.set_state("removed");
                sh.record(json!({"tool": "remove", "what": format!("removed by {who}"), "who": who, "ok": true}));
            }
            Ok(json!({}))
        }
        "note" => {
            // an agent attached with nakedbox mcp --box records its own steps here
            if req["entry"].is_object() {
                sh.record(req["entry"].clone());
            }
            Ok(json!({}))
        }
        "expose" => {
            let port = req["port"].as_u64().filter(|p| (1..=65535).contains(p)).ok_or("port must be a number from 1 to 65535")? as u16;
            let host_port = req["host_port"].as_u64().filter(|p| *p <= 65535).unwrap_or(0) as u16;
            Ok(json!({"host_port": sh.vm()?.expose(port, host_port)?}))
        }
        other => Err(format!("unknown request {other}")),
    }
}

// ------------------------------------------------------------------ talking to a box

pub fn ctl(name: &str, req: &Value, timeout: Duration) -> Result<Value, String> {
    // (a name becomes a path: ../something is not a name)
    if !valid_name(name) {
        return Err(format!("there is no box called {name}"));
    }
    let mut s = UnixStream::connect(sock_path(name)).map_err(|_| format!("box {name} is not running"))?;
    s.set_read_timeout(Some(timeout)).ok();
    s.set_write_timeout(Some(Duration::from_secs(30))).ok();
    let mut line = req.to_string();
    line.push('\n');
    s.write_all(line.as_bytes()).map_err(|e| format!("box {name}: {e}"))?;
    let mut r = BufReader::new(s);
    let mut out = String::new();
    r.read_line(&mut out).map_err(|e| format!("box {name} did not answer in time ({e})"))?;
    if out.trim().is_empty() {
        return Err(format!("box {name} closed the connection"));
    }
    let v: Value = serde_json::from_str(&out).map_err(|e| format!("box {name}: {e}"))?;
    if v["ok"] == json!(true) {
        Ok(v)
    } else {
        Err(v["error"].as_str().unwrap_or("it said no").to_string())
    }
}

/// Send one request to the brain inside a running box. Returns its answer and the network requests it made.
pub fn guest(name: &str, req: Value, timeout_s: f64, who: &str) -> Result<(Value, Vec<Value>), String> {
    let v = ctl(name, &json!({"op":"guest","req":req,"timeout":timeout_s,"who":who}), Duration::from_secs_f64(timeout_s + 15.0))?;
    Ok((v["result"].clone(), v["net"].as_array().cloned().unwrap_or_default()))
}

pub fn stats(name: &str) -> Option<Value> {
    ctl(name, &json!({"op":"stats"}), Duration::from_secs(3)).ok()
}

fn running_state(st: &Value) -> bool {
    matches!(st["state"].as_str(), Some("running" | "paused"))
}

/// Every box on this computer: the ones you made (running or not) and boxes agents started.
pub fn all_boxes() -> Vec<Value> {
    let reg = registered();
    let regset: BTreeSet<String> = reg.iter().cloned().collect();
    let mut names: Vec<String> = reg.clone();
    let mut extra: Vec<String> = socket_names().into_iter().filter(|n| !regset.contains(n)).collect();
    extra.sort_by_key(|a| natural_key(a));
    names.extend(extra);
    let found: Vec<(String, Option<Value>)> = std::thread::scope(|s| {
        let hs: Vec<_> = names.iter().map(|n| s.spawn(move || (n.clone(), stats(n)))).collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let mut out = vec![];
    for (name, st) in found {
        match st {
            Some(v) if v["state"] != json!("removed") => out.push(v),
            _ if regset.contains(&name) => {
                let Ok(spec) = load(&name) else { continue };
                let used = spec.disk_path().map(|p| allocated_mb(&p)).unwrap_or(0.0);
                out.push(json!({
                    "name": name, "kind": "box", "state": if in_use(&name) { "starting" } else { "stopped" },
                    "cpus": spec.cpus, "mem_mb": spec.mem, "disk_mb": spec.disk_mb, "net": spec.net, "root": spec.root, "allow": spec.allow, "only": spec.only,
                    "image": spec.image,
                    "disk_used_mb": (used * 10.0).round() / 10.0, "error": last_log_error(&name).unwrap_or_default(),
                }));
            }
            _ => {
                // an agent's box that is gone: tidy its socket away
                if !in_use(&name) {
                    let _ = fs::remove_file(sock_path(&name));
                }
            }
        }
    }
    out
}

/// A short name for an agent's box, from the agent's name ("claude-code 2.1" gives claude-code).
pub fn agent_base(client: &str) -> String {
    let base = client.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    let mut s = String::new();
    for c in base.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.is_empty() && !s.ends_with('-') {
            s.push('-');
        }
    }
    let s: String = s.trim_matches('-').chars().take(20).collect();
    let s = s.trim_end_matches('-').to_string();
    if s.is_empty() || s == "unknown" {
        "agent".into()
    } else {
        s
    }
}

/// Claim the first free name like claude-code-1 for an agent's box.
pub fn claim_agent_name(base: &str) -> Result<(String, Lock), String> {
    for i in 1..100_000 {
        let n = format!("{base}-{i}");
        if !valid_name(&n) {
            break;
        }
        if is_registered(&n) {
            continue;
        }
        if let Some(l) = try_lock(&n) {
            return Ok((n, l));
        }
    }
    Err("could not find a free name for the box".into())
}

// ------------------------------------------------------------------ the owner process

static SIGNALLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SIGNALLED.store(true, Ordering::SeqCst);
}

/// `nakedbox __box NAME`: runs one named box in the background until it is stopped.
pub fn owner_main(name: &str) -> i32 {
    // a box that was just cut off: its previous runner may still be tidying up for a moment
    let t0 = Instant::now();
    let _lock = loop {
        if let Some(l) = try_lock(name) {
            break l;
        }
        if t0.elapsed() > Duration::from_secs(5) {
            log(&format!("nakedbox: box {name} is already running"));
            return 3;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let spec = match load(name) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("nakedbox: {e}"));
            return 2;
        }
    };
    unsafe {
        let h = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGTERM, h);
        libc::signal(libc::SIGINT, h);
        libc::signal(libc::SIGHUP, h);
    }
    let o = spec.opts();
    let sh = Shared::new(name, "box", spec.to_json(), o.disk_path.clone());
    if let Err(e) = serve_ctl(sh.clone()) {
        log(&format!("nakedbox: {e}"));
        return 1;
    }
    start_sampler(sh.clone());
    log(&format!("starting box {name} ({})", spec.sizes()));
    let vm = match BoxVm::boot(&o) {
        Ok(v) => Arc::new(v),
        Err(e) => {
            log(&format!("nakedbox: box {name} could not start: {e}"));
            *sh.error.lock().unwrap() = e;
            sh.set_state("failed");
            std::thread::sleep(Duration::from_millis(1500));
            let _ = fs::remove_file(sock_path(name));
            return 1;
        }
    };
    *sh.flight.lock().unwrap() = Some(Flight::new(json!({
        "box": name, "client": "nakedbox box", "version": env!("CARGO_PKG_VERSION"), "network": spec.net, "allow": spec.allow, "only": spec.only,
        "cpus": spec.cpus, "mem_mb": spec.mem, "disk_mb": spec.disk_mb,
    })));
    sh.record(json!({"tool":"boot","what": format!("box {name} ({}, {})", vm.accel, spec.sizes()),"ms": vm.boot_ms,"ok": true,
        "result": format!("ready in {} ms", vm.boot_ms)}));
    *sh.vm.lock().unwrap() = Some(vm.clone());
    sh.set_state("running");
    log(&format!("box {name} ready in {} ms ({})", vm.boot_ms, vm.accel));
    let why = loop {
        std::thread::sleep(Duration::from_millis(150));
        if sh.stop.load(Ordering::SeqCst) || SIGNALLED.load(Ordering::SeqCst) {
            break "stopped";
        }
        if !vm.alive() {
            break "turned off from inside";
        }
    };
    sh.set_state("stopping");
    vm.shutdown(Duration::from_secs(10));
    sh.record(json!({"tool":"stop","what": why,"ok": true}));
    sh.vm.lock().unwrap().take();
    sh.set_state("stopped");
    let _ = fs::remove_file(sock_path(name));
    log(&format!("box {name} {why}"));
    0
}

fn last_log_error(name: &str) -> Option<String> {
    let s = fs::read_to_string(box_dir(name).join("owner.log")).ok()?;
    let last = s.lines().rev().find(|l| !l.trim().is_empty())?;
    let msg = last.split_once(" nakedbox: ")?.1;
    Some(msg.to_string())
}

fn spawn_owner(name: &str) -> Result<Arc<AtomicBool>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let d = box_dir(name);
    let logp = d.join("owner.log");
    if fs::metadata(&logp).map(|m| m.len() > 1 << 20).unwrap_or(false) {
        let _ = fs::rename(&logp, d.join("owner.log.old"));
    }
    let logf = OpenOptions::new().create(true).append(true).open(&logp).map_err(|e| format!("{}: {e}", logp.display()))?;
    let mut cmd = Command::new(exe);
    cmd.arg("__box").arg(name).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::from(logf)).current_dir("/");
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not start box {name}: {e}"))?;
    let exited = Arc::new(AtomicBool::new(false));
    let ex = exited.clone();
    std::thread::spawn(move || {
        let _ = child.wait();
        ex.store(true, Ordering::SeqCst);
    });
    Ok(exited)
}

fn wait_ready(name: &str, exited: Option<&AtomicBool>, timeout: Duration) -> Result<Value, String> {
    let t0 = Instant::now();
    loop {
        if let Some(st) = stats(name) {
            match st["state"].as_str().unwrap_or("") {
                "running" | "paused" => return Ok(st),
                "failed" => return Err(st["error"].as_str().unwrap_or("it did not start").to_string()),
                _ => {}
            }
        } else if exited.map(|e| e.load(Ordering::SeqCst)).unwrap_or(false) {
            return Err(last_log_error(name).unwrap_or_else(|| "it stopped while starting".into()));
        }
        if t0.elapsed() > timeout {
            return Err(format!("it did not start within {} seconds", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Start boxes you made (all at once) and wait until each is ready.
pub fn start(names: &[String]) -> Vec<(String, Result<Value, String>, f64)> {
    let t0 = Instant::now();
    let mut waits: Vec<(String, Option<Arc<AtomicBool>>)> = vec![];
    let mut out = vec![];
    // say at once what is missing, instead of once per box after a wait
    if let Err(e) = crate::vm::find_qemu(&Opts::default()) {
        return names.iter().map(|n| (n.clone(), Err(e.clone()), 0.0)).collect();
    }
    // measured here once, so that many boxes starting together need not each do it
    let _ = crate::vm::host_tsc_khz();
    for n in names {
        if let Some(st) = stats(n) {
            if running_state(&st) || st["state"] == json!("starting") {
                waits.push((n.clone(), None));
                continue;
            }
        }
        match load(n).and_then(|_| spawn_owner(n)) {
            Ok(ex) => waits.push((n.clone(), Some(ex))),
            Err(e) => out.push((n.clone(), Err(e), 0.0)),
        }
    }
    let done: Vec<(String, Result<Value, String>, f64)> = std::thread::scope(|s| {
        let hs: Vec<_> = waits
            .iter()
            .map(|(n, ex)| {
                s.spawn(move || {
                    let r = wait_ready(n, ex.as_deref(), Duration::from_secs(180));
                    (n.clone(), r, t0.elapsed().as_secs_f64())
                })
            })
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    out.extend(done);
    out.sort_by_key(|(a, _, _)| natural_key(a));
    out
}

/// Stop a running box cleanly (its disk is written out first) and wait until it is off.
pub fn stop_box(name: &str) -> Result<(), String> {
    let st = stats(name).ok_or_else(|| format!("box {name} is not running"))?;
    ctl(name, &json!({"op":"stop"}), Duration::from_secs(5))?;
    if st["kind"] == json!("agent") {
        return Ok(());
    }
    let t0 = Instant::now();
    while in_use(name) {
        if t0.elapsed() > Duration::from_secs(25) {
            return Err(format!("box {name} did not stop in time"));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Ok(())
}

/// Delete a box and its disk (stopping it first). Its recordings stay.
pub fn remove_box(name: &str) -> Result<(), String> {
    if let Some(st) = stats(name) {
        if st["kind"] == json!("agent") {
            ctl(name, &json!({"op":"remove"}), Duration::from_secs(5))?;
            return Ok(());
        }
        stop_box(name)?;
    }
    if !is_registered(name) {
        return Err(format!("there is no box called {name}"));
    }
    if in_use(name) {
        return Err(format!("box {name} is starting; try again in a moment"));
    }
    // (its lock file stays: taking it away could let two runners start the same box)
    fs::remove_dir_all(box_dir(name)).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn pause_box(name: &str, pause: bool, who: &str) -> Result<(), String> {
    ctl(name, &json!({"op": if pause { "pause" } else { "resume" }, "who": who}), Duration::from_secs(10)).map(|_| ())
}

// ------------------------------------------------------------------ making boxes

pub struct NewBoxes {
    pub prefix: Option<String>,
    pub count: u32,
    pub cpus: u32,
    pub mem: u32,
    pub disk_mb: u64,
    pub net: bool,
    pub root: bool,
    pub allow: Vec<String>,
    pub only: Vec<String>,
    pub share: PathBuf,
    pub image: Option<String>,
}

pub fn check_sizes(cpus: u32, mem: u32, disk_mb: u64) -> Result<(), String> {
    if !(1..=vm::MAX_CPUS).contains(&cpus) {
        return Err(format!("CPUs must be 1 to {}", vm::MAX_CPUS));
    }
    if mem < vm::MEM_RANGE.0 || mem > vm::MEM_RANGE.1 {
        return Err(format!("memory must be {} MB to {}", vm::MEM_RANGE.0, fmt_mb(vm::MEM_RANGE.1 as u64)));
    }
    if disk_mb != 0 && (disk_mb < vm::DISK_RANGE.0 || disk_mb > vm::DISK_RANGE.1) {
        return Err(format!("disk must be {} MB to {}, or 0 to keep files in memory", vm::DISK_RANGE.0, fmt_mb(vm::DISK_RANGE.1)));
    }
    Ok(())
}

fn taken(n: &str) -> bool {
    box_dir(n).exists() || sock_path(n).exists()
}

fn pick_names(prefix: Option<&str>, count: u32) -> Result<Vec<String>, String> {
    if let (Some(p), 1) = (prefix, count) {
        if taken(p) {
            return Err(format!("there is already a box called {p}"));
        }
        return Ok(vec![p.to_string()]);
    }
    let base = prefix.unwrap_or("box");
    let mut out = vec![];
    let mut i = 1;
    while out.len() < count as usize && i < 1_000_000 {
        let cand = format!("{base}-{i}");
        if valid_name(&cand) && !taken(&cand) {
            out.push(cand);
        }
        i += 1;
    }
    Ok(out)
}

/// Write down new boxes (they start with `start`).
pub fn create(req: &NewBoxes) -> Result<Vec<String>, String> {
    check_sizes(req.cpus, req.mem, req.disk_mb)?;
    if req.count == 0 || req.count > MAX_COUNT {
        return Err(format!("make 1 to {MAX_COUNT} boxes at a time"));
    }
    if let Some(p) = &req.prefix {
        if !valid_name(p) || p.len() > 26 {
            return Err(format!("{p} cannot be a box name: use a to z, 0 to 9 and dashes (up to 26 characters)"));
        }
    }
    let names = pick_names(req.prefix.as_deref(), req.count)?;
    let share = req.share.canonicalize().unwrap_or_else(|_| req.share.clone());
    // the image is fixed when a box is made: a newer python:3.12 later does not change it
    let (image, image_digest) = match &req.image {
        Some(name) => {
            let o = Opts { image: Some(name.clone()), progress: true, ..Opts::default() };
            let b = crate::images::base_for(&o)?;
            (Some(b.name), Some(b.digest))
        }
        None => (None, None),
    };
    for n in &names {
        save(&Spec {
            name: n.clone(),
            cpus: req.cpus,
            mem: req.mem,
            disk_mb: req.disk_mb,
            net: req.net,
            root: req.root,
            allow: req.allow.clone(),
            only: req.only.clone(),
            share: share.clone(),
            created: flight::now(),
            image: image.clone(),
            image_digest: image_digest.clone(),
        })?;
    }
    Ok(names)
}

/// Change a box's CPUs or memory (used from its next start).
pub fn set_sizes(name: &str, cpus: Option<u32>, mem: Option<u32>) -> Result<Spec, String> {
    let mut s = load(name)?;
    if let Some(c) = cpus {
        s.cpus = c;
    }
    if let Some(m) = mem {
        s.mem = m;
    }
    check_sizes(s.cpus, s.mem, s.disk_mb)?;
    save(&s)?;
    Ok(s)
}

// ------------------------------------------------------------------ the console

/// `nakedbox sh NAME`: your terminal on the box's console (root shell). Ctrl-] leaves.
pub fn attach(name: &str) -> i32 {
    let Some(st) = stats(name) else {
        if is_registered(name) {
            eprintln!("nakedbox: box {name} is stopped. Start it with: nakedbox start {name}");
        } else {
            eprintln!("nakedbox: there is no box called {name} (see nakedbox ls)");
        }
        return 1;
    };
    if st["state"] == json!("paused") {
        eprintln!("nakedbox: box {name} is paused. Resume it with: nakedbox resume {name}");
        return 1;
    }
    let p = box_rundir(name).join("con.sock");
    let s = match UnixStream::connect(&p) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("nakedbox: cannot reach the console of {name}: {e}");
            return 1;
        }
    };
    let tty = unsafe { libc::isatty(0) } == 1;
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    if tty {
        unsafe {
            libc::tcgetattr(0, &mut saved);
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(0, libc::TCSANOW, &raw);
        }
    }
    eprint!("[nakedbox] on box {name} · Ctrl-] leaves (the box keeps running)\r\n");
    let Ok(mut rs) = s.try_clone() else { return 1 };
    let gone = Arc::new(AtomicBool::new(false));
    let g2 = gone.clone();
    let reader = std::thread::spawn(move || {
        let mut b = [0u8; 8192];
        let mut so = std::io::stdout();
        loop {
            match rs.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = so.write_all(&b[..n]);
                    let _ = so.flush();
                }
            }
        }
        g2.store(true, Ordering::SeqCst);
    });
    let mut ws = s;
    let _ = ws.write_all(b"\r");
    let mut b = [0u8; 4096];
    loop {
        let mut pfd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        let r = unsafe { libc::poll(&mut pfd, 1, 200) };
        if gone.load(Ordering::SeqCst) {
            break;
        }
        if r <= 0 {
            continue;
        }
        let n = unsafe { libc::read(0, b.as_mut_ptr() as *mut libc::c_void, b.len()) };
        if n <= 0 {
            break;
        }
        let chunk = &b[..n as usize];
        if let Some(i) = chunk.iter().position(|&c| c == 0x1d) {
            let _ = ws.write_all(&chunk[..i]);
            break;
        }
        if ws.write_all(chunk).is_err() {
            break;
        }
    }
    if tty {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
    }
    let _ = ws.shutdown(std::net::Shutdown::Both);
    let _ = reader.join();
    if gone.load(Ordering::SeqCst) && stats(name).is_none() {
        eprintln!("\n[nakedbox] box {name} turned off");
    } else {
        eprintln!("\n[nakedbox] left {name} (it keeps running)");
    }
    0
}

// ------------------------------------------------------------------ the command line

fn ago(t: f64) -> String {
    if t <= 0.0 {
        return String::new();
    }
    let d = (flight::now() - t).max(0.0);
    if d < 60.0 {
        format!("{}s ago", d as u64)
    } else if d < 3600.0 {
        format!("{}m ago", (d / 60.0) as u64)
    } else if d < 86400.0 {
        format!("{}h ago", (d / 3600.0) as u64)
    } else {
        format!("{}d ago", (d / 86400.0) as u64)
    }
}

fn cut(s: &str, n: usize) -> String {
    let one = flight::plain(s).replace('\n', " ");
    if one.chars().count() > n {
        format!("{}…", one.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        one
    }
}

fn pad(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n >= w {
        format!("{s} ")
    } else {
        format!("{s}{}", " ".repeat(w - n))
    }
}

pub fn mb_text(mb: f64) -> String {
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else if mb >= 10.0 {
        format!("{:.0} MB", mb)
    } else {
        format!("{:.1} MB", mb)
    }
}

/// Rough room left: how many more boxes like the running ones fit in free memory.
pub fn room_estimate(boxes: &[Value], free_mb: f64, total_mb: f64) -> Option<(u64, f64)> {
    let mut used: Vec<f64> = boxes.iter().filter(|b| running_state(b)).filter_map(|b| b["mem_used_mb"].as_f64()).filter(|m| *m > 1.0).collect();
    if used.is_empty() {
        return None;
    }
    used.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let per = used[used.len() / 2];
    let reserve = (total_mb * 0.10).max(512.0);
    Some((((free_mb - reserve).max(0.0) / per) as u64, per))
}

pub fn ls(as_json: bool) -> i32 {
    let boxes = all_boxes();
    let host = host_info();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&json!({"host": host, "boxes": boxes})).unwrap_or_default());
        return 0;
    }
    if boxes.is_empty() {
        println!("No boxes yet. Make some with:  nakedbox new --count 3 --cpus 1 --mem 256M --disk 1G");
        print_host(&host, &boxes);
        return 0;
    }
    // an IMAGE column only once some box is made from an image
    let iw = boxes.iter().filter_map(|b| b["image"].as_str()).map(|i| i.chars().count() + 2).max().map(|w| w.clamp(7, 30)).unwrap_or(0);
    let img = |t: &str| if iw == 0 { String::new() } else { pad(&cut(t, iw - 2), iw) };
    println!("{}{}{}{}{}{}{}LAST", pad("NAME", 16), pad("STATE", 9), img("IMAGE"), pad("CPU", 13), pad("MEMORY", 19), pad("DISK", 20), pad("STEPS", 6));
    for b in &boxes {
        let name = b["name"].as_str().unwrap_or("?");
        let state = b["state"].as_str().unwrap_or("?");
        let running = running_state(b);
        let cpus = b["cpus"].as_u64().unwrap_or(1);
        let mem = b["mem_mb"].as_u64().unwrap_or(0);
        let disk = b["disk_mb"].as_u64().unwrap_or(0);
        let shown_state = if b["kind"] == json!("agent") && state == "running" { "agent" } else { state };
        let cpu = if running {
            format!("{:.0}% of {cpus}", (b["cpu_pct"].as_f64().unwrap_or(0.0) / cpus as f64).min(100.0))
        } else {
            format!("{cpus} CPU{}", if cpus == 1 { "" } else { "s" })
        };
        let memt = if running { format!("{} of {}", mb_text(b["mem_used_mb"].as_f64().unwrap_or(0.0)), fmt_mb(mem)) } else { fmt_mb(mem) };
        let diskt = if disk == 0 { "in memory".to_string() } else { format!("{} of {}", mb_text(b["disk_used_mb"].as_f64().unwrap_or(0.0)), fmt_mb(disk)) };
        let steps = if running { b["calls"].as_u64().unwrap_or(0).to_string() } else { String::new() };
        let mut last = String::new();
        if running {
            if let Some(l) = b["last"].as_str().filter(|l| !l.is_empty()) {
                last = format!("{} ({})", cut(l, 40), ago(b["last_t"].as_f64().unwrap_or(0.0)));
            }
            if let Some(c) = b["client"].as_str().filter(|c| !c.is_empty()) {
                let c = cut(c, 40);
                last = if last.is_empty() { format!("used by {c}") } else { format!("{last} · {c}") };
            }
        } else if let Some(e) = b["error"].as_str().filter(|e| !e.is_empty()) {
            last = format!("last start failed: {}", cut(e, 60));
        }
        println!("{}{}{}{}{}{}{}{}", pad(name, 16), pad(shown_state, 9), img(b["image"].as_str().unwrap_or("tiny")), pad(&cpu, 13), pad(&memt, 19), pad(&diskt, 20), pad(&steps, 6), last);
    }
    print_host(&host, &boxes);
    0
}

fn print_host(host: &Value, boxes: &[Value]) {
    let running: Vec<&Value> = boxes.iter().filter(|b| running_state(b)).collect();
    let mem: f64 = running.iter().filter_map(|b| b["mem_used_mb"].as_f64()).sum();
    let cpu: f64 = running.iter().filter_map(|b| b["cpu_pct"].as_f64()).sum();
    let hc = host["cpus"].as_u64().unwrap_or(1) as f64;
    let total = host["mem_total_mb"].as_f64().unwrap_or(0.0);
    let free = host["mem_free_mb"].as_f64().unwrap_or(0.0);
    println!();
    if !boxes.is_empty() {
        let paused = running.iter().filter(|b| b["state"] == json!("paused")).count();
        println!(
            "{} box{}, {} running{} · together they use {} of your memory and {:.0}% of your CPU",
            boxes.len(),
            if boxes.len() == 1 { "" } else { "es" },
            running.len() - paused,
            if paused > 0 { format!(", {paused} paused") } else { String::new() },
            mb_text(mem),
            (cpu / hc).min(100.0)
        );
    }
    println!(
        "your computer: {} CPUs, {} memory ({} free){}",
        host["cpus"],
        mb_text(total),
        mb_text(free),
        match host["accel"].as_str() {
            Some("kvm") => ", hardware speedup on".to_string(),
            Some("hvf") => ", hardware speedup on".to_string(),
            _ => ", no hardware speedup (boxes still work, just slower)".to_string(),
        }
    );
    if let Some((n, per)) = room_estimate(boxes, free, total) {
        println!("room for about {n} more boxes like these (idle ones use about {} each)", mb_text(per));
    }
}

fn targets(pos: &[String], all: bool, verb: &str, filter: impl Fn(&Value) -> bool) -> Result<Vec<String>, String> {
    if all {
        let v: Vec<String> = all_boxes().iter().filter(|b| filter(b)).filter_map(|b| b["name"].as_str().map(String::from)).collect();
        return Ok(v);
    }
    if pos.is_empty() {
        return Err(format!("which box? e.g. nakedbox {verb} box-1 (or --all)"));
    }
    for n in pos {
        if !valid_name(n) {
            return Err(format!("{n} is not a box name"));
        }
    }
    Ok(pos.to_vec())
}

pub struct NewArgs {
    pub name: Option<String>,
    pub count: u32,
    pub start: bool,
}

pub fn cmd_new(o: &Opts, a: &NewArgs) -> i32 {
    let disk = if o.disk_mb == 0 && !o.disk_set { DEFAULT_DISK_MB } else { o.disk_mb };
    let req = NewBoxes {
        prefix: a.name.clone(),
        count: a.count,
        cpus: o.cpus,
        mem: o.mem,
        disk_mb: disk,
        net: o.net,
        root: o.root,
        allow: o.allow.clone(),
        only: o.only.clone(),
        share: o.share.clone(),
        image: o.image.clone(),
    };
    let names = match create(&req) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("nakedbox: {e}");
            return 2;
        }
    };
    let n = names.len();
    let mut sizes = sizes_text(o.cpus, o.mem, disk);
    if let Some(i) = &o.image {
        sizes = format!("{i}, {sizes}");
    }
    let (total, _) = host_mem_mb();
    if (o.mem as f64) * (n as f64) > total * 0.9 && total > 0.0 {
        eprintln!(
            "note: {n} boxes × {} is more than this computer's {}. That works while they are mostly idle (a box only takes what it really uses), but if they all fill their memory your computer will slow down.",
            fmt_mb(o.mem as u64),
            mb_text(total)
        );
    }
    if o.cpus > vm::host_cpus() {
        eprintln!("note: this computer has {} CPUs, so a box with {} gains nothing from the extra ones.", vm::host_cpus(), o.cpus);
    }
    if disk > 0 && (disk as f64) > host_disk_free_mb() {
        eprintln!("note: each disk can grow to {}, but your disk has {} free. Boxes only take what they write.", fmt_mb(disk), mb_text(host_disk_free_mb()));
    }
    if !a.start {
        println!("Made {} ({sizes} each). Start with: nakedbox start {}", names.join(", "), names.join(" "));
        return 0;
    }
    println!("Starting {n} box{} ({sizes} each)…", if n == 1 { "" } else { "es" });
    let res = start(&names);
    let mut ok = 0;
    for (name, r, t) in &res {
        match r {
            Ok(st) => {
                ok += 1;
                println!("  {}ready in {:.1} s  ({})", pad(name, 16), t, st["accel"].as_str().unwrap_or(""));
            }
            Err(e) => println!("  {}could not start: {e}", pad(name, 16)),
        }
    }
    if ok > 0 {
        let first = &names[0];
        println!();
        println!("{ok} running. See them:       nakedbox ls   (or the live panel: nakedbox panel)");
        println!("Get a shell in one:        nakedbox sh {first}");
        println!("Run a command in one:      nakedbox run --box {first} 'uname -a'");
        println!("Give one to an agent:      claude mcp add {first} -- nakedbox mcp --box {first}");
    }
    if ok == n {
        0
    } else {
        1
    }
}

pub fn cmd_start(pos: &[String], all: bool) -> i32 {
    let names = match targets(pos, all, "start", |b| b["state"] == json!("stopped")) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("nakedbox: {e}");
            return 2;
        }
    };
    if names.is_empty() {
        println!("Nothing to start.");
        return 0;
    }
    let mut code = 0;
    for (name, r, t) in start(&names) {
        match r {
            Ok(_) => println!("{name}: running (ready in {t:.1} s)"),
            Err(e) => {
                println!("{name}: could not start: {e}");
                code = 1;
            }
        }
    }
    code
}

fn each(names: Vec<String>, verb: &str, f: impl Fn(&str) -> Result<(), String> + Sync) -> i32 {
    if names.is_empty() {
        println!("Nothing to {verb}.");
        return 0;
    }
    let res: Vec<(String, Result<(), String>)> = std::thread::scope(|s| {
        let hs: Vec<_> = names.iter().map(|n| s.spawn(|| (n.clone(), f(n)))).collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let mut code = 0;
    for (n, r) in res {
        match r {
            Ok(()) => println!("{n}: {verb} done"),
            Err(e) => {
                println!("{n}: {e}");
                code = 1;
            }
        }
    }
    code
}

pub fn cmd_stop(pos: &[String], all: bool) -> i32 {
    match targets(pos, all, "stop", |b| running_state(b) && b["kind"] == json!("box")) {
        Ok(n) => each(n, "stop", stop_box),
        Err(e) => {
            eprintln!("nakedbox: {e}");
            2
        }
    }
}

pub fn cmd_restart(pos: &[String], all: bool) -> i32 {
    let names = match targets(pos, all, "restart", |b| running_state(b) && b["kind"] == json!("box")) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("nakedbox: {e}");
            return 2;
        }
    };
    for n in &names {
        if stats(n).is_some() {
            if let Err(e) = stop_box(n) {
                eprintln!("nakedbox: {n}: {e}");
            }
        }
    }
    cmd_start(&names, false)
}

pub fn cmd_rm(pos: &[String], all: bool) -> i32 {
    match targets(pos, all, "rm", |_| true) {
        Ok(n) => each(n, "delete", remove_box),
        Err(e) => {
            eprintln!("nakedbox: {e}");
            2
        }
    }
}

pub fn cmd_pause(pos: &[String], all: bool, pause: bool) -> i32 {
    let verb = if pause { "pause" } else { "resume" };
    let want = if pause { "running" } else { "paused" };
    match targets(pos, all, verb, |b| b["state"] == json!(want)) {
        Ok(n) => each(n, verb, |name| pause_box(name, pause, "you (nakedbox)")),
        Err(e) => {
            eprintln!("nakedbox: {e}");
            2
        }
    }
}

pub fn cmd_set(pos: &[String], o: &Opts) -> i32 {
    let Some(name) = pos.first() else {
        eprintln!("usage: nakedbox set NAME --cpus N --mem SIZE");
        return 2;
    };
    if o.disk_set {
        eprintln!("nakedbox: a box's disk size is set when you make it. Make a new box with a bigger --disk and copy files over.");
        return 2;
    }
    let cpus = o.cpus_set.then_some(o.cpus);
    let mem = o.mem_set.then_some(o.mem);
    if cpus.is_none() && mem.is_none() {
        eprintln!("usage: nakedbox set {name} --cpus N --mem SIZE");
        return 2;
    }
    match set_sizes(name, cpus, mem) {
        Ok(s) => {
            println!("{name}: now {}", s.sizes());
            if stats(name).is_some() {
                println!("It is running with the old sizes; restart it to use the new ones: nakedbox restart {name}");
            }
            0
        }
        Err(e) => {
            eprintln!("nakedbox: {e}");
            2
        }
    }
}

/// `nakedbox run --box NAME 'cmd'`: run one command in a named box (starting it if needed).
pub fn cmd_run_in(name: &str, cmd: &str, timeout: f64, root: bool) -> i32 {
    if stats(name).is_none() {
        if !is_registered(name) {
            eprintln!("nakedbox: there is no box called {name} (see nakedbox ls)");
            return 125;
        }
        eprintln!("[nakedbox] starting {name}…");
        if let Some((_, Err(e), _)) = start(&[name.to_string()]).into_iter().next() {
            eprintln!("nakedbox: {name} could not start: {e}");
            return 125;
        }
    }
    let mut req = json!({"op":"run","cmd":cmd,"timeout":timeout});
    if root {
        req["root"] = json!(true);
    }
    match guest(name, req, timeout + 30.0, "you (nakedbox run)") {
        Ok((v, _)) => {
            if let Some(n) = v["stopped_first"].as_u64() {
                eprintln!("nakedbox: the box was full of programs that earlier commands had left running, so {n} of them were stopped first");
            }
            crate::emit(v["stdout"].as_str().unwrap_or(""), v["stderr"].as_str().unwrap_or(""));
            if v["timed_out"] == json!(true) {
                eprintln!("nakedbox: stopped after {timeout} s");
                124
            } else {
                v["code"].as_i64().unwrap_or(1) as i32
            }
        }
        Err(e) => {
            eprintln!("nakedbox: {e}");
            125
        }
    }
}

/// `nakedbox expose NAME PORT`: open a port of a box on this computer (127.0.0.1 only).
pub fn cmd_expose(pos: &[String]) -> i32 {
    let (Some(name), Some(port)) = (pos.first(), pos.get(1).and_then(|p| p.parse::<u16>().ok())) else {
        eprintln!("usage: nakedbox expose NAME PORT [YOUR_PORT]   e.g. nakedbox expose web 8000");
        return 2;
    };
    // (no port of yours given: any free one)
    let want = pos.get(2).and_then(|p| p.parse::<u16>().ok()).unwrap_or(0);
    match ctl(name, &json!({"op":"expose","port":port,"host_port":want}), Duration::from_secs(10)) {
        Ok(v) => {
            let hp = v["host_port"].as_u64().unwrap_or(0);
            println!("http://127.0.0.1:{hp} on this computer now leads to port {port} in {name}.");
            0
        }
        Err(e) => {
            eprintln!("nakedbox: could not open the port: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(valid_name("box-1"));
        assert!(valid_name("claude-code-12"));
        assert!(!valid_name("Box"));
        assert!(!valid_name("-a"));
        assert!(!valid_name("a-"));
        assert!(!valid_name("a/b"));
        assert!(!valid_name(""));
        assert!(!valid_name(&"a".repeat(33)));
        let mut v = vec!["box-10".to_string(), "box-2".into(), "alpha".into(), "box-1".into()];
        v.sort_by_key(|a| natural_key(a));
        assert_eq!(v, ["alpha", "box-1", "box-2", "box-10"]);
        assert_eq!(agent_base("claude-code 2.1.3"), "claude-code");
        assert_eq!(agent_base("Cursor"), "cursor");
        assert_eq!(agent_base("unknown"), "agent");
        assert_eq!(agent_base("My Agent!"), "my");
        assert_eq!(agent_base("vs_code.copilot"), "vs-code-copilot");
    }

    #[test]
    fn sizes() {
        assert!(check_sizes(1, 256, 0).is_ok());
        assert!(check_sizes(8, 3072, 1 << 20).is_ok());
        // 64-bit boxes: up to 32 CPUs and 64 GB
        assert!(check_sizes(32, 65536, 16 << 10).is_ok());
        assert!(check_sizes(0, 256, 0).is_err());
        assert!(check_sizes(33, 256, 0).is_err());
        assert!(check_sizes(1, 32, 0).is_err());
        assert!(check_sizes(1, 65537, 0).is_err());
        assert!(check_sizes(1, 256, 8).is_err());
        assert_eq!(sizes_text(2, 1024, 10240), "2 CPUs, 1 GB memory, 10 GB disk");
        assert_eq!(sizes_text(1, 256, 0), "1 CPU, 256 MB memory, files in memory");
    }
}
