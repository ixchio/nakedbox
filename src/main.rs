//! nakedbox: a tiny computer for AI agents.

mod bench;
mod flatten;
mod fleet;
mod flight;
mod http;
mod image;
mod images;
mod jail;
mod mcp;
#[path = "../guest/src/mux.rs"]
mod mux;
mod oci;
mod panel;
mod proxy;
mod vm;

use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;
use vm::{BoxVm, Opts};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64(d: &[u8]) -> String {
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

pub fn unb64(s: &str) -> Result<Vec<u8>, String> {
    let mut map = [255u8; 256];
    for (i, &c) in B64.iter().enumerate() {
        map[c as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0);
    for &c in s.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = map[c as usize];
        if v == 255 {
            return Err("bad base64 from the box".into());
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

/// `nakedbox ls | head` closes our output early. Leave quietly then, instead of with a crash report.
fn quiet_when_output_closes() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let p = info.payload();
        let msg = p.downcast_ref::<String>().map(String::as_str).or_else(|| p.downcast_ref::<&str>().copied()).unwrap_or("");
        if msg.starts_with("failed printing to stdout") {
            std::process::exit(141);
        }
        default(info);
    }));
}

/// Print what a command in a box wrote. A reader that has gone away (… | head) is not an error.
pub fn emit(out: &str, err: &str) {
    use std::io::Write;
    let mut o = std::io::stdout();
    let _ = o.write_all(out.as_bytes()).and_then(|_| o.flush());
    let _ = std::io::stderr().write_all(err.as_bytes());
}

fn help() {
    print!(
        "nakedbox {VERSION}: tiny computers for AI agents.

Each box is a whole 64-bit Linux computer that boots in about a second. Plain
boxes have a shell, 270 tools and nakedeye (a browser that strips hidden
prompt-injection text). Image boxes run any Docker image (python, node,
ubuntu ...) without Docker: pip, npm, uv and apt just work. Agents get undo for
every step, checkpoints and rewind, and a flight recorder on YOUR computer. A
box can reach the internet but never your computer, your home network or the
other boxes.

ONE BOX, RIGHT NOW
  nakedbox                 open a throwaway box and get its shell (exit leaves)
  nakedbox --image python:3.12          the same, inside the python:3.12 image
  nakedbox < setup.sh      run the commands piped in as one script, as root
  nakedbox run '<cmd>'     start a throwaway box, run one command, print it
  nakedbox run --image node:22 'npm i left-pad && node -e ...'
  nakedbox mcp             MCP server: give Claude Code, Cursor, Codex... a box
  nakedbox mcp --image python:3.12      ... a box with Python, pip, git and gcc

IMAGES (pulled once, then shared read-only by every box made from them)
  nakedbox pull IMAGE...   get or update an image (Docker Hub, ghcr.io, quay.io ...)
  nakedbox images          the images here and the boxes made from each
  nakedbox rmi IMAGE...    remove images

YOUR OWN BOXES (they keep running in the background and keep their files)
  nakedbox new [NAME]      make a box and start it
      --cpus N --mem SIZE --disk SIZE   e.g. --cpus 2 --mem 1G --disk 20G
      --image IMAGE        work inside an image (python:3.12, node:22 ...)
      --count N            make N boxes at once (NAME-1, NAME-2, ...)
  nakedbox ls              every box: what it is doing and what it uses
  nakedbox panel           live control panel in your browser
  nakedbox sh NAME         your shell inside a box (Ctrl-] leaves it running)
  nakedbox run --box NAME '<cmd>'
  nakedbox mcp --box NAME  give an agent this box
  nakedbox expose NAME PORT  open a port of the box on this computer
  nakedbox pause|resume|stop|start|restart NAME... (or --all)
  nakedbox set NAME --cpus N --mem SIZE   new sizes from the next start
  nakedbox rm NAME...      delete boxes and their disks (or --all)
  nakedbox bench           how many boxes this computer really runs at once

ALSO
  nakedbox replay [FILE]   show what an agent did (latest recording if no FILE)
  nakedbox flights         list recordings
  nakedbox doctor          check this computer can run boxes

OPTIONS
  --image IMAGE            a Docker image to work in, pulled on first use
  --cpus N                 CPUs for the box (1 to 32; default 1, 2 with an image)
  --mem SIZE               memory (64M to 64G; default 256M, 1G with an image)
  --disk SIZE              its own disk, sparse (default: in memory for plain
                           throwaway boxes, 16G with an image, 2G for boxes you make)
  --no-net                 no network at all
  --only SITE[,SITE...]    the box reaches these sites and nothing else
                           (pypi.org, *.pythonhosted.org, example.com:443)
  --allow HOST[:PORT]      let the box reach this blocked host (e.g. localhost:3000)
  --root                   let the agent run commands as root (image boxes: the
                           image's own user, root unless the image says otherwise)
  --share DIR              folder for copy_in/copy_out (default: where you start it)

HOOK IT UP
  claude mcp add nakedbox -- nakedbox mcp --image python:3.12
  (Cursor, Windsurf, Codex...: command \"nakedbox\", args [\"mcp\", \"--image\", \"python:3.12\"])

Needs QEMU (sudo apt install {}, or brew install qemu).
",
        if cfg!(target_arch = "x86_64") { "qemu-system-x86" } else { "qemu-system-arm" }
    );
}

fn doctor(o: &Opts) -> i32 {
    println!("nakedbox {VERSION}");
    match vm::find_qemu(o) {
        Ok(q) => {
            let v = std::process::Command::new(&q).arg("--version").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").to_string()).unwrap_or_default();
            println!("  QEMU: {q} ({v})");
        }
        Err(e) => {
            println!("  QEMU: missing\n\n{e}");
            return 1;
        }
    }
    let (_, acc) = vm::accel();
    println!(
        "  speed: {}",
        match acc {
            "kvm" => "hardware speedup (KVM)".to_string(),
            "hvf" => "hardware speedup (Hypervisor.framework)".to_string(),
            _ =>
                if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") && std::path::Path::new("/dev/kvm").exists() {
                    "emulated CPU (still about 1 s to boot). For more speed: sudo usermod -aG kvm $USER, then log in again".to_string()
                } else if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
                    "emulated CPU (still about 1 s to boot); this computer has no hardware speedup to offer (no /dev/kvm)".to_string()
                } else {
                    "emulated CPU (still about 1 s to boot)".to_string()
                },
        }
    );
    let (wall_ok, wall) = jail::report(o.verbose);
    println!("  second wall: {wall}");
    print!("  test boot: ");
    match BoxVm::boot(o) {
        Ok(b) => {
            let r = b.call(json!({"op":"run","cmd":"uname -sr; echo hello from the box"}), Duration::from_secs(30));
            println!("ok in {} ms", b.boot_ms);
            if let Ok(v) = r {
                print!("  {}", v["stdout"].as_str().unwrap_or("").replace('\n', "\n  "));
            }
            let mut web_ok = true;
            if o.net {
                let r = b.call(json!({"op":"web","tool":"open","args":{"url":"https://example.com"}}), Duration::from_secs(60));
                let why = match r {
                    Ok(v) if v["is_error"] != json!(true) => String::new(),
                    Ok(v) => v["text"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string(),
                    Err(e) => e,
                };
                web_ok = why.is_empty();
                if web_ok {
                    println!("\n  browser: reached example.com through the nakedbox door");
                } else {
                    println!("\n  browser: could not reach example.com: {why}");
                }
            }
            b.stop();
            if !wall_ok {
                println!("\nThe box works, but the second wall around QEMU is not complete here (see above).");
                println!("Hook it up with:  claude mcp add nakedbox -- nakedbox mcp");
            } else if web_ok {
                println!("\nAll good. Hook it up with:  claude mcp add nakedbox -- nakedbox mcp");
            } else {
                println!("\nThe box works, but it could not reach the web from here (no internet, or a proxy or firewall in the way).");
                println!("Hook it up with:  claude mcp add nakedbox -- nakedbox mcp");
            }
            0
        }
        Err(e) => {
            println!("failed\n  {e}");
            1
        }
    }
}

fn run_once(o: &Opts, cmd: &str, timeout: f64, show_time: bool) -> i32 {
    let b = match BoxVm::boot(o) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("nakedbox: {e}");
            return 125;
        }
    };
    let r = b.call(json!({"op":"run","cmd":cmd,"timeout":timeout,"root":o.root}), Duration::from_secs_f64(timeout + 30.0));
    let code = match r {
        Ok(v) => {
            emit(v["stdout"].as_str().unwrap_or(""), v["stderr"].as_str().unwrap_or(""));
            if show_time {
                eprintln!("[nakedbox] boot {} ms ({}), command {} ms", b.boot_ms, b.accel, v["ms"]);
            }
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
    };
    b.stop();
    code
}

fn size_arg(flag: &str, v: &str) -> u64 {
    vm::parse_mb(v).unwrap_or_else(|| {
        eprintln!("nakedbox: {flag} {v}: give a size like 512M, 2G or 1T");
        std::process::exit(2)
    })
}

/// Every connection of a box is a few open files here, and systems start a program with room
/// for 256 (macOS) or 1024 (Linux) of them unless it asks for more.
fn room_for_files() {
    unsafe {
        let mut l: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 {
            let want = l.rlim_max.min(10240);
            if l.rlim_cur < want {
                l.rlim_cur = want;
                libc::setrlimit(libc::RLIMIT_NOFILE, &l);
            }
        }
    }
}

fn main() {
    room_for_files();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("__jailprobe") => std::process::exit(jail::probe_main(&args[1..])),
        Some("__box") => std::process::exit(fleet::owner_main(args.get(1).map(|s| s.as_str()).unwrap_or(""))),
        _ => {}
    }
    quiet_when_output_closes();
    let mut o = Opts::default();
    let mut pos: Vec<String> = vec![];
    let mut timeout = 600.0;
    let mut show_time = false;
    let mut count = 1u32;
    let mut on_box: Option<String> = None;
    let mut no_start = false;
    let mut all = false;
    let mut port: Option<u16> = None;
    let mut max = 50u32;
    let mut open = true;
    let mut as_json = false;
    let mut force = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let mut val = || {
            i += 1;
            args.get(i).cloned().unwrap_or_else(|| {
                eprintln!("nakedbox: {a} needs a value");
                std::process::exit(2)
            })
        };
        match a.as_str() {
            "--no-net" | "--offline" => o.net = false,
            "--allow" => o.allow.push(val()),
            "--only" => {
                for site in val().split(',').filter(|x| !x.trim().is_empty()) {
                    match vm::site_entry(site) {
                        Ok(x) => o.only.push(x),
                        Err(e) => {
                            eprintln!("nakedbox: --only {site}: {e}");
                            std::process::exit(2)
                        }
                    }
                }
            }
            "--mem" | "--memory" | "--ram" => {
                o.mem = size_arg(a, &val()).min(u32::MAX as u64) as u32;
                o.mem_set = true;
            }
            "--cpus" | "--cpu" => {
                let v = val();
                o.cpus = v.parse().unwrap_or_else(|_| {
                    eprintln!("nakedbox: --cpus {v}: give a number like 2");
                    std::process::exit(2)
                });
                o.cpus_set = true;
            }
            "--disk" => {
                let v = val();
                o.disk_mb = if matches!(v.as_str(), "0" | "none" | "memory") { 0 } else { size_arg(a, &v) };
                o.disk_set = true;
            }
            "--count" | "-n" => {
                let v = val();
                count = v.parse().unwrap_or_else(|_| {
                    eprintln!("nakedbox: --count {v}: give a number like 10");
                    std::process::exit(2)
                });
            }
            "--box" => on_box = Some(val()),
            "--no-start" => no_start = true,
            "--all" | "-a" => all = true,
            "--port" => port = val().parse().ok(),
            "--max" => max = val().parse().unwrap_or(50).clamp(1, 500),
            "--no-open" => open = false,
            "--json" => as_json = true,
            "--root" => o.root = true,
            "--image" | "-i" => o.image = Some(val()),
            "--force" | "-f" => force = true,
            "--quiet" | "-q" => o.progress = false,
            "--share" => o.share = PathBuf::from(val()),
            "--qemu" => o.qemu = Some(val()),
            "--timeout" => timeout = val().parse().unwrap_or(600.0),
            "--time" => show_time = true,
            "-v" | "--verbose" => o.verbose = true,
            "-h" | "--help" | "help" if pos.is_empty() => {
                help();
                return;
            }
            "-V" | "--version" | "version" if pos.is_empty() => {
                println!("nakedbox {VERSION}");
                return;
            }
            _ => pos.push(a.clone()),
        }
        i += 1;
    }
    let cmd = pos.first().cloned().unwrap_or_default();
    let rest: Vec<String> = pos.iter().skip(1).cloned().collect();
    if let Some(img) = &o.image {
        if let Err(e) = oci::Ref::parse(img) {
            eprintln!("nakedbox: {e}");
            std::process::exit(2);
        }
        if on_box.is_some() {
            eprintln!("nakedbox: --image is for new boxes; box {} already has its own", on_box.as_deref().unwrap_or(""));
            std::process::exit(2);
        }
    }
    // an image box gets more room unless sizes were given
    o.image_defaults();
    // sizes for a box made right now (a named box checks them when it is made)
    if matches!(cmd.as_str(), "" | "shell" | "run" | "mcp" | "doctor" | "bench") && on_box.is_none() {
        if let Err(e) = fleet::check_sizes(o.cpus, o.mem, o.disk_mb) {
            eprintln!("nakedbox: {e}");
            std::process::exit(2);
        }
    }
    // a command that holds a running box must tidy it away on its way out, whatever happens
    if matches!(cmd.as_str(), "" | "shell" | "run" | "mcp" | "bench" | "doctor" | "panel" | "ui" | "sh" | "attach" | "console") {
        drop(std::panic::take_hook());
    }
    let code = match cmd.as_str() {
        // commands piped in (echo 'pip install six' | nakedbox --image python:3.12) run as one
        // script in a fresh box, as root like the shell: a console would drop what arrives
        // before the box is up
        "" | "shell" if unsafe { libc::isatty(0) } == 0 => {
            let mut script = String::new();
            match std::io::Read::read_to_string(&mut std::io::stdin(), &mut script) {
                Err(e) => {
                    eprintln!("nakedbox: could not read the commands piped in: {e}");
                    2
                }
                Ok(_) if script.trim().is_empty() => {
                    eprintln!("nakedbox: nothing to run (pipe commands in, or start it in a terminal for a shell)");
                    2
                }
                Ok(_) => run_once(&Opts { root: true, ..o.clone() }, &script, timeout, show_time),
            }
        }
        "" | "shell" => match vm::interactive(&o) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("nakedbox: {e}");
                1
            }
        },
        "run" => {
            let c = rest.join(" ");
            if c.trim().is_empty() {
                eprintln!("usage: nakedbox run '<command>'   or   nakedbox run --box NAME '<command>'");
                2
            } else if let Some(b) = &on_box {
                fleet::cmd_run_in(b, &c, timeout, o.root)
            } else {
                run_once(&o, &c, timeout, show_time)
            }
        }
        "mcp" => mcp::serve(o, on_box),
        "new" | "create" => {
            if rest.len() > 1 {
                eprintln!("nakedbox: give one name (with --count N for several boxes)");
                2
            } else {
                fleet::cmd_new(&o, &fleet::NewArgs { name: rest.first().cloned(), count, start: !no_start })
            }
        }
        "ls" | "list" | "ps" => fleet::ls(as_json),
        "start" | "up" => fleet::cmd_start(&rest, all),
        "stop" | "down" => fleet::cmd_stop(&rest, all),
        "restart" => fleet::cmd_restart(&rest, all),
        "rm" | "delete" | "remove" => fleet::cmd_rm(&rest, all),
        "pause" => fleet::cmd_pause(&rest, all, true),
        "resume" | "unpause" => fleet::cmd_pause(&rest, all, false),
        "set" | "resize" => fleet::cmd_set(&rest, &o),
        "sh" | "attach" | "console" => match rest.first() {
            Some(n) => fleet::attach(n),
            None => {
                eprintln!("usage: nakedbox sh NAME");
                2
            }
        },
        "expose" | "port" => fleet::cmd_expose(&rest),
        "panel" | "ui" => panel::serve(port, open),
        "bench" => bench::run(&o, max, as_json),
        "replay" => flight::replay(rest.first().map(|s| s.as_str())),
        "flights" => flight::list(),
        "doctor" => doctor(&o),
        "images" => images::cmd_images(as_json),
        "pull" => images::cmd_pull(&rest, &o),
        "rmi" => images::cmd_rmi(&rest, force),
        other => {
            eprintln!("nakedbox: unknown command {other}. Try nakedbox --help");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_round_trip() {
        for len in 0..40 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(super::unb64(&super::b64(&data)).unwrap(), data);
        }
    }

    #[test]
    fn built_in_box_unpacks() {
        let (k, i) = super::image::ensure().unwrap();
        assert!(std::fs::metadata(k).unwrap().len() > 1_000_000);
        let cpio = std::fs::read(i).unwrap();
        assert!(cpio.starts_with(b"070701"), "initramfs is a newc cpio archive");
    }
}
