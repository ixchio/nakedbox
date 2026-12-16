//! Starting a box with QEMU and talking to the brain inside it.

use crate::image;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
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
            share: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            qemu: None,
            verbose: false,
            cpus_set: false,
            mem_set: false,
            disk_set: false,
            image: None,
            image_digest: None,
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

/// If nakedbox is killed, take the box down with it (Linux).
fn die_with_parent(cmd: &mut Command) {
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

pub fn find_qemu(o: &Opts) -> Result<String, String> {
    if let Some(q) = o.qemu.clone().or_else(|| std::env::var("NAKEDBOX_QEMU").ok()) {
        return Ok(q);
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

/// Does this QEMU have free page reporting (boxes hand unused memory back)?
fn qemu_has_page_reporting(qemu: &str) -> bool {
    static HAS: OnceLock<bool> = OnceLock::new();
    *HAS.get_or_init(|| {
        Command::new(qemu)
            .args(["-device", "virtio-balloon-pci,help"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("free-page-reporting"))
            .unwrap_or(false)
    })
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
    writer: Mutex<UnixStream>,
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
    if qemu_has_page_reporting(qemu) {
        // the box hands memory it no longer uses back to your computer
        a.extend(["-device".into(), "virtio-balloon-pci,free-page-reporting=on".into()]);
    }
    (a, label)
}

/// The line to the brain inside the box: a virtio port named nb.agent (fast, and the same on
/// every kind of computer).
fn agent_args(sock: &Path) -> Vec<String> {
    vec![
        "-device".into(),
        "virtio-serial-pci,max_ports=2".into(),
        "-chardev".into(),
        format!("socket,id=agent,path={},server=on,wait=on", sock.display()),
        "-device".into(),
        "virtserialport,chardev=agent,name=nb.agent".into(),
    ]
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
        format!("file={},if=none,id={id},format=raw,cache=writeback{drive}", path.display()),
        "-device".into(),
        format!("virtio-blk-pci,drive={id},serial={serial}{dev}"),
    ]
}

fn net_args(o: &Opts, rd: &Path) -> Vec<String> {
    // restrict=on: the box cannot reach your computer or any network by itself.
    // Its only way out is the nakedbox proxy below, which checks and logs every request.
    let mut nd = String::from("user,id=n0,restrict=on,ipv6=off");
    if o.net {
        let exe = rd.join("nb");
        nd.push_str(&format!(",guestfwd=tcp:10.0.2.100:3128-cmd:{} __proxy {}", exe.display(), rd.display()));
    }
    vec!["-netdev".into(), nd, "-device".into(), "virtio-net-pci,netdev=n0".into()]
}

fn write_policy(o: &Opts, rd: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let link = rd.join("nb");
    let _ = fs::remove_file(&link);
    std::os::unix::fs::symlink(&exe, &link).map_err(|e| e.to_string())?;
    let pol = json!({"allow": o.allow});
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
}

fn disks(o: &Opts, rd: &Path) -> Result<Disks, String> {
    let mut d = Disks { args: vec![], temp: None, extra_ca: false, image: None };
    if o.image.is_some() || o.image_digest.is_some() {
        let base = crate::images::base_for(o)?;
        d.args.extend(drive_args(&base.disk, "nb-base", true));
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
        d.args.extend(drive_args(&p, "nb-disk", false));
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
        let _ = fs::create_dir_all(&d);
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
    write_policy(o, &rd)?;
    let d = match disks(o, &rd) {
        Ok(d) => d,
        Err(e) => {
            rundir_done(&rd);
            return Err(e);
        }
    };
    let (mut args, _) = base_args(o, &qemu, &k, &i, &append_line(o, "shell", d.extra_ca));
    args.extend(["-chardev".into(), "stdio,id=con,signal=off".into(), "-serial".into(), "chardev:con".into()]);
    args.extend(net_args(o, &rd));
    args.extend(["-monitor".into(), format!("unix:{},server=on,wait=off", rd.join("mon.sock").display())]);
    args.extend(d.args);
    if o.verbose {
        eprintln!("nakedbox: {qemu} {}", args.join(" "));
    }
    let st = Command::new(&qemu).args(&args).status();
    if let Some(t) = &d.temp {
        let _ = fs::remove_file(t);
    }
    rundir_done(&rd);
    Ok(st.map_err(|e| format!("could not start {qemu}: {e}"))?.code().unwrap_or(0))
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
        let sock = rd.join("agent.sock");
        let (mut args, _) = base_args(&bo, &qemu, &k, &i, &append);
        args.extend(["-serial".into(), format!("file:{}", rd.join("console.log").display())]);
        args.extend(agent_args(&sock));
        args.extend(drive_args(disk, "nb-new", false));
        if o.verbose {
            eprintln!("nakedbox: {qemu} {}", args.join(" "));
        }
        let mut cmd = Command::new(&qemu);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        die_with_parent(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("could not start {qemu}: {e}"))?;
        let console = || fs::read_to_string(rd.join("console.log")).unwrap_or_default().lines().rev().take(8).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        let mut stream = None;
        for _ in 0..4000 {
            if let Ok(s) = UnixStream::connect(&sock) {
                stream = Some(s);
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let Some(mut stream) = stream else {
            let _ = child.kill();
            let _ = child.wait();
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            return Err(format!("QEMU did not start: {}", err.trim()));
        };
        // what the builder says, read alongside (it may stop early, say when its disk is full)
        let (tx, rx) = mpsc::channel::<Value>();
        let rs = stream.try_clone().map_err(|e| e.to_string())?;
        std::thread::spawn(move || {
            let mut r = BufReader::new(rs.try_clone().expect("socket"));
            let mut line = Vec::new();
            loop {
                line.clear();
                match r.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if let Ok(v) = serde_json::from_slice::<Value>(&line) {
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
                Ok(v) if v["event"] == "built" => return Err(v["error"].as_str().unwrap_or("the builder stopped").to_string()),
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) if started.elapsed() < Duration::from_secs(180) => {
                    if let Ok(Some(_)) = child.try_wait() {
                        return Err(format!("the builder box stopped while starting: {}", console()));
                    }
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("the builder box did not start: {}", console()));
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
            return Err(format!("could not make the image disk: {}", built["error"].as_str().unwrap_or("unknown error")));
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
        write_policy(o, &rd)?;
        let d = match disks(o, &rd) {
            Ok(d) => d,
            Err(e) => {
                rundir_done(&rd);
                return Err(e);
            }
        };
        let sock = rd.join("agent.sock");
        let mode = if o.name.is_some() { "box" } else { "agent" };
        let (mut args, accel) = base_args(o, &qemu, &k, &i, &append_line(o, mode, d.extra_ca));
        if o.name.is_some() {
            // a console you can attach to later with `nakedbox sh NAME`
            args.extend(["-chardev".into(), format!("socket,id=con,path={},server=on,wait=off", rd.join("con.sock").display()), "-serial".into(), "chardev:con".into()]);
        } else {
            args.extend(["-serial".into(), format!("file:{}", rd.join("console.log").display())]);
        }
        args.extend(agent_args(&sock));
        args.extend(net_args(o, &rd));
        args.extend(["-monitor".into(), format!("unix:{},server=on,wait=off", rd.join("mon.sock").display())]);
        args.extend(d.args);
        let temp_disk = d.temp;
        if o.verbose {
            eprintln!("nakedbox: {qemu} {}", args.join(" "));
        }
        let mut cmd = Command::new(&qemu);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        die_with_parent(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("could not start {qemu}: {e}"))?;
        let mut stream = None;
        for _ in 0..2000 {
            if let Ok(s) = UnixStream::connect(&sock) {
                stream = Some(s);
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let Some(stream) = stream else {
            let _ = child.kill();
            let _ = child.wait();
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            if let Some(t) = &temp_disk {
                let _ = fs::remove_file(t);
            }
            rundir_done(&rd);
            return Err(format!("QEMU did not start: {}", err.trim()));
        };
        let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>> = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let (rtx, rrx) = mpsc::channel::<Value>();
        {
            let rs = stream.try_clone().map_err(|e| e.to_string())?;
            let pending = pending.clone();
            let alive = alive.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::with_capacity(1 << 20, rs);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match r.read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
                    if v.get("event").is_some() {
                        let _ = rtx.send(v);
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
                        let _ = child.kill();
                        let _ = child.wait();
                        if let Some(t) = &temp_disk {
                            let _ = fs::remove_file(t);
                        }
                        rundir_done(&rd);
                        return Err("the box did not start within 120 seconds".into());
                    }
                    if let Ok(Some(_)) = child.try_wait() {
                        let mut err = String::new();
                        if let Some(mut e) = child.stderr.take() {
                            let _ = e.read_to_string(&mut err);
                        }
                        if let Some(t) = &temp_disk {
                            let _ = fs::remove_file(t);
                        }
                        rundir_done(&rd);
                        return Err(format!("the box stopped while starting: {}", err.trim()));
                    }
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(t) = &temp_disk {
                        let _ = fs::remove_file(t);
                    }
                    rundir_done(&rd);
                    return Err("lost the box while starting".into());
                }
            }
        };
        let qemu_pid = child.id();
        Ok(BoxVm {
            child: Mutex::new(child),
            qemu_pid,
            writer: Mutex::new(stream),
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
        })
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
        {
            let mut w = self.writer.lock().unwrap();
            let mut s = req.to_string();
            s.push('\n');
            if let Err(e) = w.write_all(s.as_bytes()) {
                self.pending.lock().unwrap().remove(&id);
                return Err(format!("could not reach the box: {e}"));
            }
        }
        // Time spent paused by the user does not count against the timeout.
        let mut deadline = Instant::now() + timeout;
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
                    Err(v.get("error").and_then(|e| e.as_str()).unwrap_or("the box said no").to_string())
                }
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                if self.alive.load(Ordering::SeqCst) && !self.stopped.load(Ordering::SeqCst) {
                    Err("no answer from the box in time".into())
                } else {
                    Err("the box has stopped".into())
                }
            }
        }
    }

    /// Run a QEMU monitor command (open ports, pause, resume).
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
        let s = fs::read_to_string(self.rundir.join("console.log")).unwrap_or_default();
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
