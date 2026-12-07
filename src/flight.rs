//! The flight recorder: every step an agent takes in a box, written on YOUR
//! computer, outside the box, where the agent cannot edit or erase it.

use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn dir() -> PathBuf {
    if let Some(d) = std::env::var_os("NAKEDBOX_HOME") {
        return PathBuf::from(d).join("flights");
    }
    crate::image::home().join(".nakedbox").join("flights")
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

#[allow(deprecated)] // libc::time_t on musl
pub fn local(t: f64, fmt: &str) -> String {
    let secs = t as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    let mut buf = [0u8; 64];
    let f = std::ffi::CString::new(fmt).unwrap();
    let n = unsafe { libc::strftime(buf.as_mut_ptr() as *mut libc::c_char, buf.len(), f.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

pub struct Flight {
    file: Option<File>,
    pub path: PathBuf,
}

/// Reads the door's log of a box's network requests, a little at a time.
#[derive(Default)]
pub struct NetTail {
    off: u64,
}

impl NetTail {
    /// Requests the box made through its door since the last call.
    pub fn take(&mut self, rundir: &Path) -> Vec<Value> {
        let p = rundir.join("net.jsonl");
        let Ok(mut f) = File::open(&p) else { return vec![] };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.off {
            self.off = 0;
        }
        if f.seek(SeekFrom::Start(self.off)).is_err() {
            return vec![];
        }
        let mut s = String::new();
        let _ = f.read_to_string(&mut s);
        let mut used = 0;
        let mut out = vec![];
        for line in s.split_inclusive('\n') {
            if !line.ends_with('\n') {
                break;
            }
            used += line.len();
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                out.push(v);
            }
        }
        self.off += used as u64;
        out
    }

    pub fn reset(&mut self) {
        self.off = 0;
    }
}

impl Flight {
    pub fn new(meta: Value) -> Flight {
        let d = dir();
        let _ = fs::create_dir_all(&d);
        let tag = match meta["box"].as_str() {
            Some(b) => format!("{b}-{}", std::process::id()),
            None => std::process::id().to_string(),
        };
        let path = d.join(format!("{}-{tag}.jsonl", local(now(), "%Y%m%d-%H%M%S")));
        let mut file = OpenOptions::new().create(true).append(true).open(&path).ok();
        if let Some(f) = file.as_mut() {
            let mut m = meta;
            m["flight"] = json!("nakedbox");
            m["t"] = json!(now());
            let _ = writeln!(f, "{m}");
        }
        Flight { file, path }
    }

    pub fn record(&mut self, mut v: Value) {
        v["t"] = json!(now());
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{v}");
            let _ = f.flush();
        }
    }
}

pub fn net_line(v: &Value) -> String {
    let host = v["host"].as_str().unwrap_or("?");
    let port = v["port"].as_u64().unwrap_or(0);
    let what = if v["url"].as_str().map(|u| !u.is_empty()).unwrap_or(false) { v["url"].as_str().unwrap_or("").to_string() } else { format!("{host}:{port}") };
    if v["allowed"] == json!(true) {
        format!("{what} ({} B out, {} B in)", v["up"].as_u64().unwrap_or(0), v["down"].as_u64().unwrap_or(0))
    } else {
        format!("BLOCKED {what}: {}", v["reason"].as_str().unwrap_or(""))
    }
}

fn color() -> bool {
    std::env::var_os("NO_COLOR").is_none() && unsafe { libc::isatty(1) } == 1
}

fn paint(c: &str, s: &str) -> String {
    if color() {
        format!("\x1b[{c}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

fn short(s: &str, n: usize) -> String {
    let one: String = s.replace('\n', " ⏎ ");
    if one.chars().count() > n {
        format!("{}…", one.chars().take(n - 1).collect::<String>())
    } else {
        one
    }
}

pub fn list() -> i32 {
    let d = dir();
    let mut v: Vec<PathBuf> = fs::read_dir(&d).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false)).collect()).unwrap_or_default();
    v.sort();
    if v.is_empty() {
        println!("No recordings yet. They appear in {} when an agent uses a box.", d.display());
        return 0;
    }
    for p in v.iter().rev().take(30) {
        let s = fs::read_to_string(p).unwrap_or_default();
        let steps = s.lines().count().saturating_sub(1);
        println!("{}  {} step{}", p.display(), steps, if steps == 1 { "" } else { "s" });
    }
    println!("\nShow one with: nakedbox replay <file>   (no file = the latest)");
    0
}

pub fn replay(path: Option<&str>) -> i32 {
    let p = match path {
        Some(p) => PathBuf::from(p),
        None => {
            let mut v: Vec<PathBuf> = fs::read_dir(dir()).map(|r| r.flatten().map(|e| e.path()).filter(|p| p.extension().map(|x| x == "jsonl").unwrap_or(false)).collect()).unwrap_or_default();
            v.sort();
            match v.pop() {
                Some(p) => p,
                None => {
                    println!("No recordings yet.");
                    return 1;
                }
            }
        }
    };
    let Ok(s) = fs::read_to_string(&p) else {
        eprintln!("cannot read {}", p.display());
        return 1;
    };
    let mut n = 0;
    for line in s.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let t = v["t"].as_f64().unwrap_or(0.0);
        if v.get("flight").is_some() {
            println!(
                "{}  {}",
                paint("1;35", "nakedbox flight recorder"),
                paint("2", &format!("{}  ·  {}", local(t, "%Y-%m-%d %H:%M:%S"), p.display()))
            );
            if let Some(b) = v["box"].as_str() {
                println!("  box: {b}");
            }
            if let Some(c) = v["client"].as_str() {
                println!("  agent: {c}");
            }
            println!();
            continue;
        }
        n += 1;
        let tool = v["tool"].as_str().unwrap_or("?");
        let ok = v["ok"] != json!(false);
        let ms = v["ms"].as_u64().unwrap_or(0);
        let what = v["what"].as_str().unwrap_or("");
        let res = v["result"].as_str().unwrap_or("");
        let mark = if ok { paint("32", "✓") } else { paint("31", "✗") };
        let who = v["who"].as_str().map(|w| format!("  [{w}]")).unwrap_or_default();
        println!(
            "{} {:>3}  {}  {:<12} {}  {}{}",
            mark,
            n,
            paint("2", &local(t, "%H:%M:%S")),
            paint("1", tool),
            short(what, 70),
            paint("2", &format!("{ms} ms")),
            paint("2", &who)
        );
        if !res.is_empty() {
            println!("        {}", paint("36", &short(res, 100)));
        }
        if let Some(c) = v["files"].as_str() {
            if !c.is_empty() && c != "no file changes" {
                println!("        {}", paint("33", &format!("files: {c}")));
            }
        }
        if let Some(a) = v["net"].as_array() {
            for x in a.iter().take(8) {
                let l = net_line(x);
                let c = if l.starts_with("BLOCKED") { "31" } else { "34" };
                println!("        {}", paint(c, &format!("net: {}", short(&l, 100))));
            }
            if a.len() > 8 {
                println!("        net: … {} more", a.len() - 8);
            }
        }
    }
    if n == 0 {
        println!("(no steps recorded)");
    }
    0
}
