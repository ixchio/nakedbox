//! Checkpoints of the box's files: what every step changed, and the copies that let any
//! step be undone.
//!
//! A plain box walks its whole file tree and keeps copies of files in memory.
//!
//! An image box (`nakedbox --image python:3.12`) has the image's files underneath, read-only
//! and shared by every box made from that image, and the box's own changes on top (an
//! overlay). Only the box's own changes are walked, and the copies live on the box's disk, so
//! installing a big package costs disk, not the box's memory. A rewind works on the files as
//! the agent sees them (the merged view): a file of the image that was changed or deleted is
//! put back from the image itself, and anything the agent added is taken away.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{lchown, symlink, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

/// Automatic step checkpoints kept for undo.
pub const KEEP_STEPS: usize = 100;
/// Files bigger than this are watched (size and time) but their bytes are not kept.
const BIG_MEM: u64 = 8 << 20;
const BIG_DISK: u64 = 64 << 20;
/// An image box never fills its disk with copies: this much stays free for the agent.
const DISK_SPARE: u64 = 512 << 20;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Kind {
    Dir,
    File { hash: u128, size: u64, kept: bool },
    Link(String),
    /// image box: a file or folder of the image that the agent deleted
    Whiteout,
    /// fifo, socket or device node: (file type bits, device number)
    Other(u32, u64),
}

#[derive(Clone, Debug)]
pub struct Ent {
    pub kind: Kind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub ino: u64,
    pub mt: (i64, i64),
    pub ct: (i64, i64),
    /// image box: a folder that hides the image's folder of the same name
    pub opaque: bool,
}

impl Ent {
    /// The same file as far as anyone can tell: kind, contents, owner and mode.
    fn same(&self, o: &Ent) -> bool {
        self.kind == o.kind && self.mode == o.mode && self.uid == o.uid && self.gid == o.gid && self.opaque == o.opaque
    }
    fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir)
    }
}

pub type Tree = BTreeMap<String, Ent>;

pub struct Snap {
    pub name: String,
    /// automatic checkpoint taken before step `step` (0: a named checkpoint)
    pub step: u64,
    pub tree: Arc<Tree>,
    pub ticks: u64,
    pub note: String,
}

/// Where a box's files are.
#[derive(Clone, Default)]
pub struct Layout {
    /// where the files are walked: "" for the whole box, or an image box's own changes
    pub walk: String,
    /// where a rewind changes them: "" for the whole box, or an image box's merged view
    pub view: String,
    /// an image box's image (read-only)
    pub lower: Option<String>,
    /// an image box keeps its copies here, on its disk
    pub store: Option<PathBuf>,
}

enum Store {
    Mem(HashMap<u128, Arc<Vec<u8>>>),
    Disk { dir: PathBuf, have: HashMap<u128, u64>, n: u64 },
}

/// A path as the agent sees it: from the box's own changes, or from the image underneath.
#[derive(Clone)]
enum M {
    Up(Ent),
    Low(Ent),
}

impl M {
    fn ent(&self) -> &Ent {
        match self {
            M::Up(e) | M::Low(e) => e,
        }
    }
}

pub struct Snaps {
    store: Store,
    /// bytes of kept copies
    pub used: usize,
    /// soft limit for kept copies (old automatic checkpoints are dropped above it)
    pub cap: usize,
    /// when the agent is not root, files it cannot change are not copied (plain box)
    skip_base: bool,
    lay: Layout,
    pub list: Vec<Snap>,
    cache: Option<Arc<Tree>>,
    /// the second in which the look that filled `cache` began (a little early, to be safe)
    cache_at: i64,
    pub last_post: Option<Arc<Tree>>,
    pub step: u64,
    pub undo_base: Option<u64>,
    /// the image never changes, so what was looked up in it is remembered
    low: HashMap<String, Option<Ent>>,
    low_hash: HashMap<String, u128>,
    low_kids: HashMap<String, Arc<Vec<String>>>,
}

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn parent(p: &str) -> &str {
    match p.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &p[..i],
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Download caches (pip, npm, uv and the like) and Python's compiled files are neither tracked
/// nor rewound: they are big or many, they change on every install or first run, and an extra
/// cache entry harms nobody (Python checks each compiled file against its source).
fn is_cache(p: &str) -> bool {
    if p.ends_with("/__pycache__") {
        return true;
    }
    // Node's compiled modules, apt's downloads and package lists
    if matches!(p, "/tmp/node-compile-cache" | "/var/cache/apt" | "/var/lib/apt/lists") {
        return true;
    }
    let rest = match p.strip_prefix("/root/") {
        Some(r) => r,
        None => match p.strip_prefix("/home/").and_then(|r| r.split_once('/')) {
            Some((_, r)) => r,
            None => return false,
        },
    };
    matches!(
        rest,
        // ~/.npm is all cache and logs (npm keeps its settings in ~/.npmrc)
        ".cache" | ".npm" | ".yarn/berry/cache" | ".local/share/pnpm" | ".bun/install/cache" | ".cargo/registry" | ".cargo/git" | "go/pkg/mod" | ".m2/repository" | ".gradle/caches"
    )
}

fn hex(h: u128) -> String {
    format!("{h:032x}")
}

/// A stand-in hash for a file whose bytes were not kept: it changes when the file does.
fn stamp(md: &fs::Metadata) -> u128 {
    let mut x = Xxh3::new();
    for v in [md.len() as i64, md.mtime(), md.mtime_nsec(), md.ctime(), md.ctime_nsec(), md.ino() as i64] {
        x.update(&v.to_le_bytes());
    }
    x.digest128() | 1
}

fn hash_file(path: &str) -> io::Result<u128> {
    let mut f = File::open(path)?;
    let mut x = Xxh3::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        x.update(&buf[..n]);
    }
    Ok(x.digest128())
}

fn is_opaque(path: &str) -> bool {
    let (Ok(p), Ok(n)) = (CString::new(path), CString::new("trusted.overlay.opaque")) else { return false };
    let mut v = [0u8; 4];
    let r = unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), v.as_mut_ptr() as *mut libc::c_void, v.len()) };
    r == 1 && v[0] == b'y'
}

fn ent_of(md: &fs::Metadata, kind: Kind) -> Ent {
    Ent {
        kind,
        mode: md.mode() & 0o7777,
        uid: md.uid(),
        gid: md.gid(),
        ino: md.ino(),
        mt: (md.mtime(), md.mtime_nsec()),
        ct: (md.ctime(), md.ctime_nsec()),
        opaque: false,
    }
}

fn same_type(k: &Kind, md: &fs::Metadata) -> bool {
    let ft = md.file_type();
    match k {
        Kind::Dir => ft.is_dir(),
        Kind::File { .. } => ft.is_file(),
        Kind::Link(_) => ft.is_symlink(),
        Kind::Other(t, _) => md.mode() & libc::S_IFMT == *t,
        Kind::Whiteout => false,
    }
}

fn set_mtime(path: &str, mt: (i64, i64)) {
    let Ok(p) = CString::new(path) else { return };
    let ts = [
        libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
        libc::timespec { tv_sec: mt.0 as _, tv_nsec: mt.1 as _ },
    ];
    unsafe {
        libc::utimensat(libc::AT_FDCWD, p.as_ptr(), ts.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

fn mknod(path: &str, mode: u32, rdev: u64) -> io::Result<()> {
    let p = CString::new(path).map_err(io::Error::other)?;
    if unsafe { libc::mknod(p.as_ptr(), mode as libc::mode_t, rdev as libc::dev_t) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn free_bytes(dir: &Path) -> u64 {
    let Ok(p) = CString::new(dir.as_os_str().as_bytes()) else { return 0 };
    let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(p.as_ptr(), &mut sv) } == 0 {
        sv.f_bavail as u64 * sv.f_frsize as u64
    } else {
        0
    }
}

impl Snaps {
    pub fn new(cap: usize, skip_base: bool, lay: Layout) -> Self {
        let store = match &lay.store {
            None => Store::Mem(HashMap::new()),
            Some(dir) => {
                let _ = fs::create_dir_all(dir);
                // copies from an earlier start of the box are still good: they are named by their contents
                let mut have = HashMap::new();
                if let Ok(rd) = fs::read_dir(dir) {
                    for e in rd.flatten() {
                        let name = e.file_name();
                        let name = name.to_string_lossy();
                        match u128::from_str_radix(&name, 16) {
                            Ok(h) if name.len() == 32 => {
                                have.insert(h, e.metadata().map(|m| m.len()).unwrap_or(0));
                            }
                            _ => {
                                let _ = fs::remove_file(e.path());
                            }
                        }
                    }
                }
                Store::Disk { dir: dir.clone(), have, n: 0 }
            }
        };
        let used = match &store {
            Store::Mem(_) => 0,
            Store::Disk { have, .. } => have.values().sum::<u64>() as usize,
        };
        Snaps {
            store,
            used,
            cap,
            skip_base,
            lay,
            list: vec![],
            cache: None,
            cache_at: i64::MIN,
            last_post: None,
            step: 0,
            undo_base: None,
            low: HashMap::new(),
            low_hash: HashMap::new(),
            low_kids: HashMap::new(),
        }
    }

    pub fn image(&self) -> bool {
        self.lay.lower.is_some()
    }

    fn phys(&self, p: &str) -> String {
        if self.lay.walk.is_empty() {
            p.to_string()
        } else if p == "/" {
            self.lay.walk.clone()
        } else {
            format!("{}{p}", self.lay.walk)
        }
    }

    fn viewp(&self, p: &str) -> String {
        format!("{}{p}", self.lay.view)
    }

    fn lowp(&self, p: &str) -> Option<String> {
        self.lay.lower.as_ref().map(|l| format!("{l}{p}"))
    }

    fn skipped(&self, p: &str) -> bool {
        match p {
            "/proc" | "/sys" | "/dev" => true,
            // a plain box's own machinery
            "/run" | "/nb" => !self.image(),
            _ => is_cache(p),
        }
    }

    fn has(&self, h: u128) -> bool {
        match &self.store {
            Store::Mem(b) => b.contains_key(&h),
            Store::Disk { have, .. } => have.contains_key(&h),
        }
    }

    pub fn walk(&mut self) -> Arc<Tree> {
        let mut t = Tree::new();
        let prev = self.cache.clone();
        let began = now_secs();
        let trust = self.cache_at;
        self.walk_dir("/", &mut t, prev.as_deref(), trust);
        let t = Arc::new(t);
        self.cache = Some(t.clone());
        self.cache_at = (began - 0.05).floor() as i64;
        t
    }

    /// `trust`: a file whose time stamps are older than this second is unchanged if its stamps
    /// are. A newer one is read again: a disk may keep time stamps to the second, so two quick
    /// writes in a row can leave the very same stamp.
    fn walk_dir(&mut self, dir: &str, t: &mut Tree, prev: Option<&Tree>, trust: i64) {
        let Ok(rd) = fs::read_dir(self.phys(dir)) else { return };
        let names: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
        for name in names {
            let Some(name) = name.to_str() else { continue };
            let path = join(dir, name);
            if self.skipped(&path) {
                continue;
            }
            let phys = self.phys(&path);
            let Ok(md) = fs::symlink_metadata(&phys) else { continue };
            let ft = md.file_type();
            let mut e = ent_of(&md, Kind::Other(md.mode() & libc::S_IFMT, md.rdev()));
            if ft.is_dir() {
                e.kind = Kind::Dir;
                e.opaque = self.image() && is_opaque(&phys);
                t.insert(path.clone(), e);
                self.walk_dir(&path, t, prev, trust);
                continue;
            }
            if self.image() && ft.is_char_device() && md.rdev() == 0 {
                e.kind = Kind::Whiteout;
            } else if ft.is_symlink() {
                e.kind = Kind::Link(fs::read_link(&phys).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default());
            } else if ft.is_file() {
                let size = md.len();
                let reuse = prev
                    .and_then(|p| p.get(&path))
                    .filter(|p| p.ino == e.ino && p.mt == e.mt && p.ct == e.ct && e.mt.0 < trust && e.ct.0 < trust)
                    .and_then(|p| match &p.kind {
                        Kind::File { size: s, kept, hash } if *s == size && (!*kept || self.has(*hash)) => Some(p.kind.clone()),
                        _ => None,
                    });
                e.kind = match reuse {
                    Some(k) => k,
                    None => self.capture(&path, &phys, &md),
                };
            }
            t.insert(path, e);
        }
    }

    fn capture(&mut self, path: &str, phys: &str, md: &fs::Metadata) -> Kind {
        let size = md.len();
        // The agent cannot change root's read-only files outside its own folders, so a
        // copy of them would only cost memory. With --root everything is kept.
        let base = self.skip_base
            && md.uid() == 0
            && md.mode() & 0o022 == 0
            && !(path.starts_with("/work/") || path.starts_with("/home/") || path.starts_with("/tmp/"));
        let big = if matches!(self.store, Store::Mem(_)) { BIG_MEM } else { BIG_DISK };
        // Hard stop at twice the soft limit, so a huge disk cannot eat the box's memory or disk.
        if size > big || base || self.used + size as usize > 2 * self.cap {
            return Kind::File { hash: stamp(md), size, kept: false };
        }
        match &mut self.store {
            Store::Mem(blobs) => match fs::read(phys) {
                Ok(data) => {
                    let h = xxhash_rust::xxh3::xxh3_128(&data);
                    let size = data.len() as u64;
                    if let std::collections::hash_map::Entry::Vacant(v) = blobs.entry(h) {
                        self.used += data.len();
                        v.insert(Arc::new(data));
                    }
                    Kind::File { hash: h, size, kept: true }
                }
                Err(_) => Kind::File { hash: stamp(md), size, kept: false },
            },
            Store::Disk { dir, have, n } => {
                if free_bytes(dir) < size + DISK_SPARE {
                    return Kind::File { hash: stamp(md), size, kept: false };
                }
                *n += 1;
                let tmp = dir.join(format!("new-{}", n));
                let copied = (|| -> io::Result<(u128, u64)> {
                    let mut src = File::open(phys)?;
                    let mut dst = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
                    let mut x = Xxh3::new();
                    let mut buf = vec![0u8; 1 << 20];
                    let mut total = 0u64;
                    loop {
                        let k = src.read(&mut buf)?;
                        if k == 0 {
                            break;
                        }
                        x.update(&buf[..k]);
                        dst.write_all(&buf[..k])?;
                        total += k as u64;
                    }
                    Ok((x.digest128(), total))
                })();
                match copied {
                    Ok((h, total)) => {
                        match have.entry(h) {
                            std::collections::hash_map::Entry::Occupied(_) => {
                                let _ = fs::remove_file(&tmp);
                            }
                            std::collections::hash_map::Entry::Vacant(v) => {
                                if fs::rename(&tmp, dir.join(hex(h))).is_err() {
                                    let _ = fs::remove_file(&tmp);
                                    return Kind::File { hash: stamp(md), size, kept: false };
                                }
                                v.insert(total);
                                self.used += total as usize;
                            }
                        }
                        Kind::File { hash: h, size: total, kept: true }
                    }
                    Err(_) => {
                        let _ = fs::remove_file(&tmp);
                        Kind::File { hash: stamp(md), size, kept: false }
                    }
                }
            }
        }
    }

    pub fn take(&mut self, name: &str, step: u64, note: &str) -> Arc<Tree> {
        let tree = self.walk();
        if step == 0 {
            self.list.retain(|s| s.name != name);
        }
        self.list.push(Snap { name: name.to_string(), step, tree: tree.clone(), ticks: crate::ticks(), note: note.to_string() });
        self.prune();
        tree
    }

    pub fn bytes(&self) -> usize {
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

    pub fn gc(&mut self) {
        let mut live: HashSet<u128> = HashSet::new();
        let trees = self.list.iter().map(|s| s.tree.clone()).chain(self.cache.clone()).chain(self.last_post.clone());
        for t in trees {
            for e in t.values() {
                if let Kind::File { hash, kept: true, .. } = e.kind {
                    live.insert(hash);
                }
            }
        }
        match &mut self.store {
            Store::Mem(blobs) => {
                blobs.retain(|h, _| live.contains(h));
                self.used = blobs.values().map(|b| b.len()).sum();
            }
            Store::Disk { dir, have, .. } => {
                have.retain(|h, _| {
                    let keep = live.contains(h);
                    if !keep {
                        let _ = fs::remove_file(dir.join(hex(*h)));
                    }
                    keep
                });
                self.used = have.values().sum::<u64>() as usize;
            }
        }
    }

    pub fn find(&self, name: &str) -> Option<&Snap> {
        if let Some(n) = name.strip_prefix("step-") {
            let n: u64 = n.parse().ok()?;
            return self.list.iter().find(|s| s.step == n);
        }
        self.list.iter().rev().find(|s| s.name == name && s.step == 0)
    }

    pub fn last_named(&self) -> &Snap {
        self.list.iter().rev().find(|s| s.step == 0).expect("boot checkpoint")
    }

    /// A kept copy, if it is small enough to show as text.
    fn blob_small(&self, k: &Kind, max: u64) -> Option<Vec<u8>> {
        let Kind::File { hash, size, kept: true } = k else { return None };
        if *size > max {
            return None;
        }
        match &self.store {
            Store::Mem(b) => b.get(hash).map(|v| v.to_vec()),
            Store::Disk { dir, .. } => fs::read(dir.join(hex(*hash))).ok(),
        }
    }

    fn write_blob(&self, hash: u128, out: &mut File) -> io::Result<()> {
        match &self.store {
            Store::Mem(b) => out.write_all(b.get(&hash).ok_or_else(|| io::Error::other("its copy is gone"))?),
            Store::Disk { dir, .. } => {
                let mut f = File::open(dir.join(hex(hash))).map_err(|_| io::Error::other("its copy is gone"))?;
                io::copy(&mut f, out).map(|_| ())
            }
        }
    }

    // ------------------------------------------------------------ the image underneath

    /// The image's own entry at `p`. Symlinks on the way are not followed: the image is
    /// looked at exactly as the overlay looks at it.
    fn low_ent(&mut self, p: &str) -> Option<Ent> {
        let low = self.lay.lower.clone()?;
        if let Some(e) = self.low.get(p) {
            return e.clone();
        }
        let up = parent(p);
        let ok_parent = up == "/" || self.low_ent(up).map(|e| e.is_dir()).unwrap_or(false);
        let e = if ok_parent {
            fs::symlink_metadata(format!("{low}{p}")).ok().map(|md| {
                let ft = md.file_type();
                let kind = if ft.is_dir() {
                    Kind::Dir
                } else if ft.is_symlink() {
                    Kind::Link(fs::read_link(format!("{low}{p}")).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default())
                } else if ft.is_file() {
                    Kind::File { hash: 0, size: md.len(), kept: false }
                } else {
                    Kind::Other(md.mode() & libc::S_IFMT, md.rdev())
                };
                ent_of(&md, kind)
            })
        } else {
            None
        };
        self.low.insert(p.to_string(), e.clone());
        e
    }

    fn low_hash(&mut self, p: &str) -> Option<u128> {
        if let Some(h) = self.low_hash.get(p) {
            return Some(*h);
        }
        let h = hash_file(&self.lowp(p)?).ok()?;
        self.low_hash.insert(p.to_string(), h);
        Some(h)
    }

    /// Every path inside the image's folder `p`.
    fn low_kids(&mut self, p: &str) -> Arc<Vec<String>> {
        if let Some(k) = self.low_kids.get(p) {
            return k.clone();
        }
        let mut out = vec![];
        if self.low_ent(p).map(|e| e.is_dir()).unwrap_or(false) {
            let low = self.lay.lower.clone().unwrap_or_default();
            let mut stack = vec![p.to_string()];
            while let Some(d) = stack.pop() {
                let Ok(rd) = fs::read_dir(format!("{low}{d}")) else { continue };
                for e in rd.flatten() {
                    let Some(name) = e.file_name().to_str().map(|s| s.to_string()) else { continue };
                    let q = join(&d, &name);
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        stack.push(q.clone());
                    }
                    out.push(q);
                }
            }
        }
        let k = Arc::new(out);
        self.low_kids.insert(p.to_string(), k.clone());
        k
    }

    /// What the agent sees at `p` when the box's own changes are `t`.
    fn merged(&mut self, t: &Tree, p: &str) -> Option<M> {
        if !self.image() {
            return t.get(p).cloned().map(M::Up);
        }
        let mine = t.get(p);
        let mut q = p;
        while q != "/" {
            q = parent(q);
            if q == "/" {
                break;
            }
            if let Some(a) = t.get(q) {
                match a.kind {
                    // a folder of the box's own: the image shows through unless it is hidden
                    Kind::Dir => {
                        if a.opaque && mine.is_none() {
                            return None;
                        }
                    }
                    // deleted, or replaced by something that is not a folder
                    _ => return None,
                }
            }
        }
        match mine {
            Some(e) if e.kind == Kind::Whiteout => None,
            Some(e) => Some(M::Up(e.clone())),
            None => self.low_ent(p).map(M::Low),
        }
    }

    fn hash_of(&mut self, p: &str, m: &M) -> Option<u128> {
        match m {
            M::Up(e) => match e.kind {
                Kind::File { hash, .. } => Some(hash),
                _ => None,
            },
            M::Low(_) => self.low_hash(p),
        }
    }

    fn same_m(&mut self, p: &str, a: &M, b: &M) -> bool {
        let (x, y) = (a.ent(), b.ent());
        if x.mode != y.mode || x.uid != y.uid || x.gid != y.gid {
            return false;
        }
        match (&x.kind, &y.kind) {
            (Kind::Dir, Kind::Dir) => true,
            (Kind::Link(s), Kind::Link(t)) => s == t,
            (Kind::Other(a1, a2), Kind::Other(b1, b2)) => a1 == b1 && a2 == b2,
            (Kind::File { size: s1, .. }, Kind::File { size: s2, .. }) => {
                if s1 != s2 {
                    return false;
                }
                if let (M::Up(e1), M::Up(e2)) = (a, b) {
                    return e1.kind == e2.kind;
                }
                let (h1, h2) = (self.hash_of(p, a), self.hash_of(p, b));
                h1.is_some() && h1 == h2
            }
            _ => false,
        }
    }

    /// Paths where two sets of the box's changes may look different to the agent.
    fn candidates(&mut self, a: &Tree, b: &Tree) -> BTreeSet<String> {
        let mut cand = BTreeSet::new();
        let mut hiding = vec![];
        for (x, y) in [(a, b), (b, a)] {
            for (p, e) in x.iter() {
                if y.get(p).map(|o| o.same(e)).unwrap_or(false) {
                    continue;
                }
                cand.insert(p.clone());
                if !e.is_dir() || e.opaque {
                    hiding.push(p.clone());
                }
            }
        }
        if self.image() {
            for p in hiding {
                for k in self.low_kids(&p).iter() {
                    cand.insert(k.clone());
                }
            }
        }
        cand
    }

    // ------------------------------------------------------------ what changed

    pub fn diff(&mut self, a: &Tree, b: &Tree) -> Changes {
        if !self.image() {
            return diff_plain(a, b);
        }
        let mut c = Changes::default();
        let show = |p: &str, e: &Ent| if e.is_dir() { format!("{p}/") } else { p.to_string() };
        for p in self.candidates(a, b) {
            let ma = self.merged(a, &p);
            let mb = self.merged(b, &p);
            match (ma, mb) {
                (None, None) => {}
                (None, Some(n)) => {
                    c.n_added += 1;
                    if parent(&p) == "/" || self.merged(a, parent(&p)).is_some() {
                        c.added.push(show(&p, n.ent()));
                    }
                }
                (Some(o), None) => {
                    c.n_deleted += 1;
                    if parent(&p) == "/" || self.merged(b, parent(&p)).is_some() {
                        c.deleted.push(show(&p, o.ent()));
                    }
                }
                (Some(o), Some(n)) => {
                    if !self.same_m(&p, &o, &n) {
                        c.n_modified += 1;
                        c.modified.push(show(&p, n.ent()));
                    }
                }
            }
        }
        c
    }

    fn content(&mut self, p: &str, m: &Option<M>, max: u64) -> Option<Option<Vec<u8>>> {
        match m {
            None => Some(None),
            Some(M::Up(e)) => self.blob_small(&e.kind, max).map(Some),
            Some(M::Low(e)) => match e.kind {
                Kind::File { size, .. } if size <= max => fs::read(self.lowp(p)?).ok().map(Some),
                _ => None,
            },
        }
    }

    /// A unified diff of the text files that changed between `a` and `b`.
    pub fn unified(&mut self, a: &Tree, b: &Tree) -> String {
        const MAX: u64 = 256 << 10;
        let mut out = String::new();
        let paths: Vec<String> = if self.image() {
            self.candidates(a, b).into_iter().collect()
        } else {
            a.keys().chain(b.keys()).cloned().collect::<BTreeSet<_>>().into_iter().collect()
        };
        for p in paths {
            let ma = self.merged(a, &p);
            let mb = self.merged(b, &p);
            let file = |m: &Option<M>| matches!(m.as_ref().map(|m| &m.ent().kind), Some(Kind::File { .. }));
            if !file(&ma) && !file(&mb) {
                continue;
            }
            if let (Some(o), Some(n)) = (&ma, &mb) {
                if self.same_m(&p, o, n) {
                    continue;
                }
            }
            if out.len() > DIFF_CAP {
                out.push_str("... (more changes, diff cut)\n");
                break;
            }
            let ma = if file(&ma) { ma } else { None };
            let mb = if file(&mb) { mb } else { None };
            let old = self.content(&p, &ma, MAX);
            let new = self.content(&p, &mb, MAX);
            let text = |x: &Option<Option<Vec<u8>>>| -> Option<String> {
                match x {
                    Some(None) => Some(String::new()),
                    Some(Some(v)) => std::str::from_utf8(v).ok().map(|s| s.to_string()),
                    None => None,
                }
            };
            let (Some(o), Some(n)) = (text(&old), text(&new)) else {
                out.push_str(&format!("Binary or big file changed: {p}\n"));
                continue;
            };
            let d = similar::TextDiff::from_lines(&o, &n);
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

    // ------------------------------------------------------------ rewind

    /// Put the files back the way they were in `target`: (restored, removed, problems).
    pub fn restore(&mut self, target: &Tree) -> (usize, usize, Vec<String>) {
        if self.image() {
            self.restore_view(target)
        } else {
            self.restore_plain(target)
        }
    }

    fn restore_plain(&mut self, target: &Tree) -> (usize, usize, Vec<String>) {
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
                let r = if e.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) };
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
                Kind::File { kept, hash, .. } => {
                    if !same {
                        if !*kept {
                            failed.push(format!("{p}: not kept in checkpoints (too big, or the copy budget was full)"));
                            continue;
                        }
                        let _ = fs::remove_file(p);
                        let r = File::create(p).and_then(|mut f| self.write_blob(*hash, &mut f));
                        match r {
                            Ok(_) => restored += 1,
                            Err(e) => failed.push(format!("{p}: {e}")),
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
                Kind::Other(..) | Kind::Whiteout => {}
            }
        }
        for (p, t) in target.iter().rev() {
            if matches!(t.kind, Kind::Other(..) | Kind::Whiteout) {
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

    /// Every folder on the way to `p`, as the agent sees it now, is a real folder (not a
    /// symlink): changes are only ever made inside the box's own view.
    fn view_dirs_ok(&self, p: &str) -> bool {
        let mut q = parent(p);
        while q != "/" {
            match fs::symlink_metadata(self.viewp(q)) {
                Ok(md) if md.file_type().is_dir() => {}
                _ => return false,
            }
            q = parent(q);
        }
        true
    }

    /// Does the agent's view already hold the contents of `want` at `p`? (Owner, mode and
    /// time are put right afterwards without copying.)
    fn file_same(&mut self, cur: &Tree, p: &str, want: &M) -> bool {
        let Some(live) = self.merged(cur, p) else { return false };
        match (&live.ent().kind, &want.ent().kind) {
            (Kind::File { size: s1, .. }, Kind::File { size: s2, .. }) if s1 == s2 => {
                if let (M::Up(a), M::Up(b)) = (&live, want) {
                    return a.kind == b.kind;
                }
                let (h1, h2) = (self.hash_of(p, &live), self.hash_of(p, want));
                h1.is_some() && h1 == h2
            }
            _ => false,
        }
    }

    fn put_file(&self, p: &str, vp: &str, want: &M) -> io::Result<()> {
        let tmp = format!("{}/.nakedbox-rewind-{}", parent(vp), std::process::id());
        let _ = fs::remove_file(&tmp);
        let res = (|| -> io::Result<()> {
            let mut out = OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(0o600).open(&tmp)?;
            match want {
                M::Up(e) => match &e.kind {
                    Kind::File { hash, kept: true, .. } => self.write_blob(*hash, &mut out)?,
                    _ => return Err(io::Error::other("not kept in checkpoints (too big, or the copy budget was full)")),
                },
                M::Low(_) => {
                    let mut f = File::open(self.lowp(p).unwrap_or_default())?;
                    io::copy(&mut f, &mut out)?;
                }
            }
            drop(out);
            fs::rename(&tmp, vp)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    fn restore_view(&mut self, target: &Tree) -> (usize, usize, Vec<String>) {
        let cur = self.walk();
        let cand = self.candidates(&cur, target);
        let mut removed = 0;
        let mut restored = 0;
        let mut failed = vec![];
        // 1. take away what the checkpoint does not have, deepest first
        for p in cand.iter().rev() {
            if !self.view_dirs_ok(p) {
                continue;
            }
            let vp = self.viewp(p);
            let Ok(md) = fs::symlink_metadata(&vp) else { continue };
            let want = self.merged(target, p);
            if want.as_ref().map(|w| same_type(&w.ent().kind, &md)).unwrap_or(false) {
                continue;
            }
            let r = if md.file_type().is_dir() { fs::remove_dir_all(&vp) } else { fs::remove_file(&vp) };
            match r {
                Ok(_) => removed += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => failed.push(format!("{p}: {e}")),
            }
        }
        // 2. bring back what is missing or different, folders before what is in them
        for p in cand.iter() {
            let Some(want) = self.merged(target, p) else { continue };
            if !self.view_dirs_ok(p) {
                failed.push(format!("{p}: a folder on its way is missing"));
                continue;
            }
            let vp = self.viewp(p);
            let now = fs::symlink_metadata(&vp).ok();
            let w = want.ent().clone();
            let r: io::Result<bool> = match &w.kind {
                Kind::Dir => match now {
                    None => fs::create_dir(&vp).map(|_| true),
                    Some(_) => Ok(false),
                },
                Kind::File { .. } => {
                    if now.as_ref().map(|m| m.is_file()).unwrap_or(false) && self.file_same(&cur, p, &want) {
                        Ok(false)
                    } else {
                        self.put_file(p, &vp, &want).map(|_| true)
                    }
                }
                Kind::Link(to) => {
                    let same = now.as_ref().map(|m| m.file_type().is_symlink()).unwrap_or(false)
                        && fs::read_link(&vp).map(|t| t.as_os_str().as_bytes() == to.as_bytes()).unwrap_or(false);
                    if same {
                        Ok(false)
                    } else {
                        let _ = fs::remove_file(&vp);
                        symlink(to, &vp).map(|_| true)
                    }
                }
                Kind::Other(ty, rdev) => match now {
                    None => mknod(&vp, ty | w.mode, *rdev).map(|_| true),
                    Some(_) => Ok(false),
                },
                Kind::Whiteout => Ok(false),
            };
            match r {
                Ok(true) => restored += 1,
                Ok(false) => {}
                Err(e) => failed.push(format!("{p}: {e}")),
            }
        }
        // 3. owners, modes and times, deepest first (a new file changes its folder's time)
        let mut fix: BTreeSet<String> = BTreeSet::new();
        for p in cand.iter() {
            fix.insert(p.clone());
            let up = parent(p);
            if up != "/" {
                fix.insert(up.to_string());
            }
        }
        for p in fix.iter().rev() {
            let Some(want) = self.merged(target, p) else { continue };
            let vp = self.viewp(p);
            let Ok(md) = fs::symlink_metadata(&vp) else { continue };
            let w = want.ent();
            if md.uid() != w.uid || md.gid() != w.gid {
                let _ = lchown(&vp, Some(w.uid), Some(w.gid));
            }
            let link = md.file_type().is_symlink();
            if !link && (md.mode() & 0o7777) != w.mode {
                let _ = fs::set_permissions(&vp, fs::Permissions::from_mode(w.mode));
            }
            if (md.mtime(), md.mtime_nsec()) != w.mt {
                set_mtime(&vp, w.mt);
            }
        }
        (restored, removed, failed)
    }

    // ------------------------------------------------------------ across restarts (image box)

    /// Remember which copies belong to which files, so the next start of the box does not copy
    /// everything again.
    pub fn save_cache(&self, path: &Path) {
        let Some(t) = self.cache.as_ref() else { return };
        let tmp = path.with_extension("new");
        let res = (|| -> io::Result<()> {
            let mut f = io::BufWriter::new(File::create(&tmp)?);
            writeln!(f, "nakedbox-walk 1 {}", self.cache_at)?;
            for (p, e) in t.iter() {
                if let Kind::File { hash, size, kept: true } = e.kind {
                    if p.contains('\n') {
                        continue;
                    }
                    writeln!(f, "{} {size} {} {} {} {} {} {p}", hex(hash), e.ino, e.mt.0, e.mt.1, e.ct.0, e.ct.1)?;
                }
            }
            f.flush()?;
            drop(f);
            fs::rename(&tmp, path)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }

    pub fn load_cache(&mut self, path: &Path) {
        let Ok(f) = File::open(path) else { return };
        let mut lines = BufReader::new(f).lines();
        let Some(Ok(head)) = lines.next() else { return };
        let mut h = head.split(' ');
        if h.next() != Some("nakedbox-walk") || h.next() != Some("1") {
            return;
        }
        let Some(at) = h.next().and_then(|v| v.parse::<i64>().ok()) else { return };
        let mut t = Tree::new();
        for l in lines.map_while(Result::ok) {
            let mut it = l.splitn(8, ' ');
            let (Some(hs), Some(size), Some(ino), Some(m0), Some(m1), Some(c0), Some(c1), Some(p)) =
                (it.next(), it.next(), it.next(), it.next(), it.next(), it.next(), it.next(), it.next())
            else {
                continue;
            };
            let (Ok(hash), Ok(size), Ok(ino), Ok(m0), Ok(m1), Ok(c0), Ok(c1)) = (
                u128::from_str_radix(hs, 16),
                size.parse::<u64>(),
                ino.parse::<u64>(),
                m0.parse::<i64>(),
                m1.parse::<i64>(),
                c0.parse::<i64>(),
                c1.parse::<i64>(),
            ) else {
                continue;
            };
            t.insert(p.to_string(), Ent { kind: Kind::File { hash, size, kept: true }, mode: 0, uid: 0, gid: 0, ino, mt: (m0, m1), ct: (c0, c1), opaque: false });
        }
        self.cache = Some(Arc::new(t));
        self.cache_at = at;
    }
}

const DIFF_CAP: usize = 48 << 10;

#[derive(Default)]
pub struct Changes {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub n_added: usize,
    pub n_modified: usize,
    pub n_deleted: usize,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.n_added + self.n_modified + self.n_deleted == 0
    }
    pub fn json(&self) -> Value {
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
    pub fn short(&self) -> String {
        if self.is_empty() {
            return "no file changes".into();
        }
        format!("+{} ~{} -{}", self.n_added, self.n_modified, self.n_deleted)
    }
}

fn diff_plain(a: &Tree, b: &Tree) -> Changes {
    let mut c = Changes::default();
    let show = |p: &str, e: &Ent| if e.is_dir() { format!("{p}/") } else { p.to_string() };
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
                let content = !e.is_dir() && o.kind != e.kind;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ent(kind: Kind) -> Ent {
        Ent { kind, mode: 0o644, uid: 0, gid: 0, ino: 1, mt: (1, 0), ct: (1, 0), opaque: false }
    }

    #[test]
    fn caches_are_not_tracked() {
        assert!(is_cache("/root/.cache"));
        assert!(is_cache("/home/agent/.cache"));
        assert!(is_cache("/home/node/.npm"));
        assert!(is_cache("/root/.npm"));
        assert!(!is_cache("/root/.npmrc"));
        assert!(is_cache("/root/.bun/install/cache"));
        assert!(!is_cache("/root/.bun/bin"));
        assert!(!is_cache("/root/.cachex"));
        assert!(!is_cache("/home/agent"));
        assert!(!is_cache("/work/.cache"));
        assert!(is_cache("/usr/local/lib/python3.12/json/__pycache__"));
        assert!(is_cache("/work/app/__pycache__"));
        assert!(!is_cache("/work/app/__pycache__x"));
        assert!(is_cache("/tmp/node-compile-cache"));
        assert!(!is_cache("/tmp/notes"));
        assert!(is_cache("/var/lib/apt/lists"));
        assert!(!is_cache("/var/lib/dpkg"));
        assert!(is_cache("/root/.cargo/registry"));
        assert!(!is_cache("/root/.cargo/bin"));
    }

    /// A small image and a box on top of it, on this computer's own disk.
    fn image_box(dir: &Path) -> Snaps {
        let low = dir.join("low");
        let up = dir.join("up");
        let view = dir.join("view");
        for d in [&low, &up, &view] {
            fs::create_dir_all(d).unwrap();
        }
        fs::create_dir_all(low.join("usr/lib/pkg")).unwrap();
        fs::write(low.join("usr/lib/pkg/a.py"), "a = 1\n").unwrap();
        fs::write(low.join("usr/lib/pkg/b.py"), "b = 2\n").unwrap();
        fs::write(low.join("etc.conf"), "x\n").unwrap();
        Snaps::new(
            64 << 20,
            false,
            Layout {
                walk: up.to_string_lossy().into(),
                view: view.to_string_lossy().into(),
                lower: Some(low.to_string_lossy().into()),
                store: Some(dir.join("store")),
            },
        )
    }

    #[test]
    fn merged_view_rules() {
        let d = std::env::temp_dir().join(format!("nb-snap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let mut s = image_box(&d);
        let mut t = Tree::new();
        // nothing of the box's own: the image shows through
        assert!(matches!(s.merged(&t, "/usr/lib/pkg/a.py"), Some(M::Low(_))));
        // the folder deleted: everything in it is gone
        t.insert("/usr".into(), ent(Kind::Dir));
        t.insert("/usr/lib".into(), ent(Kind::Dir));
        t.insert("/usr/lib/pkg".into(), ent(Kind::Whiteout));
        assert!(s.merged(&t, "/usr/lib/pkg/a.py").is_none());
        assert!(s.merged(&t, "/usr/lib/pkg").is_none());
        // made again: an opaque folder shows only its own files
        let mut dir = ent(Kind::Dir);
        dir.opaque = true;
        t.insert("/usr/lib/pkg".into(), dir);
        t.insert("/usr/lib/pkg/c.py".into(), ent(Kind::File { hash: 7, size: 3, kept: true }));
        assert!(s.merged(&t, "/usr/lib/pkg/a.py").is_none());
        assert!(matches!(s.merged(&t, "/usr/lib/pkg/c.py"), Some(M::Up(_))));
        // the changes between the image alone and this: a.py and b.py gone, c.py added
        let c = s.diff(&Tree::new(), &t);
        assert_eq!((c.n_added, c.n_deleted), (1, 2), "{:?} {:?}", c.added, c.deleted);
        let _ = fs::remove_dir_all(&d);
    }
}
