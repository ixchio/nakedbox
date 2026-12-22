//! Starting a box with QEMU and talking to the brain inside it.

use crate::{image, jail, mux};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Most CPUs one box can have (the box's kernel is built for 32).
pub const MAX_CPUS: u32 = 32;
/// Memory range for one box in MB.
pub const MEM_RANGE: (u32, u32) = (64, 65536);
/// An image box's memory and CPUs unless you say otherwise: Python and Node want room.
pub const IMAGE_MEM: u32 = 1024;
pub const IMAGE_CPUS: u32 = 2;
/// An image box's own disk unless you say otherwise (sparse: it takes only what is written).
pub const IMAGE_DISK_MB: u64 = 16 << 10;
/// Disk range for one box in MB. Disks are sparse: they only take the space really written.
pub const DISK_RANGE: (u64, u64) = (32, 1 << 20);

#[derive(Clone, Debug)]
pub struct Opts {
    pub mem: u32,
    pub cpus: u32,
    /// size of the box's own disk in MB (0 = files live in memory)
    pub disk_mb: u64,
    /// where the disk lives (named boxes keep it; otherwise a throwaway file)
    pub disk_path: Option<PathBuf>,
    /// a named box: hostname, a fixed run folder and a console you can attach to
    pub name: Option<String>,
    pub net: bool,
    pub root: bool,
    pub allow: Vec<String>,
    /// when not empty, the door lets the box reach these sites and nothing else
    pub only: Vec<String>,
    pub share: PathBuf,
    pub qemu: Option<String>,
    pub verbose: bool,
    /// which sizes were given on the command line (for `nakedbox set`)
    pub cpus_set: bool,
    pub mem_set: bool,
    pub disk_set: bool,
    /// an image to work in (python:3.12, node:22, ubuntu ...), pulled on first use
    pub image: Option<String>,
    /// a named box keeps the exact image it was made from (its digest)
    pub image_digest: Option<String>,
    /// an agent chose the image, not you: its download follows the rules of the agent's box
    pub by_agent: bool,
    /// say what happens while an image is pulled (on stderr)
    pub progress: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            mem: 256,
            cpus: 1,
            disk_mb: 0,
            disk_path: None,
            name: None,
            net: true,
            root: false,
            allow: vec![],
            only: vec![],
            share: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            qemu: None,
            verbose: false,
            cpus_set: false,
            mem_set: false,
            disk_set: false,
            image: None,
            image_digest: None,
            by_agent: false,
            progress: true,
        }
    }
}

impl Opts {
    /// An image box gets more room unless sizes were given: 1 GB, 2 CPUs and its own disk.
    pub fn image_defaults(&mut self) {
        if self.image.is_none() {
            return;
        }
        if !self.mem_set {
            self.mem = self.mem.max(IMAGE_MEM);
        }
        if !self.cpus_set {
            self.cpus = self.cpus.max(IMAGE_CPUS.min(host_cpus()));
        }
        if self.disk_mb == 0 && !self.disk_set {
            self.disk_mb = IMAGE_DISK_MB;
        }
    }
}

/// Parse sizes like 512, 512M, 2G, 1T (plain numbers are MB).
pub fn parse_mb(s: &str) -> Option<u64> {
    let t = s.trim().to_ascii_uppercase();
    let t = t.trim_end_matches('B').trim_end_matches('I');
    let (num, mul) = match t.chars().last()? {
        'K' => (&t[..t.len() - 1], 1.0 / 1024.0),
        'M' => (&t[..t.len() - 1], 1.0),
        'G' => (&t[..t.len() - 1], 1024.0),
        'T' => (&t[..t.len() - 1], 1024.0 * 1024.0),
        _ => (t, 1.0),
    };
    let v: f64 = num.trim().parse().ok()?;
    if v <= 0.0 || !v.is_finite() {
        return None;
    }
    Some((v * mul).round() as u64)
}

pub fn fmt_mb(mb: u64) -> String {
    if mb >= 1024 && mb.is_multiple_of(1024) {
        format!("{} GB", mb / 1024)
    } else if mb >= 1024 {
        format!("{:.1} GB", mb as f64 / 1024.0)
    } else {
        format!("{mb} MB")
    }
}

pub fn host_cpus() -> u32 {
    std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1)
}

/// Sockets and files that QEMU gets already open, by number (3, 4, 5 ...). It never opens or
/// makes one of these itself, so it can be forbidden to make any.
#[derive(Default)]
struct Handoff {
    fds: Vec<OwnedFd>,
}

impl Handoff {
    /// Hand `fd` over. Returns the number QEMU will know it by.
    fn give(&mut self, fd: impl Into<OwnedFd>) -> Result<i32, String> {
        let fd: OwnedFd = fd.into();
        // kept well above the numbers they are copied to in the child, so no copy lands on one
        let hi = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64) };
        if hi < 0 {
            return Err(format!("out of file descriptors: {}", std::io::Error::last_os_error()));
        }
        self.fds.push(unsafe { OwnedFd::from_raw_fd(hi) });
        Ok(2 + self.fds.len() as i32)
    }
}

/// Make `cmd` start QEMU the safe way: its lines handed over, none of your environment
/// (secrets often sit there), tied to this process (Linux: if nakedbox is killed, the box goes
/// down with it), and locked in its jail.
fn arm(cmd: &mut Command, hand: &Handoff, mut jail: jail::Jail) {
    use std::os::unix::process::CommandExt;
    let keep: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| matches!(k.as_str(), "PATH" | "LD_LIBRARY_PATH" | "LANG" | "LC_ALL" | "TMPDIR") || k.starts_with("QEMU_"))
        .collect();
    cmd.env_clear().envs(keep).current_dir("/");
    let fds: Vec<RawFd> = hand.fds.iter().map(|f| f.as_raw_fd()).collect();
    unsafe {
        cmd.pre_exec(move || {
            for (i, fd) in fds.iter().enumerate() {
                if libc::dup2(*fd, 3 + i as i32) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            #[cfg(target_os = "linux")]
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            jail.enter()
        });
    }
}

/// Why QEMU did not come up, from what it wrote and how it ended.
fn qemu_failure(child: &mut Child) -> String {
    use std::os::unix::process::ExitStatusExt;
    let _ = child.kill();
    let st = child.wait().ok();
    let mut raw = Vec::new();
    if let Some(mut e) = child.stderr.take() {
        // what it left in the pipe, and no waiting: something else may still hold the other end
        unsafe { libc::fcntl(e.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        let mut b = [0u8; 4096];
        while let Ok(n) = e.read(&mut b) {
            if n == 0 || raw.len() > 64 << 10 {
                break;
            }
            raw.extend_from_slice(&b[..n]);
        }
    }
    let err = crate::flight::plain(String::from_utf8_lossy(&raw).trim());
    match st.and_then(|s| s.signal()) {
        Some(libc::SIGSYS) => format!("{err} (QEMU was stopped by its own lock for a system call it may not make; NAKEDBOX_JAIL=off starts boxes without the second wall)").trim().to_string(),
        _ => err,
    }
}

/// The message for a QEMU that could not even be started.
fn spawn_error(qemu: &str, e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("could not start {qemu}: {e}")
    } else if jail::wanted() {
        format!("could not start {qemu}: {e} (if the second wall is in the way on this system, NAKEDBOX_JAIL=off starts boxes without it)")
    } else {
        format!("could not start {qemu}: {e}")
    }
}

/// The full path of the QEMU program.
pub fn qemu_path(qemu: &str) -> PathBuf {
    let p = Path::new(qemu);
    if qemu.contains('/') {
        return std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|path| std::env::split_paths(&path).map(|d| d.join(qemu)).find(|c| c.is_file())).unwrap_or_else(|| p.to_path_buf())
}

pub fn find_qemu(o: &Opts) -> Result<String, String> {
    if let Some(q) = o.qemu.clone().or_else(|| std::env::var("NAKEDBOX_QEMU").ok()) {
        // (a full path: QEMU is started from /, not from where you are)
        return Ok(qemu_path(&q).to_string_lossy().into_owned());
    }
    let path = std::env::var("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        dirs.push(PathBuf::from(extra));
    }
    for name in [QEMU] {
        for d in &dirs {
            let p = d.join(name);
            if p.is_file() {
                return Ok(p.to_string_lossy().into_owned());
            }
        }
    }
    Err(qemu_help())
}

/// The QEMU that runs boxes like this computer: x86_64 boxes here, ARM boxes on ARM.
pub const QEMU: &str = if cfg!(target_arch = "x86_64") { "qemu-system-x86_64" } else { "qemu-system-aarch64" };

pub fn qemu_help() -> String {
    let x86 = cfg!(target_arch = "x86_64");
    let how = if cfg!(target_os = "macos") {
        "brew install qemu"
    } else if Path::new("/etc/debian_version").exists() {
        if x86 {
            "sudo apt install qemu-system-x86"
        } else {
            "sudo apt install qemu-system-arm"
        }
    } else if Path::new("/etc/fedora-release").exists() {
        if x86 {
            "sudo dnf install qemu-system-x86"
        } else {
            "sudo dnf install qemu-system-aarch64"
        }
    } else if Path::new("/etc/arch-release").exists() {
        if x86 {
            "sudo pacman -S qemu-system-x86"
        } else {
            "sudo pacman -S qemu-system-aarch64"
        }
    } else if x86 {
        "install QEMU (the qemu-system-x86 package)"
    } else {
        "install QEMU (the qemu-system-aarch64 package)"
    };
    format!("nakedbox needs QEMU to run its tiny computer. Install it with:\n\n    {how}\n\nthen try again.")
}

/// What this QEMU can do ("page-reporting": boxes hand unused memory back; "sandbox": it has
/// its own lock). Asking costs a QEMU start, so the answer is remembered in the run folder,
/// per QEMU file.
pub fn qemu_can(qemu: &str, what: &str) -> bool {
    static CAPS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let mut m = CAPS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
    m.entry(qemu.to_string()).or_insert_with(|| qemu_caps(qemu)).split(',').any(|c| c == what)
}

fn qemu_caps(qemu: &str) -> String {
    use std::os::unix::fs::MetadataExt;
    let real = fs::canonicalize(qemu_path(qemu)).unwrap_or_else(|_| qemu_path(qemu));
    let name = format!("{}\t", real.display());
    let key = fs::metadata(&real).map(|m| format!("{name}{}\t{}.{}\t", m.len(), m.mtime(), m.mtime_nsec())).unwrap_or_default();
    let cache = run_base_ready().ok().map(|d| d.join("qemu-caps"));
    let old = cache.as_ref().and_then(|c| fs::read_to_string(c).ok()).unwrap_or_default();
    if !key.is_empty() {
        if let Some(caps) = old.lines().find_map(|l| l.strip_prefix(&key)) {
            return caps.to_string();
        }
    }
    let ask = |args: &[&str]| Command::new(qemu).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output();
    let mut caps = vec!["asked"];
    if ask(&["-device", "virtio-balloon-pci,help"]).map(|o| String::from_utf8_lossy(&o.stdout).contains("free-page-reporting")).unwrap_or(false) {
        caps.push("page-reporting");
    }
    // (a QEMU built without seccomp refuses the option outright)
    if cfg!(target_os = "linux") && ask(&["-sandbox", "on", "-version"]).map(|o| o.status.success()).unwrap_or(false) {
        caps.push("sandbox");
    }
    let caps = caps.join(",");
    if let (false, Some(c)) = (key.is_empty(), &cache) {
        let mut text: String = old.lines().filter(|l| !l.starts_with(&name)).map(|l| format!("{l}\n")).collect();
        text.push_str(&format!("{key}{caps}\n"));
        let tmp = c.with_extension(format!("{}", std::process::id()));
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, c);
        }
    }
    caps
}

/// Does macOS offer its hypervisor here? (Not inside most virtual machines, such as CI runners.)
#[cfg(target_os = "macos")]
fn hv_support() -> bool {
    let mut v: libc::c_int = 0;
    let mut n = std::mem::size_of::<libc::c_int>();
    let name = c"kern.hv_support";
    unsafe { libc::sysctlbyname(name.as_ptr(), &mut v as *mut _ as *mut libc::c_void, &mut n, std::ptr::null_mut(), 0) == 0 && v == 1 }
}

#[cfg(not(target_os = "macos"))]
fn hv_support() -> bool {
    false
}

fn kvm_ok() -> bool {
    cfg!(target_os = "linux") && fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok()
}

/// Hardware speedup if this computer has it, plain emulation otherwise. NAKEDBOX_ACCEL=kvm, hvf
/// or tcg picks one.
pub fn accel() -> (Vec<String>, &'static str) {
    accel_with(TB_MB)
}

/// `tb_mb`: the emulator's code cache. Without hardware speedup QEMU translates the box's code
/// into a cache that otherwise grows toward 1 GB per box; a capped one keeps boxes light.
pub fn accel_with(tb_mb: u32) -> (Vec<String>, &'static str) {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let want = std::env::var("NAKEDBOX_ACCEL").unwrap_or_default().to_ascii_lowercase();
    let tb = std::env::var("NAKEDBOX_TB_MB").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(tb_mb).clamp(8, 2048);
    let tcg = format!("tcg,tb-size={tb}");
    // an emulated ARM CPU checks its pointer signatures with a cheap stand-in (much faster)
    let cpu_max = if cfg!(target_arch = "aarch64") { "max,pauth-impdef=on" } else { "max" };
    if (want.is_empty() || want == "kvm") && kvm_ok() {
        return (s(&["-accel", "kvm", "-cpu", "host"]), "kvm");
    }
    if (want.is_empty() || want == "hvf") && cfg!(target_os = "macos") && hv_support() {
        return (vec!["-accel".into(), "hvf".into(), "-accel".into(), tcg, "-cpu".into(), "max".into()], "hvf");
    }
    (vec!["-accel".into(), tcg, "-cpu".into(), cpu_max.into()], "emulated")
}

/// The machine a box is: a plain PC on x86, QEMU's "virt" board on ARM.
fn machine(accel: &str) -> Vec<String> {
    if cfg!(target_arch = "x86_64") {
        vec!["-M".into(), "pc".into()]
    } else {
        // GICv3 handles more than 8 CPUs; with KVM the host's own kind
        let gic = if accel == "kvm" { "host" } else { "3" };
        vec!["-M".into(), format!("virt,gic-version={gic}")]
    }
}

/// Code cache for emulated boxes, in MB (image boxes run far more code: Python, Node).
const TB_MB: u32 = 24;
const TB_MB_IMAGE: u32 = 256;

/// How fast this computer's cycle counter runs, in kHz, when that is known. A box is told it at
/// boot. Without it the box times the counter against a timer chip in its first moments, and
/// that fails now and then when boxes compete for the CPU: the box is then left with a coarse
/// clock that ticks 250 times a second for the rest of its life, even when idle.
pub fn host_tsc_khz() -> Option<u64> {
    static KHZ: OnceLock<Option<u64>> = OnceLock::new();
    *KHZ.get_or_init(tsc_khz_now)
}

const TSC_KHZ: std::ops::RangeInclusive<u64> = 400_000..=8_000_000;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn tsc_khz_now() -> Option<u64> {
    if std::env::var("NAKEDBOX_TSC").map(|v| v == "off" || v == "0").unwrap_or(false) {
        return None;
    }
    // only a counter that runs at one steady rate on every CPU is worth passing on
    let info = fs::read_to_string("/proc/cpuinfo").ok()?;
    let flags = info.lines().find(|l| l.starts_with("flags"))?;
    if !flags.split_whitespace().any(|f| f == "constant_tsc") {
        return None;
    }
    // measured once per start of this computer, then remembered in the run folder
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    let boot = boot.trim().to_string();
    let cache = run_base_ready().ok().filter(|_| !boot.is_empty()).map(|d| d.join("tsc"));
    if let Some(c) = &cache {
        if let Ok(t) = fs::read_to_string(c) {
            let mut it = t.split_whitespace();
            if it.next() == Some(boot.as_str()) {
                if let Some(k) = it.next().and_then(|v| v.parse::<u64>().ok()).filter(|k| TSC_KHZ.contains(k)) {
                    return Some(k);
                }
            }
        }
    }
    let t0 = Instant::now();
    // one reading: the counter between two looks at the clock; the tightest of a few wins
    let read = || {
        let mut best = (0u64, 0u128, u128::MAX);
        for _ in 0..16 {
            let a = t0.elapsed().as_nanos();
            let c = unsafe { core::arch::x86_64::_rdtsc() };
            let b = t0.elapsed().as_nanos();
            if b - a < best.2 {
                best = (c, (a + b) / 2, b - a);
            }
        }
        best
    };
    let (c0, n0, w0) = read();
    std::thread::sleep(Duration::from_millis(40));
    let (c1, n1, w1) = read();
    if w0 > 5_000 || w1 > 5_000 || c1 <= c0 || n1 <= n0 {
        return None;
    }
    let khz = ((c1 - c0) as u128 * 1_000_000 / (n1 - n0)) as u64;
    if !TSC_KHZ.contains(&khz) {
        return None;
    }
    if let Some(c) = &cache {
        let tmp = c.with_extension(format!("{}", std::process::id()));
        if fs::write(&tmp, format!("{boot} {khz}\n")).is_ok() {
            let _ = fs::rename(&tmp, c);
        }
    }
    Some(khz)
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn tsc_khz_now() -> Option<u64> {
    let _ = &TSC_KHZ;
    None
}

/// Where running boxes keep their sockets: /tmp/nakedbox-UID (one per NAKEDBOX_HOME).
pub fn run_base() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    match std::env::var("NAKEDBOX_HOME") {
        Ok(h) if !h.is_empty() => {
            let mut x: u32 = 2166136261;
            for b in h.bytes() {
                x ^= b as u32;
                x = x.wrapping_mul(16777619);
            }
            PathBuf::from(format!("/tmp/nakedbox-{uid}-{x:08x}"))
        }
        _ => PathBuf::from(format!("/tmp/nakedbox-{uid}")),
    }
}

/// The run folder, made if needed, and only if it is really ours and closed to other users.
pub fn run_base_ready() -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let base = run_base();
    let _ = fs::create_dir(&base);
    let md = fs::symlink_metadata(&base).map_err(|e| format!("{}: {e}", base.display()))?;
    if !md.is_dir() || md.uid() != unsafe { libc::getuid() } {
        return Err(format!("{} belongs to someone else; remove it and try again", base.display()));
    }
    if md.mode() & 0o077 != 0 {
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    Ok(base)
}

/// Locks that say "the nakedbox this run folder belongs to is alive", one per throwaway box.
static ALIVE: Mutex<Vec<(PathBuf, fs::File)>> = Mutex::new(Vec::new());

fn rundir(name: Option<&str>) -> Result<PathBuf, String> {
    use std::os::unix::io::AsRawFd;
    let base = run_base_ready()?;
    static N: AtomicU64 = AtomicU64::new(0);
    let failed = |d: &Path, e: std::io::Error| format!("cannot create {}: {e}", d.display());
    let Some(n) = name else {
        sweep_stale(&base);
        let id = format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst));
        // made under another name first, so the folder is never seen without its lock held
        let (tmp, d) = (base.join(format!("new-{id}")), base.join(&id));
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&tmp).map_err(|e| failed(&tmp, e))?;
        let f = fs::File::create(tmp.join("alive")).map_err(|e| failed(&tmp, e))?;
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        fs::rename(&tmp, &d).map_err(|e| failed(&d, e))?;
        ALIVE.lock().unwrap().push((d.clone(), f));
        return Ok(d);
    };
    let d = base.join(format!("box-{n}"));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).map_err(|e| failed(&d, e))?;
    Ok(d)
}

/// A throwaway box whose nakedbox was killed leaves its folder behind, perhaps with a disk
/// in it. Clear those away: a folder is stale when nobody holds the lock on its "alive" file.
fn sweep_stale(base: &Path) {
    use std::os::unix::io::AsRawFd;
    let Ok(rd) = fs::read_dir(base) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some((pid, n)) = name.to_str().and_then(|s| s.split_once('-')) else { continue };
        if pid.is_empty() || n.is_empty() || !pid.bytes().chain(n.bytes()).all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(f) = fs::File::open(e.path().join("alive")) else { continue };
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            let _ = fs::remove_dir_all(e.path());
            let _ = fs::remove_file(scratch_dir().join(format!("{}.img", name.to_string_lossy())));
        }
    }
}

/// The throwaway box of this folder is gone: give up its lock.
fn rundir_done(d: &Path) {
    let _ = fs::remove_dir_all(d);
    ALIVE.lock().unwrap().retain(|(p, _)| p != d);
}

/// The longest line a box may send (the biggest file it hands over, 64 MB, as text).
const MAX_LINE: usize = 128 << 20;

/// Read one line from a box into `line`. The box decides what it sends, so there is a limit:
/// a line that never ends would otherwise fill this computer's memory.
fn read_line(r: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<usize> {
    line.clear();
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Ok(line.len());
        }
        let (n, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        if line.len() + n > MAX_LINE {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "the box sent a line that never ends"));
        }
        line.extend_from_slice(&buf[..n]);
        r.consume(n);
        if done {
            return Ok(line.len());
        }
    }
}

/// The most values (list items, fields) one reply of a box may hold.
const MAX_VALUES: usize = 1_000_000;

/// Read what a box sent as JSON. The line has a length limit, but 128 MB of `0,0,0,` would
/// still take gigabytes once read, so the number of values has a limit too.
fn parse_reply(line: &[u8]) -> Option<Value> {
    if line.len() > MAX_VALUES {
        let (mut n, mut text, mut escaped) = (0usize, false, false);
        for &b in line {
            if text {
                match b {
                    _ if escaped => escaped = false,
                    b'\\' => escaped = true,
                    b'"' => text = false,
                    _ => {}
                }
            } else {
                match b {
                    b'"' => text = true,
                    b',' | b'[' | b'{' => n += 1,
                    _ => {}
                }
            }
        }
        if n > MAX_VALUES {
            return None;
        }
    }
    serde_json::from_slice(line).ok()
}

/// The sending side of a box's line. The box may stop reading it, by accident or on purpose,
/// and that must not hang nakedbox: every send has a deadline. What did not fit by then is
/// kept and goes first the next time, so the box never sees half a message.
struct Sender {
    sock: UnixStream,
    rest: Vec<u8>,
}

impl Sender {
    fn new(sock: UnixStream) -> Sender {
        sock.set_write_timeout(Some(Duration::from_millis(250))).ok();
        Sender { sock, rest: Vec::new() }
    }

    fn push(&mut self, b: &[u8], by: Instant) -> std::io::Result<usize> {
        use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
        let mut n = 0;
        while n < b.len() {
            match self.sock.write(&b[n..]) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(k) => n += k,
                Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => {}
                Err(e) => return Err(e),
            }
            if Instant::now() >= by {
                break;
            }
        }
        Ok(n)
    }

    fn send(&mut self, msg: &[u8], by: Instant) -> Result<(), String> {
        let gone = |e: std::io::Error| format!("could not reach the box: {e}");
        let stuck = || Err("the box is not reading what it is sent (stop it, or give it a moment and try again)".to_string());
        if !self.rest.is_empty() {
            let rest = std::mem::take(&mut self.rest);
            let n = self.push(&rest, by).map_err(gone)?;
            if n < rest.len() {
                self.rest = rest[n..].to_vec();
                return stuck();
            }
        }
        let n = self.push(msg, by).map_err(gone)?;
        if n < msg.len() {
            if n > 0 {
                self.rest = msg[n..].to_vec();
            }
            return stuck();
        }
        Ok(())
    }
}

/// What a box was last asked to do (shown in the panel).
#[derive(Clone, Default)]
pub struct Activity {
    pub calls: u64,
    pub last: String,
    pub last_t: f64,
}

pub struct BoxVm {
    child: Mutex<Child>,
    pub qemu_pid: u32,
    writer: Mutex<Sender>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    next: AtomicU64,
    alive: Arc<AtomicBool>,
    stopped: AtomicBool,
    pub paused: AtomicBool,
    pub activity: Mutex<Activity>,
    #[allow(dead_code)]
    pub ready: Value,
    pub started_at: f64,
    pub boot_ms: u64,
    pub accel: &'static str,
    pub rundir: PathBuf,
    #[allow(dead_code)]
    pub opts: Opts,
    temp_disk: Option<PathBuf>,
    /// the image this box works in
    pub image: Option<crate::images::Base>,
    /// the box's network line: the door, and ports opened into the box
    line: mux::Mux,
    line_sock: UnixStream,
    exposed: Mutex<Vec<Exposed>>,
}

/// A port of the box opened on this computer.
struct Exposed {
    host_port: u16,
    box_port: u16,
    stop: Arc<AtomicBool>,
}

fn base_args(o: &Opts, qemu: &str, kernel: &Path, initrd: &Path, append: &str) -> (Vec<String>, &'static str) {
    let (acc, label) = accel_with(if o.image.is_some() { TB_MB_IMAGE } else { TB_MB });
    let mut a: Vec<String> = machine(label);
    a.extend(acc);
    for x in [
        "-m", &o.mem.to_string(), "-nodefaults", "-no-user-config", "-display", "none",
        "-no-reboot", "-kernel", &kernel.to_string_lossy(), "-initrd", &initrd.to_string_lossy(), "-append", append,
        "-device", "virtio-rng-pci",
    ] {
        a.push(x.to_string());
    }
    if o.cpus > 1 {
        if cfg!(target_arch = "x86_64") {
            // one CPU per socket: the box finds its CPUs in the firmware's MP table, which lists sockets
            a.extend(["-smp".into(), format!("{0},sockets={0},cores=1,threads=1", o.cpus)]);
        } else {
            a.extend(["-smp".into(), o.cpus.to_string()]);
        }
    }
    if qemu_can(qemu, "page-reporting") {
        // the box hands memory it no longer uses back to your computer
        a.extend(["-device".into(), "virtio-balloon-pci,free-page-reporting=on".into()]);
    }
    (a, label)
}

/// The lines between a box and nakedbox on your computer, as virtio ports: nb.agent (to the
/// brain inside the box) and nb.door (every network connection of the box, out through the
/// door and in to a port you opened: the box has no network card at all). Each is one end of
/// a socket pair made here; QEMU gets its end already joined.
fn port_args(agent: Option<i32>, door: Option<i32>) -> Vec<String> {
    let mut a = vec!["-device".to_string(), "virtio-serial-pci,max_ports=3".to_string()];
    for (name, fd) in [("agent", agent), ("door", door)] {
        if let Some(fd) = fd {
            a.extend(["-chardev".into(), format!("socket,id={name},fd={fd}"), "-device".into(), format!("virtserialport,chardev={name},name=nb.{name}")]);
        }
    }
    a
}

/// A socket in the run folder that QEMU answers on (its monitor, a named box's console):
/// made and bound here, then handed over.
fn listener(hand: &mut Handoff, path: &Path) -> Result<i32, String> {
    let _ = fs::remove_file(path);
    let l = UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    hand.give(l)
}

fn monitor_args(hand: &mut Handoff, rd: &Path) -> Result<Vec<String>, String> {
    let fd = listener(hand, &rd.join("mon.sock"))?;
    Ok(vec!["-chardev".into(), format!("socket,id=mon,fd={fd},server=on,wait=off"), "-mon".into(), "chardev=mon,mode=readline".into()])
}

/// The most a box's console may leave on this computer.
const CONSOLE_KEEP: usize = 256 << 10;

/// The console of a box nobody attaches to is read here, and its last part is kept in the
/// box's run folder. The box decides how much it prints, so the file has a limit.
fn console_log_args(hand: &mut Handoff, rd: &Path) -> Result<Vec<String>, String> {
    let (ours, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
    let fd = hand.give(theirs)?;
    let p = rd.join("console.log");
    let f = fs::OpenOptions::new().write(true).create(true).truncate(true).open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    std::thread::Builder::new().name("nb-console".into()).spawn(move || keep_tail(ours, f, CONSOLE_KEEP)).map_err(|e| e.to_string())?;
    Ok(vec!["-chardev".into(), format!("socket,id=con,fd={fd}"), "-serial".into(), "chardev:con".into()])
}

/// Copy `from` into `file` until it ends, never letting the file grow past four times `keep`:
/// when it would, the file is cut back to the last `keep` bytes.
fn keep_tail(mut from: impl Read, mut file: fs::File, keep: usize) {
    use std::io::{Seek, SeekFrom};
    let mut tail: Vec<u8> = Vec::new();
    let mut written = 0usize;
    let mut buf = [0u8; 16 << 10];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 2 * keep {
            let cut = tail.len() - keep;
            tail.drain(..cut);
        }
        if written + n > 4 * keep {
            let last = &tail[tail.len().saturating_sub(keep)..];
            if file.set_len(0).is_err() || file.seek(SeekFrom::Start(0)).is_err() || file.write_all(last).is_err() {
                break;
            }
            written = last.len();
        } else {
            if file.write_all(&buf[..n]).is_err() {
                break;
            }
            written += n;
        }
    }
}

/// This end of a box's network line. What the box opens goes to the door, which checks it
/// (or nowhere, for a box without internet); `BoxVm::expose` opens connections the other way.
fn start_line(rd: &Path, line: UnixStream, net: bool) -> Result<mux::Mux, String> {
    let rd = rd.to_path_buf();
    // Connections at the door right now. A box that opens and drops them without end could
    // otherwise leave thousands behind here, each still on its way to some slow site.
    let busy = Arc::new(());
    let accept: mux::Accept = Box::new(move |_| {
        if !net || Arc::strong_count(&busy) > 2 * mux::MAX_STREAMS {
            return None;
        }
        let (a, b) = UnixStream::pair().ok()?;
        let (rd, busy) = (rd.clone(), busy.clone());
        std::thread::Builder::new()
            .name("nb-door".into())
            .spawn(move || {
                crate::proxy::conn(&rd, a);
                drop(busy);
            })
            .ok()?;
        Some(b.into())
    });
    let out = line.try_clone().map_err(|e| e.to_string())?;
    let m = mux::Mux::new(mux::Side::Host, out, accept);
    let m2 = m.clone();
    std::thread::Builder::new().name("nb-line-in".into()).spawn(move || m2.run(line)).map_err(|e| e.to_string())?;
    Ok(m)
}

/// A disk for the box, which finds it by its serial number: nb-disk (its own), nb-base (an
/// image, shared read-only by every box made from it), nb-new (a builder writes an image).
fn drive_args(path: &Path, serial: &str, read_only: bool) -> Vec<String> {
    static N: AtomicU64 = AtomicU64::new(0);
    let id = format!("d{}", N.fetch_add(1, Ordering::SeqCst));
    // Blocks of zeros are not stored: a freshly formatted disk takes almost no space on yours.
    // (QEMU would glue the box's writes together first, and a write that is not all zeros is
    // stored whole, so it is told not to.)
    let (drive, dev) = if read_only { (",readonly=on", "") } else { (",discard=unmap,detect-zeroes=unmap", ",request-merging=off") };
    vec![
        "-drive".into(),
        // (a comma in the path would start a new setting: QEMU reads two as one)
        format!("file={},if=none,id={id},format=raw,cache=writeback{drive}", path.display().to_string().replace(',', ",,")),
        "-device".into(),
        format!("virtio-blk-pci,drive={id},serial={serial}{dev}"),
    ]
}

/// One entry of a box's --only list, tidied: a name (pypi.org), every name under one
/// (*.pythonhosted.org), or either with a port (example.com:8443). An address pasted from a
/// browser (https://pypi.org/simple/) is cut down to its name.
pub fn site_entry(s: &str) -> Result<String, String> {
    let mut t = s.trim().to_ascii_lowercase();
    if let Some(i) = t.find("://") {
        t = t[i + 3..].to_string();
    }
    if let Some(i) = t.find(['/', '?', '#']) {
        t.truncate(i);
    }
    if let Some(i) = t.rfind('@') {
        t = t[i + 1..].to_string();
    }
    let (name, port) = match t.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') || h.starts_with('[') => {
            let n: u16 = p.parse().map_err(|_| format!("{p} is not a port number"))?;
            if n == 0 {
                return Err("0 is not a port number".into());
            }
            (h.to_string(), Some(n))
        }
        _ => (t.clone(), None),
    };
    let bare = name.trim_start_matches("*.").trim_start_matches('.').trim_matches(|c| c == '[' || c == ']').trim_end_matches('.');
    let ok = !bare.is_empty() && bare.len() <= 253 && bare.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':')) && !bare.contains("..");
    if !ok {
        return Err("give a site name like pypi.org, *.pythonhosted.org or example.com:8443".into());
    }
    Ok(match port {
        Some(p) => format!("{name}:{p}"),
        None => name,
    })
}

/// What the door lets through for this box. The door reads it for every connection.
fn write_policy(o: &Opts, rd: &Path) -> Result<(), String> {
    let pol = json!({"net": o.net, "allow": o.allow, "only": o.only});
    fs::write(rd.join("policy.json"), pol.to_string()).map_err(|e| e.to_string())
}

fn append_line(o: &Opts, mode: &str, extra_ca: bool) -> String {
    // checkpoint copies may use about a quarter of the box's memory (16 to 160 MB)
    let store = (o.mem / 4).clamp(16, 160);
    let con = if cfg!(target_arch = "x86_64") { "ttyS0" } else { "ttyAMA0" };
    let mut s = format!("console={con} quiet loglevel=3 panic=-1 rcupdate.rcu_expedited=1 nb.mode={mode} nb.store={store}");
    if cfg!(target_arch = "x86_64") {
        // The emulator's timers work and run at a known speed (its timer chip counts in billionths
        // of a second), so the box neither tests nor measures them: that takes 0.2 s of a boot,
        // and the measurement goes wrong when many boxes start at the same moment.
        s.push_str(" tsc=reliable no_timer_check nb.apic_hz=1000000000");
        if let Some(khz) = host_tsc_khz() {
            s.push_str(&format!(" tsc_early_khz={khz}"));
        }
    }
    // Memory the box has stopped using goes back to your computer in pieces of 64 KB and up
    // (the kernel's own default is 4 MB, which a busy box rarely has free in one piece).
    s.push_str(" page_reporting.page_reporting_order=4");
    if let Some(n) = &o.name {
        s.push_str(&format!(" nb.name={n}"));
    }
    if o.net {
        s.push_str(" nb.net=proxy");
        if extra_ca {
            s.push_str(" nb.ca=1");
        }
    }
    if o.root {
        s.push_str(" nb.root=1");
    }
    s
}

/// Make (or keep) a sparse disk file of the right size.
pub fn ensure_disk(path: &Path, mb: u64) -> Result<(), String> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let f = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path).map_err(|e| format!("disk {}: {e}", path.display()))?;
    let want = mb << 20;
    let have = f.metadata().map(|m| m.len()).unwrap_or(0);
    if have < want {
        f.set_len(want).map_err(|e| format!("disk {}: {e}", path.display()))?;
    }
    Ok(())
}

/// What a box needs besides the built-in kernel: its disks (an image's shared one, its own),
/// and certificates for the door to hand over.
struct Disks {
    args: Vec<String>,
    /// a throwaway disk, deleted with the box
    temp: Option<PathBuf>,
    extra_ca: bool,
    image: Option<crate::images::Base>,
    /// the disk files, for the jail: read only, and read and write
    ro: Vec<PathBuf>,
    rw: Vec<PathBuf>,
}

/// The files one QEMU may touch: the box's kernel and first disk, and its disks.
fn jail_spec(o: &Opts, qemu: &str, kernel: &Path, initrd: &Path, d: &Disks) -> jail::Spec {
    let mut read = vec![kernel.to_path_buf(), initrd.to_path_buf()];
    read.extend(d.ro.iter().cloned());
    jail::Spec { qemu: qemu_path(qemu), read, write: d.rw.clone(), exec: vec![], biggest_file: Some(biggest(&d.rw, o.mem)) }
}

/// How big a file QEMU may make: as big as the box's disk. (Or as its memory, which some QEMUs
/// keep in a file that has no name.)
fn biggest(disks: &[PathBuf], mem_mb: u32) -> u64 {
    disks.iter().filter_map(|p| fs::metadata(p).ok()).map(|m| m.len()).max().unwrap_or(0).max((mem_mb as u64) << 20)
}

fn disks(o: &Opts, rd: &Path) -> Result<Disks, String> {
    let mut d = Disks { args: vec![], temp: None, extra_ca: false, image: None, ro: vec![], rw: vec![] };
    // (QEMU starts in /, so every path it gets is a full one)
    let full = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if o.image.is_some() || o.image_digest.is_some() {
        let base = crate::images::base_for(o)?;
        let p = full(&base.disk);
        d.args.extend(drive_args(&p, "nb-base", true));
        d.ro.push(p);
        d.image = Some(base);
    }
    if o.disk_mb > 0 {
        let p = match &o.disk_path {
            Some(p) => p.clone(),
            None => {
                let p = scratch_disk(rd);
                d.temp = Some(p.clone());
                p
            }
        };
        ensure_disk(&p, o.disk_mb)?;
        let p = full(&p);
        d.args.extend(drive_args(&p, "nb-disk", false));
        d.rw.push(p);
    }
    if o.net {
        d.extra_ca = crate::proxy::write_extra_ca(rd);
    }
    Ok(d)
}

/// Where a throwaway box keeps its own disk: next to its run folder, unless that is in memory
/// (a tmpfs /tmp would hold a whole pip install in RAM), then in nakedbox's own folder.
fn scratch_disk(rd: &Path) -> PathBuf {
    let id = rd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if in_memory_fs(rd) {
        let d = scratch_dir();
        let _ = image::private_dir(&d);
        d.join(format!("{id}.img"))
    } else {
        rd.join("disk.img")
    }
}

pub fn scratch_dir() -> PathBuf {
    crate::fleet::home_dir().join("scratch")
}

#[cfg(target_os = "linux")]
fn in_memory_fs(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap_or_default();
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    unsafe { libc::statfs(c.as_ptr(), &mut st) == 0 && st.f_type as i64 == 0x0102_1994 }
}

#[cfg(not(target_os = "linux"))]
fn in_memory_fs(_: &Path) -> bool {
    false
}

/// Open a box with its console on this terminal (a root shell for you).
pub fn interactive(o: &Opts) -> Result<i32, String> {
    let (k, i) = image::ensure()?;
    let qemu = find_qemu(o)?;
    let rd = rundir(None)?;
    let mut temp = None;
    let res = (|| {
        write_policy(o, &rd)?;
        let d = disks(o, &rd)?;
        temp = d.temp.clone();
        let mut hand = Handoff::default();
        let (mut args, _) = base_args(o, &qemu, &k, &i, &append_line(o, "shell", d.extra_ca));
        args.extend(["-chardev".into(), "stdio,id=con,signal=off".into(), "-serial".into(), "chardev:con".into()]);
        // no brain runs in a shell of your own, but the box still has its door
        let (line, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
        args.extend(port_args(None, Some(hand.give(theirs)?)));
        args.extend(monitor_args(&mut hand, &rd)?);
        args.extend(d.args.iter().cloned());
        let mut spec = jail_spec(o, &qemu, &k, &i, &d);
        if fs::metadata("/dev/stdout").map(|m| m.is_file()).unwrap_or(false) {
            spec.biggest_file = None; // the box's screen goes to a file of yours (`nakedbox > log`)
        }
        let jail = jail::prepare(&spec);
        jail::check(&jail)?;
        args.extend(jail.qemu_args(&qemu));
        if o.verbose {
            eprintln!("nakedbox: {qemu} {}", args.join(" "));
        }
        let mut cmd = Command::new(&qemu);
        cmd.args(&args);
        arm(&mut cmd, &hand, jail);
        let mut child = cmd.spawn().map_err(|e| spawn_error(&qemu, e))?;
        drop(hand);
        let door = start_line(&rd, line, o.net);
        let st = child.wait();
        if let Ok(door) = door {
            door.close();
        }
        Ok(st.map_err(|e| e.to_string())?.code().unwrap_or(0))
    })();
    if let Some(t) = &temp {
        let _ = fs::remove_file(t);
    }
    rundir_done(&rd);
    res
}

/// A builder box: it formats `disk` (one inode per `ratio` bytes) and writes onto it the image
/// stream that `feed` sends, then stops. Returns what it reported.
pub fn build_image(o: &Opts, disk: &Path, ratio: u64, feed: impl FnOnce(&mut UnixStream) -> Result<(), String>) -> Result<Value, String> {
    let (k, i) = image::ensure()?;
    let qemu = find_qemu(o)?;
    let rd = rundir(None)?;
    let res = (|| {
        let bo = Opts { mem: 512, cpus: 1, net: false, image: None, name: None, root: false, ..o.clone() };
        let mut append = append_line(&bo, "build", false);
        append.push_str(&format!(" nb.ratio={ratio}"));
        let disk = fs::canonicalize(disk).unwrap_or_else(|_| disk.to_path_buf());
        let mut hand = Handoff::default();
        let (mut stream, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
        let (mut args, _) = base_args(&bo, &qemu, &k, &i, &append);
        args.extend(console_log_args(&mut hand, &rd)?);
        args.extend(port_args(Some(hand.give(theirs)?), None));
        args.extend(drive_args(&disk, "nb-new", false));
        // the builder reads an image that came from the internet: it is locked up like any box
        let own = vec![disk.clone()];
        let jail = jail::prepare(&jail::Spec { qemu: qemu_path(&qemu), read: vec![k.clone(), i.clone()], biggest_file: Some(biggest(&own, bo.mem)), write: own, exec: vec![] });
        jail::check(&jail)?;
        args.extend(jail.qemu_args(&qemu));
        if o.verbose {
            eprintln!("nakedbox: {qemu} {}", args.join(" "));
        }
        let mut cmd = Command::new(&qemu);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        arm(&mut cmd, &hand, jail);
        let mut child = cmd.spawn().map_err(|e| spawn_error(&qemu, e))?;
        drop(hand);
        let console = || {
            // what the box printed last is written by another thread: give it a moment
            std::thread::sleep(Duration::from_millis(60));
            String::from_utf8_lossy(&fs::read(rd.join("console.log")).unwrap_or_default()).lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
        };
        // what the builder says, read alongside (it may stop early, say when its disk is full)
        let (tx, rx) = mpsc::channel::<Value>();
        let rs = stream.try_clone().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let mut r = BufReader::new(rs.try_clone().expect("socket"));
            let mut line = Vec::new();
            loop {
                match read_line(&mut r, &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if let Some(v) = parse_reply(&line) {
                    let end = v["event"] == "built";
                    let _ = tx.send(v);
                    if end {
                        break;
                    }
                }
            }
            // stop a feed that is still sending: nobody reads it any more
            let _ = rs.shutdown(std::net::Shutdown::Both);
        });
        let started = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(v) if v["event"] == "building" => break,
                Ok(v) if v["event"] == "built" => return Err(crate::flight::plain(v["error"].as_str().unwrap_or("the builder stopped"))),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) if started.elapsed() < Duration::from_secs(180) => {
                    if let Ok(Some(_)) = child.try_wait() {
                        let why = qemu_failure(&mut child);
                        return Err(format!("the builder box stopped while starting: {} {why}", console()).trim().to_string());
                    }
                }
                Err(_) => {
                    let why = qemu_failure(&mut child);
                    return Err(format!("the builder box did not start: {} {why}", console()).trim().to_string());
                }
            }
        }
        let fed = feed(&mut stream);
        let built = loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(v) if v["event"] == "built" => break Ok(v),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Ok(Some(_)) = child.try_wait() {
                        break Err(format!("the builder box stopped: {}", console()));
                    }
                }
                Err(_) => break Err(format!("lost the builder box: {}", console())),
            }
        };
        // it writes everything out and turns itself off
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(60) {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        let built = built?;
        if built["ok"] != json!(true) {
            return Err(format!("could not make the image disk: {}", crate::flight::plain(built["error"].as_str().unwrap_or("unknown error"))));
        }
        fed?;
        Ok(built)
    })();
    rundir_done(&rd);
    res
}

pub fn summary(req: &Value) -> String {
    let op = req["op"].as_str().unwrap_or("?");
    let detail = match op {
        "run" => req["cmd"].as_str().unwrap_or("").to_string(),
        "read" | "write" => req["path"].as_str().unwrap_or("").to_string(),
        "web" => format!("{} {}", req["tool"].as_str().unwrap_or(""), req["args"]["url"].as_str().or(req["args"]["query"].as_str()).unwrap_or("")),
        "rewind" => req["to"].as_str().unwrap_or("").to_string(),
        "checkpoint" => req["name"].as_str().unwrap_or("").to_string(),
        _ => String::new(),
    };
    let one: String = detail.replace('\n', " ").chars().take(120).collect();
    if one.trim().is_empty() {
        op.to_string()
    } else {
        format!("{op}: {}", one.trim())
    }
}

impl BoxVm {
    pub fn boot(o: &Opts) -> Result<BoxVm, String> {
        let t0 = Instant::now();
        let (k, i) = image::ensure()?;
        let qemu = find_qemu(o)?;
        let rd = rundir(o.name.as_deref())?;
        let d = write_policy(o, &rd).and_then(|_| disks(o, &rd)).inspect_err(|_| rundir_done(&rd))?;
        let temp_disk = d.temp.clone();
        // something went wrong: leave nothing behind
        let fail = |child: Option<&mut Child>, e: String| -> String {
            if let Some(c) = child {
                let _ = c.kill();
                let _ = c.wait();
            }
            if let Some(t) = &temp_disk {
                let _ = fs::remove_file(t);
            }
            rundir_done(&rd);
            e
        };
        let mode = if o.name.is_some() { "box" } else { "agent" };
        let (mut args, accel) = base_args(o, &qemu, &k, &i, &append_line(o, mode, d.extra_ca));
        let mut hand = Handoff::default();
        let lines = (|| {
            if o.name.is_some() {
                // a console you can attach to later with `nakedbox sh NAME`
                let fd = listener(&mut hand, &rd.join("con.sock"))?;
                args.extend(["-chardev".into(), format!("socket,id=con,fd={fd},server=on,wait=off"), "-serial".into(), "chardev:con".into()]);
            } else {
                args.extend(console_log_args(&mut hand, &rd)?);
            }
            let (agent, agent_theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
            let (line, line_theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
            args.extend(port_args(Some(hand.give(agent_theirs)?), Some(hand.give(line_theirs)?)));
            args.extend(monitor_args(&mut hand, &rd)?);
            let line2 = line.try_clone().map_err(|e| e.to_string())?;
            Ok::<_, String>((agent, line, line2))
        })();
        let (stream, line_sock, line2) = lines.map_err(|e| fail(None, e))?;
        args.extend(d.args.iter().cloned());
        let jail = jail::prepare(&jail_spec(o, &qemu, &k, &i, &d));
        jail::check(&jail).map_err(|e| fail(None, e))?;
        args.extend(jail.qemu_args(&qemu));
        if o.verbose {
            eprintln!("nakedbox: {qemu} {}", args.join(" "));
        }
        let mut cmd = Command::new(&qemu);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        arm(&mut cmd, &hand, jail);
        let mut child = cmd.spawn().map_err(|e| fail(None, spawn_error(&qemu, e)))?;
        // QEMU has its ends now: ours must be the only other ones, or we would never see it go
        drop(hand);
        let line = start_line(&rd, line2, o.net).map_err(|e| fail(Some(&mut child), e))?;
        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let (rtx, rrx) = mpsc::channel::<Value>();
        {
            let rs = stream.try_clone().map_err(|e| fail(Some(&mut child), e.to_string()))?;
            let pending = pending.clone();
            let alive = alive.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::with_capacity(1 << 20, rs);
                let mut line = Vec::new();
                loop {
                    match read_line(&mut r, &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let Some(v) = parse_reply(&line) else { continue };
                    if v.get("event").is_some() {
                        let ready = v["event"] == "ready";
                        if rtx.send(v).is_err() && ready {
                            // long after the start: the box's helper was killed and started
                            // again, so nobody will answer what it was doing
                            pending.lock().unwrap().clear();
                        }
                        continue;
                    }
                    if let Some(id) = v.get("id").and_then(|x| x.as_u64()) {
                        if let Some(tx) = pending.lock().unwrap().remove(&id) {
                            let _ = tx.send(v);
                        }
                    }
                }
                alive.store(false, Ordering::SeqCst);
                pending.lock().unwrap().clear();
            });
        }
        let ready = loop {
            match rrx.recv_timeout(Duration::from_millis(100)) {
                Ok(v) if v["event"] == "ready" => break v,
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if t0.elapsed() > Duration::from_secs(120) {
                        line.close();
                        return Err(fail(Some(&mut child), "the box did not start within 120 seconds".into()));
                    }
                    if let Ok(Some(_)) = child.try_wait() {
                        line.close();
                        let why = qemu_failure(&mut child);
                        return Err(fail(None, format!("the box stopped while starting: {why}")));
                    }
                }
                Err(_) => {
                    // its line closed: QEMU is gone, or never came up
                    line.close();
                    let why = qemu_failure(&mut child);
                    return Err(fail(None, if why.is_empty() { "lost the box while starting".to_string() } else { format!("QEMU did not start: {why}") }));
                }
            }
        };
        let qemu_pid = child.id();
        Ok(BoxVm {
            child: Mutex::new(child),
            qemu_pid,
            writer: Mutex::new(Sender::new(stream)),
            pending,
            next: AtomicU64::new(1),
            alive,
            stopped: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            activity: Mutex::new(Activity::default()),
            ready,
            started_at: crate::flight::now(),
            boot_ms: t0.elapsed().as_millis() as u64,
            accel,
            rundir: rd,
            opts: o.clone(),
            temp_disk,
            image: d.image,
            line,
            line_sock,
            exposed: Mutex::new(Vec::new()),
        })
    }

    /// Open a port of the box on this computer (127.0.0.1 only). `host_port` 0 takes a free
    /// one. Returns the port on this computer. A connection to it is carried into the box and
    /// joined to that port there (whether the program listens on 127.0.0.1 or on 0.0.0.0).
    pub fn expose(&self, box_port: u16, host_port: u16) -> Result<u16, String> {
        let l = std::net::TcpListener::bind(("127.0.0.1", host_port)).map_err(|e| format!("port {host_port} on this computer: {e}"))?;
        let hp = l.local_addr().map_err(|e| e.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let (stop2, line) = (stop.clone(), self.line.clone());
        std::thread::Builder::new()
            .name("nb-port".into())
            .spawn(move || {
                for c in l.incoming() {
                    if stop2.load(Ordering::SeqCst) || line.is_dead() {
                        break;
                    }
                    match c {
                        Ok(c) => {
                            let _ = c.set_nodelay(true);
                            // (a box that is still starting gets a moment)
                            let _ = line.open(&box_port.to_le_bytes(), c.into(), Duration::from_secs(20));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        self.exposed.lock().unwrap().push(Exposed { host_port: hp, box_port, stop });
        Ok(hp)
    }

    /// Ports opened so far: (on this computer, in the box).
    pub fn ports(&self) -> Vec<(u16, u16)> {
        self.exposed.lock().unwrap().iter().map(|e| (e.host_port, e.box_port)).collect()
    }

    pub fn alive(&self) -> bool {
        if self.stopped.load(Ordering::SeqCst) || !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        matches!(self.child.lock().unwrap().try_wait(), Ok(None))
    }

    /// Send one request to the brain inside the box and wait for its answer.
    pub fn call(&self, mut req: Value, timeout: Duration) -> Result<Value, String> {
        if !self.alive.load(Ordering::SeqCst) || self.stopped.load(Ordering::SeqCst) {
            return Err("the box has stopped".into());
        }
        if self.paused.load(Ordering::SeqCst) {
            return Err("the box is paused by the user (resume it in the nakedbox panel, or with nakedbox resume)".into());
        }
        {
            let op = req["op"].as_str().unwrap_or("");
            if !matches!(op, "info" | "ping" | "timeline" | "checkpoints") {
                let mut a = self.activity.lock().unwrap();
                a.calls += 1;
                a.last = summary(&req);
                a.last_t = crate::flight::now();
            }
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        req["id"] = json!(id);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        // Time spent paused by the user does not count against the timeout.
        let mut deadline = Instant::now() + timeout;
        {
            let mut s = req.to_string();
            s.push('\n');
            // (another call may be busy sending something big: wait for it, but not forever)
            let sent = loop {
                match self.writer.try_lock() {
                    Ok(mut w) => break w.send(s.as_bytes(), deadline),
                    Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner().send(s.as_bytes(), deadline),
                    Err(std::sync::TryLockError::WouldBlock) if Instant::now() >= deadline => {
                        break Err("the box is still busy with something it was sent before".into());
                    }
                    Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(1)),
                }
            };
            if let Err(e) = sent {
                self.pending.lock().unwrap().remove(&id);
                return Err(e);
            }
        }
        let got = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break Err(mpsc::RecvTimeoutError::Timeout);
            }
            match rx.recv_timeout(left.min(Duration::from_millis(250))) {
                Ok(v) => break Ok(v),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.paused.load(Ordering::SeqCst) {
                        deadline += Duration::from_millis(250);
                    }
                    if !self.alive.load(Ordering::SeqCst) || self.stopped.load(Ordering::SeqCst) {
                        break Err(mpsc::RecvTimeoutError::Disconnected);
                    }
                }
                Err(e) => break Err(e),
            }
        };
        match got {
            Ok(v) => {
                if v.get("ok") == Some(&json!(true)) {
                    Ok(v)
                } else {
                    Err(crate::flight::plain(v.get("error").and_then(|e| e.as_str()).unwrap_or("the box said no")))
                }
            }
            Err(e) => {
                self.pending.lock().unwrap().remove(&id);
                if self.alive.load(Ordering::SeqCst) && !self.stopped.load(Ordering::SeqCst) {
                    Err(match e {
                        mpsc::RecvTimeoutError::Timeout => "no answer from the box in time".into(),
                        mpsc::RecvTimeoutError::Disconnected => "the box's own helper program was stopped and started again, so this step was cut off".to_string(),
                    })
                } else {
                    Err("the box has stopped".into())
                }
            }
        }
    }

    /// Run a QEMU monitor command (pause, resume).
    pub fn monitor(&self, cmd: &str) -> Result<String, String> {
        let mut s = UnixStream::connect(self.rundir.join("mon.sock")).map_err(|e| format!("monitor: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let read_prompt = |s: &mut UnixStream| -> Result<String, String> {
            let mut out = Vec::new();
            let mut b = [0u8; 4096];
            loop {
                let n = s.read(&mut b).map_err(|e| format!("monitor: {e}"))?;
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&b[..n]);
                if out.ends_with(b"(qemu) ") {
                    break;
                }
            }
            Ok(String::from_utf8_lossy(&out).into_owned())
        };
        read_prompt(&mut s)?;
        s.write_all(format!("{cmd}\n").as_bytes()).map_err(|e| e.to_string())?;
        let out = read_prompt(&mut s)?;
        // The monitor echoes the command with terminal codes; keep the lines after it.
        let clean: String = out
            .lines()
            .skip(1)
            .filter(|l| !l.starts_with("(qemu)"))
            .map(|l| l.trim_matches(|c: char| c.is_control()).to_string())
            .collect::<Vec<_>>()
            .join("\n");
        Ok(clean.trim().to_string())
    }

    pub fn pause(&self) -> Result<(), String> {
        self.monitor("stop")?;
        self.paused.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn resume(&self) -> Result<(), String> {
        self.monitor("cont")?;
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    #[allow(dead_code)]
    pub fn console_tail(&self, n: usize) -> String {
        let s = String::from_utf8_lossy(&fs::read(self.rundir.join("console.log")).unwrap_or_default()).into_owned();
        let lines: Vec<&str> = s.lines().collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    }

    /// Shut the box down cleanly (its disk is written out), or pull the plug after `wait`.
    pub fn shutdown(&self, wait: Duration) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        if self.paused.load(Ordering::SeqCst) {
            let _ = self.resume();
        }
        if self.alive.load(Ordering::SeqCst) {
            let _ = self.call(json!({"op":"poweroff"}), Duration::from_secs(3));
            let t0 = Instant::now();
            while t0.elapsed() < wait {
                if !matches!(self.child.lock().unwrap().try_wait(), Ok(None)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.stop();
    }

    /// Pull the plug.
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut c = self.child.lock().unwrap();
            let _ = c.kill();
            let _ = c.wait();
        }
        // its network line, and the ports that led into it
        self.line.close();
        let _ = self.line_sock.shutdown(std::net::Shutdown::Both);
        for e in self.exposed.lock().unwrap().drain(..) {
            e.stop.store(true, Ordering::SeqCst);
            // (wakes the thread that waits for connections, so it lets go of the port)
            let _ = std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], e.host_port)), Duration::from_millis(200));
        }
        if let Some(d) = &self.temp_disk {
            let _ = fs::remove_file(d);
        }
        rundir_done(&self.rundir);
    }
}

impl Drop for BoxVm {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_list_entries_are_tidied() {
        let ok = |a: &str, b: &str| assert_eq!(super::site_entry(a).as_deref(), Ok(b), "{a}");
        ok("pypi.org", "pypi.org");
        ok(" PyPI.org ", "pypi.org");
        ok("https://pypi.org/simple/six/", "pypi.org");
        ok("*.pythonhosted.org", "*.pythonhosted.org");
        ok(".github.com", ".github.com");
        ok("example.com:8443", "example.com:8443");
        ok("http://user@example.com:8080/x?y", "example.com:8080");
        ok("[2001:db8::1]:443", "[2001:db8::1]:443");
        for bad in ["", "*", "https://", "exa mple.com", "example.com:0", "example.com:http", "a..b", "ex;ample.com"] {
            assert!(super::site_entry(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn a_console_that_never_stops_keeps_only_its_end() {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!("nb-console-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("console.log");
        let f = std::fs::File::create(&p).unwrap();
        // 3 MB of console text, numbered lines, with a limit of 16 KB to keep
        let mut text = Vec::new();
        let mut n = 0u32;
        while text.len() < 3 << 20 {
            text.extend_from_slice(format!("line {n}\n").as_bytes());
            n += 1;
        }
        super::keep_tail(&text[..], f, 16 << 10);
        let mut got = String::new();
        std::fs::File::open(&p).unwrap().read_to_string(&mut got).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.len() <= 4 * (16 << 10), "{} bytes kept", got.len());
        assert!(got.ends_with(&format!("line {}\n", n - 1)), "the end of the console is kept");
    }

    #[test]
    fn a_line_from_a_box_has_a_limit() {
        use std::io::Read;
        let mut line = Vec::new();
        let mut r = std::io::BufReader::new(&b"one\ntwo"[..]);
        assert_eq!(super::read_line(&mut r, &mut line).unwrap(), 4);
        assert_eq!(line, b"one\n");
        assert_eq!(super::read_line(&mut r, &mut line).unwrap(), 3);
        assert_eq!(super::read_line(&mut r, &mut line).unwrap(), 0);
        // a line with no end stops at the limit instead of growing forever
        let mut r = std::io::BufReader::with_capacity(1 << 20, std::io::repeat(b'x').take(super::MAX_LINE as u64 + (4 << 20)));
        assert!(super::read_line(&mut r, &mut line).is_err());
        assert!(line.len() <= super::MAX_LINE);
    }

    #[test]
    fn a_reply_with_too_many_values_is_dropped() {
        use super::{parse_reply, MAX_VALUES};
        assert!(parse_reply(b"{\"id\":1,\"ok\":true}").is_some());
        assert!(parse_reply(b"not json").is_none());
        // a big text is fine (commas and brackets inside it do not count) ...
        let text = format!("{{\"id\":1,\"content\":\"{}\\\"[,{{\"}}", ",[{".repeat(MAX_VALUES));
        assert_eq!(parse_reply(text.as_bytes()).unwrap()["id"], 1);
        // ... a list of millions of tiny values is not
        let bomb = format!("[{}0]", "0,".repeat(MAX_VALUES + 1));
        assert!(parse_reply(bomb.as_bytes()).is_none());
        // and one nested too deep never gets to use up the stack
        assert!(parse_reply("[".repeat(500_000).as_bytes()).is_none());
    }

    #[test]
    fn a_box_that_stops_reading_does_not_hang_us() {
        use std::io::Read;
        use std::time::{Duration, Instant};
        let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut s = super::Sender::new(ours);
        // nobody reads: a big message cannot go out, and that is said within its deadline
        let big = vec![b'a'; 4 << 20];
        let t = Instant::now();
        assert!(s.send(&big, Instant::now() + Duration::from_millis(600)).is_err());
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(!s.rest.is_empty(), "the rest is kept");
        // the box reads again: it gets the first message whole, then the next one
        let h = std::thread::spawn(move || {
            let mut got = vec![0u8; (4 << 20) + 5];
            theirs.read_exact(&mut got).unwrap();
            got
        });
        s.send(b"hello", Instant::now() + Duration::from_secs(20)).unwrap();
        let got = h.join().unwrap();
        assert!(got[..4 << 20].iter().all(|&b| b == b'a') && &got[4 << 20..] == b"hello");
    }

    #[test]
    fn sizes_parse() {
        use super::parse_mb;
        assert_eq!(parse_mb("512"), Some(512));
        assert_eq!(parse_mb("512M"), Some(512));
        assert_eq!(parse_mb("2G"), Some(2048));
        assert_eq!(parse_mb("2gb"), Some(2048));
        assert_eq!(parse_mb("1.5G"), Some(1536));
        assert_eq!(parse_mb("1T"), Some(1 << 20));
        assert_eq!(parse_mb("2GiB"), Some(2048));
        assert_eq!(parse_mb("abc"), None);
        assert_eq!(parse_mb("-1"), None);
    }
}
