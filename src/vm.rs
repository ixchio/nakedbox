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
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Opts {
    pub mem: u32,
    pub net: bool,
    pub root: bool,
    pub allow: Vec<String>,
    pub share: PathBuf,
    pub qemu: Option<String>,
    pub verbose: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            mem: 256,
            net: true,
            root: false,
            allow: vec![],
            share: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            qemu: None,
            verbose: false,
        }
    }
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
    for name in ["qemu-system-i386", "qemu-system-x86_64"] {
        for d in &dirs {
            let p = d.join(name);
            if p.is_file() {
                return Ok(p.to_string_lossy().into_owned());
            }
        }
    }
    Err(qemu_help())
}

pub fn qemu_help() -> String {
    let how = if cfg!(target_os = "macos") {
        "brew install qemu"
    } else if Path::new("/etc/debian_version").exists() {
        "sudo apt install qemu-system-x86"
    } else if Path::new("/etc/fedora-release").exists() {
        "sudo dnf install qemu-system-x86"
    } else if Path::new("/etc/arch-release").exists() {
        "sudo pacman -S qemu-system-x86"
    } else {
        "install QEMU (the qemu-system-x86 package)"
    };
    format!("nakedbox needs QEMU to run its tiny computer. Install it with:\n\n    {how}\n\nthen try again.")
}

/// Hardware speedup if this computer has it, plain emulation otherwise.
pub fn accel() -> (Vec<String>, &'static str) {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
        if fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok() {
            return (s(&["-accel", "kvm", "-cpu", "host"]), "kvm");
        }
    }
    if cfg!(target_os = "macos") && cfg!(target_arch = "x86_64") {
        return (s(&["-accel", "hvf", "-accel", "tcg", "-cpu", "max"]), "hvf");
    }
    (s(&["-accel", "tcg", "-cpu", "max"]), "emulated")
}

fn rundir() -> Result<PathBuf, String> {
    let uid = unsafe { libc::getuid() };
    let base = PathBuf::from(format!("/tmp/nakedbox-{uid}"));
    let _ = fs::create_dir_all(&base);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&base, fs::Permissions::from_mode(0o700));
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let d = base.join(format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    Ok(d)
}

#[allow(dead_code)]
pub struct BoxVm {
    child: Child,
    writer: Mutex<UnixStream>,
    pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>,
    next: AtomicU64,
    alive: Arc<AtomicBool>,
    pub ready: Value,
    pub boot_ms: u64,
    pub accel: &'static str,
    pub rundir: PathBuf,
    pub opts: Opts,
}

fn base_args(o: &Opts, kernel: &Path, initrd: &Path, append: &str) -> Vec<String> {
    let (acc, _) = accel();
    let mut a: Vec<String> = acc;
    for x in [
        "-M", "pc", "-m", &o.mem.to_string(), "-nodefaults", "-no-user-config", "-display", "none", "-vga", "none",
        "-no-reboot", "-kernel", &kernel.to_string_lossy(), "-initrd", &initrd.to_string_lossy(), "-append", append,
        "-device", "virtio-rng-pci",
    ] {
        a.push(x.to_string());
    }
    a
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

fn append_line(o: &Opts, mode: &str) -> String {
    let mut s = format!("console=ttyS0 quiet loglevel=3 panic=-1 tsc=reliable nb.mode={mode}");
    if o.net {
        s.push_str(" nb.net=proxy");
    }
    if o.root {
        s.push_str(" nb.root=1");
    }
    s
}

/// Open a box with its console on this terminal (a root shell for you).
pub fn interactive(o: &Opts) -> Result<i32, String> {
    let (k, i) = image::ensure()?;
    let qemu = find_qemu(o)?;
    let rd = rundir()?;
    write_policy(o, &rd)?;
    let mut args = base_args(o, &k, &i, &append_line(o, "shell"));
    args.extend(["-chardev".into(), "stdio,id=con,signal=off".into(), "-serial".into(), "chardev:con".into()]);
    args.extend(net_args(o, &rd));
    args.extend(["-monitor".into(), format!("unix:{},server=on,wait=off", rd.join("mon.sock").display())]);
    let st = Command::new(&qemu).args(&args).status().map_err(|e| format!("could not start {qemu}: {e}"))?;
    let _ = fs::remove_dir_all(&rd);
    Ok(st.code().unwrap_or(0))
}

impl BoxVm {
    pub fn boot(o: &Opts) -> Result<BoxVm, String> {
        let t0 = Instant::now();
        let (k, i) = image::ensure()?;
        let qemu = find_qemu(o)?;
        let rd = rundir()?;
        write_policy(o, &rd)?;
        let sock = rd.join("agent.sock");
        let mut args = base_args(o, &k, &i, &append_line(o, "agent"));
        args.extend([
            "-serial".into(),
            format!("file:{}", rd.join("console.log").display()),
            "-chardev".into(),
            format!("socket,id=agent,path={},server=on,wait=on", sock.display()),
            "-serial".into(),
            "chardev:agent".into(),
        ]);
        args.extend(net_args(o, &rd));
        args.extend(["-monitor".into(), format!("unix:{},server=on,wait=off", rd.join("mon.sock").display())]);
        if o.verbose {
            eprintln!("nakedbox: {qemu} {}", args.join(" "));
        }
        let mut cmd = Command::new(&qemu);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        die_with_parent(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("could not start {qemu}: {e}"))?;
        let mut stream = None;
        for _ in 0..1000 {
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
            let mut err = String::new();
            if let Some(mut e) = child.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            let _ = fs::remove_dir_all(&rd);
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
                    if t0.elapsed() > Duration::from_secs(60) {
                        let _ = child.kill();
                        return Err("the box did not start within 60 seconds".into());
                    }
                    if let Ok(Some(_)) = child.try_wait() {
                        let mut err = String::new();
                        if let Some(mut e) = child.stderr.take() {
                            let _ = e.read_to_string(&mut err);
                        }
                        return Err(format!("the box stopped while starting: {}", err.trim()));
                    }
                }
                Err(_) => return Err("lost the box while starting".into()),
            }
        };
        let (_, accel) = accel();
        Ok(BoxVm {
            child,
            writer: Mutex::new(stream),
            pending,
            next: AtomicU64::new(1),
            alive,
            ready,
            boot_ms: t0.elapsed().as_millis() as u64,
            accel,
            rundir: rd,
            opts: o.clone(),
        })
    }

    pub fn alive(&mut self) -> bool {
        self.alive.load(Ordering::SeqCst) && matches!(self.child.try_wait(), Ok(None))
    }

    /// Send one request to the brain inside the box and wait for its answer.
    pub fn call(&self, mut req: Value, timeout: Duration) -> Result<Value, String> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err("the box has stopped".into());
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
        match rx.recv_timeout(timeout) {
            Ok(v) => {
                if v.get("ok") == Some(&json!(true)) {
                    Ok(v)
                } else {
                    Err(v.get("error").and_then(|e| e.as_str()).unwrap_or("the box said no").to_string())
                }
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                if self.alive.load(Ordering::SeqCst) {
                    Err("no answer from the box in time".into())
                } else {
                    Err("the box has stopped".into())
                }
            }
        }
    }

    /// Run a QEMU monitor command (used to open ports from the box to this computer).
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

    #[allow(dead_code)]
    pub fn console_tail(&self, n: usize) -> String {
        let s = fs::read_to_string(self.rundir.join("console.log")).unwrap_or_default();
        let lines: Vec<&str> = s.lines().collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    }

    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.rundir);
    }
}

impl Drop for BoxVm {
    fn drop(&mut self) {
        self.stop();
    }
}
