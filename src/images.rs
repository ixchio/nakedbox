//! Images on this computer. Each image (python:3.12, node:22, ubuntu ...) is pulled once and
//! made into one read-only disk that every box made from it starts from; each box keeps only
//! its own changes, on its own disk.

use crate::flatten::{self, Packing};
use crate::http::Asked;
use crate::oci::{self, Ref};
use crate::vm::{self, Opts};
use serde_json::{json, Value};
use std::fs;
use std::io::{IsTerminal, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// An image, ready to start boxes from.
#[derive(Clone, Debug)]
pub struct Base {
    /// the name it was pulled by, short (python:3.12)
    pub name: String,
    pub digest: String,
    /// the shared read-only disk
    pub disk: PathBuf,
    pub meta: Value,
}

pub fn images_dir() -> PathBuf {
    crate::fleet::home_dir().join("images")
}

fn digest_dir(digest: &str) -> PathBuf {
    images_dir().join(digest.replace(':', "-"))
}

fn refs_path() -> PathBuf {
    images_dir().join("refs.json")
}

fn read_refs() -> serde_json::Map<String, Value> {
    fs::read_to_string(refs_path()).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn write_refs(m: &serde_json::Map<String, Value>) -> Result<(), String> {
    let p = refs_path();
    let tmp = p.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, serde_json::to_string_pretty(&Value::Object(m.clone())).unwrap_or_default()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

/// The image with this digest, if it is here and complete.
pub fn load(digest: &str) -> Option<Base> {
    let d = digest_dir(digest);
    let meta: Value = serde_json::from_str(&fs::read_to_string(d.join("meta.json")).ok()?).ok()?;
    let disk = d.join("base.img");
    disk.is_file().then(|| Base { name: meta["name"].as_str().unwrap_or("").to_string(), digest: digest.to_string(), disk, meta })
}

/// The image a name points to here (without asking any registry).
pub fn local(r: &Ref) -> Option<Base> {
    if let Some(d) = &r.digest {
        return load(d);
    }
    let refs = read_refs();
    let d = refs.get(&r.full())?["digest"].as_str()?.to_string();
    let mut b = load(&d)?;
    b.name = r.short();
    Some(b)
}

/// The image for a box: a named box's exact one, or the one its name points to (pulled on
/// first use).
pub fn base_for(o: &Opts) -> Result<Base, String> {
    let name = o.image.clone().unwrap_or_default();
    if let Some(d) = &o.image_digest {
        if let Some(b) = load(d) {
            return Ok(b);
        }
        // removed since: the very same image again
        let mut r = Ref::parse(&name)?;
        r.digest = Some(d.clone());
        return pull(&r, o);
    }
    let r = Ref::parse(&name)?;
    match local(&r) {
        Some(b) => Ok(b),
        None => pull(&r, o),
    }
}

/// One pull of one name at a time (another nakedbox may be pulling it right now).
struct PullLock(#[allow(dead_code)] fs::File);

fn pull_lock(r: &Ref) -> Result<PullLock, String> {
    let mut h: u32 = 2166136261;
    for b in r.full().bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    let p = images_dir().join(format!(".lock-{h:08x}"));
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
    Ok(PullLock(f))
}

// ------------------------------------------------------------------ telling you how it goes

struct Say {
    on: bool,
    tty: bool,
    last: std::cell::Cell<Option<Instant>>,
}

impl Say {
    fn new(on: bool) -> Say {
        Say { on, tty: std::io::stderr().is_terminal(), last: std::cell::Cell::new(None) }
    }

    fn line(&self, s: &str) {
        if self.on {
            if self.tty {
                eprint!("\r\x1b[K");
            }
            eprintln!("{s}");
        }
    }

    /// A line that keeps changing (on a terminal; every few seconds otherwise).
    fn status(&self, s: &str) {
        if !self.on {
            return;
        }
        if self.tty {
            eprint!("\r\x1b[K{s}");
            let _ = std::io::stderr().flush();
        } else if self.last.get().map(|t| t.elapsed() > Duration::from_secs(5)).unwrap_or(true) {
            eprintln!("{s}");
            self.last.set(Some(Instant::now()));
        }
    }
}

fn mb(b: u64) -> String {
    let m = b as f64 / 1048576.0;
    if m >= 1024.0 {
        format!("{:.1} GB", m / 1024.0)
    } else if m >= 10.0 {
        format!("{m:.0} MB")
    } else {
        format!("{m:.1} MB")
    }
}

// ------------------------------------------------------------------ pulling

/// Pulling an image leaves at least this much of your disk free.
const KEEP_FREE_MB: f64 = 512.0;

/// Pull an image and make its shared disk (or find it already made).
pub fn pull(r: &Ref, o: &Opts) -> Result<Base, String> {
    let asked = who_asked(r, o)?;
    // (an error may hold what the registry said, and is shown in your terminal)
    download(r, o, &asked).map_err(|e| crate::flight::plain(&e))
}

/// Whether you asked for an image, or an agent. For an agent the download follows the rules of
/// its box, although this computer does it: or the name of an image would be a way around them,
/// to a server on your network or out of a box that has no internet.
fn who_asked(r: &Ref, o: &Opts) -> Result<Asked, String> {
    let why = match () {
        _ if !o.by_agent => return Ok(Asked::You),
        _ if !o.net => "this box has no internet",
        _ if !o.only.is_empty() => "this box may only reach the sites that the user chose",
        _ => return Ok(Asked::Agent(o.allow.clone())),
    };
    Err(format!("{} is not on this computer yet, and {why}. The user can download it with: nakedbox pull {}", r.short(), r.full()))
}

fn download(r: &Ref, o: &Opts, asked: &Asked) -> Result<Base, String> {
    crate::image::private_dir(&images_dir()).map_err(|e| format!("{}: {e}", images_dir().display()))?;
    let _lock = pull_lock(r)?;
    let say = Say::new(o.progress);
    let t0 = Instant::now();
    say.status(&format!("nakedbox: looking up {} ...", r.short()));
    let (s, m) = oci::resolve_any(r, asked)?;
    if let Some(mut b) = load(&m.digest) {
        set_ref(r, &m.digest)?;
        say.line(&format!("nakedbox: {} is up to date", r.short()));
        b.name = r.short();
        return Ok(b);
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let work = images_dir().join(format!("tmp-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let res = make(r, o, &s, &m, &work, &say, t0);
    let _ = fs::remove_dir_all(&work);
    if res.is_err() {
        let _ = fs::remove_file(digest_dir(&m.digest).join("base.img.part"));
    }
    res
}

fn make(r: &Ref, o: &Opts, s: &Arc<oci::Session>, m: &oci::Manifest, work: &Path, say: &Say, t0: Instant) -> Result<Base, String> {
    let cfg = oci::config(s, m, work)?;
    // the layers, four at a time
    let total: u64 = m.layers.iter().fold(0, |n, l| n.saturating_add(l.size));
    let got = Arc::new(AtomicU64::new(0));
    let mut layers: Vec<(PathBuf, Packing)> = vec![];
    for (i, l) in m.layers.iter().enumerate() {
        layers.push((work.join(format!("layer-{i}")), Packing::of(&l.media_type)?));
    }
    // an image never takes the last of your disk: not its download, and not what it unpacks to
    let free = crate::fleet::host_disk_free_mb();
    let room = free - KEEP_FREE_MB;
    let fits = |what: &str, bytes: u64| {
        // (0: the system would not say)
        if free > 0.0 && bytes as f64 / 1048576.0 > room {
            return Err(format!("{} {what} {}, and your disk has {} free", r.short(), mb(bytes), mb((room.max(0.0) * 1048576.0) as u64)));
        }
        Ok(())
    };
    fits("is a download of", total)?;
    let via = if m.from.contains("mirror.gcr.io") { " (from Google's Docker Hub mirror)" } else { "" };
    say.line(&format!("nakedbox: pulling {} for {}: {} layers, {}{via}", r.short(), crate::image::OCI_ARCH, m.layers.len(), mb(total)));
    let jobs: Vec<(usize, oci::Layer)> = m.layers.iter().cloned().enumerate().collect();
    let jobs = Arc::new(std::sync::Mutex::new(jobs));
    let errs: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(vec![]));
    let mut hs = vec![];
    for _ in 0..4.min(m.layers.len().max(1)) {
        let (jobs, errs, got, s, work) = (jobs.clone(), errs.clone(), got.clone(), s.clone(), work.to_path_buf());
        hs.push(std::thread::spawn(move || loop {
            let Some((i, l)) = jobs.lock().unwrap().pop() else { break };
            if !errs.lock().unwrap().is_empty() {
                break;
            }
            if let Err(e) = oci::blob(&s, &l.digest, l.size, &work.join(format!("layer-{i}")), &got) {
                errs.lock().unwrap().push(e);
            }
        }));
    }
    while hs.iter().any(|h| !h.is_finished()) {
        let g = got.load(Ordering::Relaxed);
        say.status(&format!("  downloading {} of {} ({:.0}%)", mb(g), mb(total), if total > 0 { g as f64 * 100.0 / total as f64 } else { 100.0 }));
        std::thread::sleep(Duration::from_millis(200));
    }
    for h in hs {
        let _ = h.join();
    }
    if let Some(e) = errs.lock().unwrap().first() {
        return Err(e.clone());
    }
    let t_dl = t0.elapsed();
    say.status("  reading the layers ...");
    let tree = flatten::plan(&layers)?;
    let unpacked: u64 = tree.map.values().fold(0, |n, f| n.saturating_add(f.size));
    fits("unpacks to", unpacked.saturating_add(total))?;
    let (disk_mb, ratio, files) = tree.disk_plan();
    let dd = digest_dir(&m.digest);
    fs::create_dir_all(&dd).map_err(|e| e.to_string())?;
    let part = dd.join("base.img.part");
    let _ = fs::remove_file(&part);
    vm::ensure_disk(&part, disk_mb)?;
    let settings = json!({
        "name": r.short(), "digest": m.digest, "env": cfg["env"], "workdir": cfg["workdir"], "user": cfg["user"],
        "cmd": cfg["cmd"], "entrypoint": cfg["entrypoint"],
    });
    let t1 = Instant::now();
    let built = vm::build_image(o, &part, ratio, |w| {
        flatten::send(&layers, &tree, settings.to_string().as_bytes(), w, work, |sent| {
            say.status(&format!("  making the image disk: {} of {} ({} files)", mb(sent), mb(unpacked), files));
        })
        .map(|_| ())
    })?;
    let path = dd.join("base.img");
    fs::rename(&part, &path).map_err(|e| e.to_string())?;
    let meta = json!({
        "name": r.short(), "full_name": r.full(), "digest": m.digest, "arch": crate::image::OCI_ARCH,
        "files": built["files"], "bytes": built["bytes"], "download_bytes": total, "layers": m.layers.len(),
        "env": cfg["env"], "workdir": cfg["workdir"], "user": cfg["user"], "cmd": cfg["cmd"], "entrypoint": cfg["entrypoint"],
        "created": cfg["created"], "pulled": crate::flight::now(), "from": m.from,
        "skipped_entries": tree.skipped,
    });
    fs::write(dd.join("meta.json"), serde_json::to_string_pretty(&meta).unwrap_or_default()).map_err(|e| e.to_string())?;
    set_ref(r, &m.digest)?;
    say.line(&format!(
        "nakedbox: {} ready in {:.1} s (download {:.1} s, disk {:.1} s): {} files, {}",
        r.short(),
        t0.elapsed().as_secs_f64(),
        t_dl.as_secs_f64(),
        t1.elapsed().as_secs_f64(),
        built["files"],
        mb(built["bytes"].as_u64().unwrap_or(0))
    ));
    Ok(Base { name: r.short(), digest: m.digest.clone(), disk: path, meta })
}

fn set_ref(r: &Ref, digest: &str) -> Result<(), String> {
    if r.digest.is_some() {
        return Ok(());
    }
    let mut refs = read_refs();
    refs.insert(r.full(), json!({"digest": digest, "name": r.short(), "pulled": crate::flight::now()}));
    write_refs(&refs)
}

// ------------------------------------------------------------------ list and remove

/// Every image here, newest first.
pub fn all() -> Vec<Value> {
    let refs = read_refs();
    let users = crate::fleet::image_users();
    let mut out = vec![];
    let Ok(rd) = fs::read_dir(images_dir()) else { return out };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let Some(hex) = n.strip_prefix("sha256-") else { continue };
        let digest = format!("sha256:{hex}");
        let Some(b) = load(&digest) else { continue };
        let names: Vec<String> = refs.iter().filter(|(_, v)| v["digest"] == json!(digest)).map(|(_, v)| v["name"].as_str().unwrap_or("").to_string()).collect();
        let used: Vec<String> = users.iter().filter(|(_, d)| *d == digest).map(|(n, _)| n.clone()).collect();
        out.push(json!({
            "names": if names.is_empty() { vec![b.name.clone()] } else { names },
            "digest": digest, "files": b.meta["files"], "bytes": b.meta["bytes"],
            "disk_mb": crate::fleet::allocated_mb(&b.disk), "pulled": b.meta["pulled"], "boxes": used,
        }));
    }
    out.sort_by(|a, b| b["pulled"].as_f64().unwrap_or(0.0).total_cmp(&a["pulled"].as_f64().unwrap_or(0.0)));
    out
}

/// Remove an image (by name or digest). Boxes you made from it keep it.
pub fn remove(what: &str, force: bool) -> Result<String, String> {
    let digest = if what.starts_with("sha256:") {
        let found: Vec<Value> = all().into_iter().filter(|v| v["digest"].as_str().unwrap_or("").starts_with(what)).collect();
        match found.len() {
            1 => found[0]["digest"].as_str().unwrap_or("").to_string(),
            0 => return Err(format!("no image {what} here")),
            _ => return Err(format!("{what} matches more than one image")),
        }
    } else {
        let r = Ref::parse(what)?;
        local(&r).ok_or_else(|| format!("no image {} here (see nakedbox images)", r.short()))?.digest
    };
    let users: Vec<String> = crate::fleet::image_users().into_iter().filter(|(_, d)| *d == digest).map(|(n, _)| n).collect();
    if !users.is_empty() && !force {
        return Err(format!("boxes {} were made from it (remove them first)", users.join(", ")));
    }
    let mut refs = read_refs();
    refs.retain(|_, v| v["digest"] != json!(digest));
    write_refs(&refs)?;
    fs::remove_dir_all(digest_dir(&digest)).map_err(|e| e.to_string())?;
    Ok(digest)
}

pub fn cmd_images(as_json: bool) -> i32 {
    let v = all();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return 0;
    }
    if v.is_empty() {
        println!("No images yet. Pull one with: nakedbox pull python:3.12-slim   (or just: nakedbox --image python:3.12-slim)");
        return 0;
    }
    println!("{:<34} {:<15} {:>9} {:>8}  BOXES MADE FROM IT", "IMAGE", "DIGEST", "ON DISK", "FILES");
    for i in v {
        let names: Vec<&str> = i["names"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        let boxes: Vec<&str> = i["boxes"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        println!(
            "{:<34} {:<15} {:>9} {:>8}  {}",
            names.join(", "),
            i["digest"].as_str().unwrap_or("").get(7..19).unwrap_or(""),
            crate::fleet::mb_text(i["disk_mb"].as_f64().unwrap_or(0.0)),
            i["files"].as_u64().unwrap_or(0),
            if boxes.is_empty() { "-".to_string() } else { boxes.join(", ") }
        );
    }
    0
}

pub fn cmd_pull(names: &[String], o: &Opts) -> i32 {
    if names.is_empty() {
        eprintln!("usage: nakedbox pull IMAGE...   (python:3.12, node:22, ubuntu:24.04, ghcr.io/owner/name:tag)");
        return 2;
    }
    let mut code = 0;
    for n in names {
        match Ref::parse(n).and_then(|r| pull(&r, o)) {
            Ok(_) => {}
            Err(e) => {
                eprintln!("nakedbox: {e}");
                code = 1;
            }
        }
    }
    code
}

pub fn cmd_rmi(names: &[String], force: bool) -> i32 {
    if names.is_empty() {
        eprintln!("usage: nakedbox rmi IMAGE...");
        return 2;
    }
    let mut code = 0;
    for n in names {
        match remove(n, force) {
            Ok(d) => println!("removed {n} ({})", &d[..19]),
            Err(e) => {
                eprintln!("nakedbox: {n}: {e}");
                code = 1;
            }
        }
    }
    code
}
