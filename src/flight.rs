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

/// The most network requests one step of an agent puts into its recording.
pub const NET_PER_STEP: usize = 200;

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
        let mut raw = Vec::new();
        let _ = f.read_to_end(&mut raw);
        let s = String::from_utf8_lossy(&raw);
        let mut used = 0;
        let mut out = vec![];
        let mut more = 0u64;
        for line in s.split_inclusive('\n') {
            if !line.ends_with('\n') {
                break;
            }
            used += line.len();
            if out.len() >= NET_PER_STEP {
                more += 1;
            } else if let Ok(v) = serde_json::from_str::<Value>(line) {
                out.push(v);
            }
        }
        // the box decides how many requests it makes: a flood is counted, not kept
        if more > 0 {
            out.push(json!({"more": more, "allowed": true}));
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
        let _ = crate::image::private_dir(&d);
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
    if let Some(n) = v["more"].as_u64() {
        return format!("and {n} more requests (too many to keep; the door's own log has the latest)");
    }
    let host = v["host"].as_str().unwrap_or("?");
    let port = v["port"].as_u64().unwrap_or(0);
    let what = if v["url"].as_str().map(|u| !u.is_empty()).unwrap_or(false) { v["url"].as_str().unwrap_or("").to_string() } else { format!("{host}:{port}") };
    if v["allowed"] == json!(true) {
        format!("{what} ({} B out, {} B in)", v["up"].as_u64().unwrap_or(0), v["down"].as_u64().unwrap_or(0))
    } else {
        format!("BLOCKED {what}: {}", v["reason"].as_str().unwrap_or(""))
    }
}

/// Text that came out of a box, safe to show in a terminal. Control characters (they can move
/// the cursor, hide a line, retitle the window or worse) and the ones that reorder text are
/// replaced with a visible mark.
pub fn plain(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => '\u{fffd}',
            c if c.is_control() => '\u{fffd}',
            c => c,
        })
        .collect()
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
    let one: String = plain(s).replace('\n', " ⏎ ");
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
                println!("  box: {}", short(b, 60));
            }
            if let Some(c) = v["client"].as_str() {
                println!("  agent: {}", short(c, 60));
            }
            println!();
            continue;
        }
        n += 1;
        let tool = short(v["tool"].as_str().unwrap_or("?"), 20);
        let ok = v["ok"] != json!(false);
        let ms = v["ms"].as_u64().unwrap_or(0);
        let what = v["what"].as_str().unwrap_or("");
        let res = v["result"].as_str().unwrap_or("");
        let mark = if ok { paint("32", "✓") } else { paint("31", "✗") };
        let who = v["who"].as_str().map(|w| format!("  [{}]", short(w, 60))).unwrap_or_default();
        println!(
            "{} {:>3}  {}  {:<12} {}  {}{}",
            mark,
            n,
            paint("2", &local(t, "%H:%M:%S")),
            paint("1", &tool),
            short(what, 70),
            paint("2", &format!("{ms} ms")),
            paint("2", &who)
        );
        if !res.is_empty() {
            println!("        {}", paint("36", &short(res, 100)));
        }
        if let Some(c) = v["files"].as_str() {
            if !c.is_empty() && c != "no file changes" {
                println!("        {}", paint("33", &format!("files: {}", short(c, 400))));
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

#[cfg(test)]
mod tests {
    #[test]
    fn text_from_a_box_cannot_drive_the_terminal() {
        let evil = "ok\u{1b}]0;pwned\u{7}\u{1b}[2J\u{1b}[1A\rfake\u{9b}31m \u{202e}txt.exe\u{202c} fin\u{7f}";
        let got = super::plain(evil);
        assert!(got.chars().all(|c| !c.is_control()), "{got:?}");
        assert!(!got.contains('\u{202e}'));
        assert!(got.starts_with("ok") && got.contains("fake") && got.contains("fin"));
        assert_eq!(super::plain("plain text, ünïcode, 日本語\n\ttab"), "plain text, ünïcode, 日本語\n\ttab");
    }
}
