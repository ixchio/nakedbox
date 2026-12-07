//! nakedbox: a tiny computer for AI agents.

mod flight;
mod image;
mod mcp;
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

fn help() {
    print!(
        "nakedbox {VERSION}: a tiny computer for AI agents.

A whole Linux box in one file: boots in about a second, has a shell, 270 tools
and nakedeye (a browser that strips hidden prompt-injection text). Agents get
undo for every step, checkpoints and rewind, and a flight recorder on YOUR
computer. The box can reach the internet but never your computer or your home
network.

USAGE
  nakedbox                 open a box and get its shell (type exit to leave)
  nakedbox run '<cmd>'     start a box, run one command as the agent, print it
  nakedbox mcp             MCP server: give Claude Code, Cursor, Codex... a box
  nakedbox replay [FILE]   show what an agent did (latest recording if no FILE)
  nakedbox flights         list recordings
  nakedbox doctor          check this computer can run boxes

OPTIONS
  --no-net                 no network at all
  --allow HOST[:PORT]      let the box reach this blocked host (e.g. localhost:3000)
  --mem MB                 memory for the box (default 256)
  --root                   let the agent run commands as root inside the box
  --share DIR              folder for copy_in/copy_out (default: where you start it)

HOOK IT UP
  claude mcp add nakedbox -- nakedbox mcp
  (Cursor, Windsurf, Codex...: command \"nakedbox\", args [\"mcp\"])

Needs QEMU (sudo apt install qemu-system-x86, or brew install qemu).
"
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
                if cfg!(target_os = "linux") {
                    "emulated CPU (still about 1 s to boot). For more speed: sudo usermod -aG kvm $USER, then log in again".to_string()
                } else {
                    "emulated CPU (still about 1 s to boot)".to_string()
                },
        }
    );
    print!("  test boot: ");
    match BoxVm::boot(o) {
        Ok(mut b) => {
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
            if web_ok {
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
    let mut b = match BoxVm::boot(o) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("nakedbox: {e}");
            return 125;
        }
    };
    let r = b.call(json!({"op":"run","cmd":cmd,"timeout":timeout}), Duration::from_secs_f64(timeout + 30.0));
    let code = match r {
        Ok(v) => {
            print!("{}", v["stdout"].as_str().unwrap_or(""));
            eprint!("{}", v["stderr"].as_str().unwrap_or(""));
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("__proxy") {
        proxy::conn(args.get(1).map(|s| s.as_str()).unwrap_or("/tmp"));
        return;
    }
    let mut o = Opts::default();
    let mut pos: Vec<String> = vec![];
    let mut timeout = 600.0;
    let mut show_time = false;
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
            "--mem" => o.mem = val().parse().unwrap_or(256).clamp(64, 4096),
            "--root" => o.root = true,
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
    let code = match pos.first().map(|s| s.as_str()) {
        None | Some("shell") => match vm::interactive(&o) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("nakedbox: {e}");
                1
            }
        },
        Some("run") => {
            let cmd = pos[1..].join(" ");
            if cmd.trim().is_empty() {
                eprintln!("usage: nakedbox run '<command>'");
                2
            } else {
                run_once(&o, &cmd, timeout, show_time)
            }
        }
        Some("mcp") => mcp::serve(o),
        Some("replay") => flight::replay(pos.get(1).map(|s| s.as_str())),
        Some("flights") => flight::list(),
        Some("doctor") => doctor(&o),
        Some(other) => {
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
        assert!(std::fs::metadata(k).unwrap().len() > 500_000);
        let cpio = std::fs::read(i).unwrap();
        assert!(cpio.starts_with(b"070701"), "initramfs is a newc cpio archive");
    }
}
