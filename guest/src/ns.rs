//! The agent's own view of the box.
//!
//! Every command an agent runs lives in one mount namespace of its own. In an image box that
//! view has the image as its root (python:3.12, node:22, ubuntu ...): the agent sees the image's
//! files with its own changes on top, and none of the box's own machinery. In a plain box it
//! sees the box as it is. Either way, a process belongs to the agent exactly when it lives in
//! that namespace, which is how a rewind finds the agent's background programs.

use serde_json::Value;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

/// The agent's namespace, kept alive by a bind mount.
pub const NS_FILE: &str = "/run/nb/agent.mnt";
/// An image box: the image with the box's own changes on top, as the agent sees it.
pub const ROOT: &str = "/nb/root";
/// An image box: the image's own settings, written next to its files when it was made.
pub const IMAGE_JSON: &str = "/nb/base/nb.json";

fn cs(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

fn err(what: &str) -> String {
    format!("{what}: {}", io::Error::last_os_error())
}

fn mount(src: &str, dst: &str, fstype: &str, flags: libc::c_ulong, data: &str) -> Result<(), String> {
    let (s, d, t, o) = (cs(src), cs(dst), cs(fstype), cs(data));
    let r = unsafe {
        libc::mount(
            if src.is_empty() { std::ptr::null() } else { s.as_ptr() },
            d.as_ptr(),
            if fstype.is_empty() { std::ptr::null() } else { t.as_ptr() },
            flags,
            if data.is_empty() { std::ptr::null() } else { o.as_ptr() as *const libc::c_void },
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(err(&format!("mount {dst}")))
    }
}

/// Make the agent's namespace (at boot, from init) and pin it at NS_FILE.
pub fn setup(image: bool) -> Result<(), String> {
    unsafe { libc::umask(0) };
    fs::create_dir_all("/run/nb").map_err(|e| format!("/run/nb: {e}"))?;
    File::create(NS_FILE).map_err(|e| format!("{NS_FILE}: {e}"))?;
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(err("pipe"));
    }
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(err("fork"));
    }
    if pid == 0 {
        unsafe { libc::close(fds[0]) };
        match enter_new(image) {
            Ok(()) => unsafe {
                libc::write(fds[1], b"1".as_ptr() as *const libc::c_void, 1);
                loop {
                    libc::pause();
                }
            },
            Err(e) => {
                eprintln!("nakedboxd: {e}");
                unsafe { libc::_exit(1) };
            }
        }
    }
    unsafe { libc::close(fds[1]) };
    let mut b = [0u8; 1];
    let n = unsafe { libc::read(fds[0], b.as_mut_ptr() as *mut libc::c_void, 1) };
    let res = if n == 1 {
        mount(&format!("/proc/{pid}/ns/mnt"), NS_FILE, "", libc::MS_BIND, "")
    } else {
        Err("could not make the agent's view of the box".into())
    };
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, std::ptr::null_mut(), 0);
    }
    res
}

/// In the new namespace: an image box's root becomes the image, with its own /proc, /sys and
/// a small /dev (no disks in it: the agent cannot touch the box's disks directly).
fn enter_new(image: bool) -> Result<(), String> {
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(err("unshare"));
    }
    mount("", "/", "", libc::MS_REC | libc::MS_PRIVATE, "")?;
    if !image {
        return Ok(());
    }
    let r = ROOT;
    for d in ["proc", "sys", "dev", "tmp"] {
        let p = format!("{r}/{d}");
        if fs::symlink_metadata(&p).map(|m| !m.is_dir()).unwrap_or(true) {
            let _ = fs::remove_file(&p);
            let _ = fs::create_dir(&p);
            if d == "tmp" {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o1777));
            }
        }
    }
    let nosuid = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    mount("proc", &format!("{r}/proc"), "proc", nosuid, "")?;
    mount("sysfs", &format!("{r}/sys"), "sysfs", nosuid | libc::MS_RDONLY, "")?;
    let dev = format!("{r}/dev");
    mount("tmpfs", &dev, "tmpfs", libc::MS_NOSUID | libc::MS_NOEXEC, "mode=755,size=1024k")?;
    for (name, major, minor) in [("null", 1, 3), ("zero", 1, 5), ("full", 1, 7), ("random", 1, 8), ("urandom", 1, 9), ("tty", 5, 0)] {
        let p = cs(&format!("{dev}/{name}"));
        unsafe { libc::mknod(p.as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(major, minor)) };
    }
    for d in ["pts", "shm"] {
        let _ = fs::create_dir(format!("{dev}/{d}"));
    }
    mount("devpts", &format!("{dev}/pts"), "devpts", libc::MS_NOSUID | libc::MS_NOEXEC, "newinstance,ptmxmode=0666,mode=0620,gid=5")?;
    mount("tmpfs", &format!("{dev}/shm"), "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, "mode=1777")?;
    for (name, to) in [("ptmx", "pts/ptmx"), ("fd", "/proc/self/fd"), ("stdin", "/proc/self/fd/0"), ("stdout", "/proc/self/fd/1"), ("stderr", "/proc/self/fd/2")] {
        let _ = symlink(to, format!("{dev}/{name}"));
    }
    // certificates to trust beyond the public ones (read now: the box's /run is out of sight soon)
    let extra = fs::read_to_string(EXTRA_CA).ok().filter(|p| p.contains("-----BEGIN CERTIFICATE-----"));
    let note = extra.as_ref().and_then(|_| File::create(CA_LIST).ok());
    // the image becomes the root (an initramfs root cannot be pivoted away, so it is covered)
    let root = cs(r);
    unsafe {
        if libc::chdir(root.as_ptr()) != 0 {
            return Err(err("chdir"));
        }
    }
    mount(".", "/", "", libc::MS_MOVE, "")?;
    let dot = cs(".");
    unsafe {
        if libc::chroot(dot.as_ptr()) != 0 {
            return Err(err("chroot"));
        }
        libc::chdir(cs("/").as_ptr());
    }
    if let (Some(pem), Some(mut note)) = (extra, note) {
        if let Some(list) = trust(&pem) {
            let _ = io::Write::write_all(&mut note, list.as_bytes());
        }
    }
    Ok(())
}

/// Extra certificates the door handed over (your computer trusts them: a company proxy that
/// looks inside https traffic signs with one).
pub const EXTRA_CA: &str = "/run/nb/ca.pem";
/// Which list of trusted certificates in the image now holds them too.
pub const CA_LIST: &str = "/run/nb/ca-list";
/// The extra certificates on their own, inside the image (Debian and Ubuntu keep local ones here,
/// so they stay trusted when the agent reinstalls the ca-certificates package).
pub const CA_OWN: &str = "/usr/local/share/ca-certificates/nakedbox-extra.crt";

/// Add the certificates to the image's own trusted list, wherever its kind of Linux keeps it,
/// so pip, npm, uv, git and curl trust them. Runs inside the image's root. Returns the list.
fn trust(pem: &str) -> Option<String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let pem = if pem.ends_with('\n') { pem.to_string() } else { format!("{pem}\n") };
    let write_new = |p: &str, text: &str| -> bool {
        if let Some(d) = std::path::Path::new(p).parent() {
            let _ = std::os::unix::fs::DirBuilderExt::mode(fs::DirBuilder::new().recursive(true), 0o755).create(d);
        }
        let _ = fs::remove_file(p);
        fs::OpenOptions::new().write(true).create_new(true).mode(0o644).custom_flags(libc::O_NOFOLLOW).open(p).and_then(|mut f| f.write_all(text.as_bytes())).is_ok()
    };
    write_new(CA_OWN, &pem);
    const LISTS: [&str; 4] = ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/ca-bundle.pem", "/etc/ssl/cert.pem"];
    let mut done: Vec<std::path::PathBuf> = vec![];
    let mut first = None;
    for l in LISTS {
        // a list may be a link to another (Alpine, Fedora): each real file once
        let Ok(real) = fs::canonicalize(l) else { continue };
        if !real.is_file() || done.contains(&real) {
            continue;
        }
        done.push(real.clone());
        first.get_or_insert(l);
        let have = fs::read_to_string(&real).unwrap_or_default();
        if !have.contains(pem.trim()) {
            let sep = if have.is_empty() || have.ends_with('\n') { "" } else { "\n" };
            let _ = fs::OpenOptions::new().append(true).open(&real).and_then(|mut f| f.write_all(format!("{sep}{pem}").as_bytes()));
        }
    }
    match first {
        Some(l) => Some(l.to_string()),
        // an image without any list (node:22-slim): start one
        None => write_new(LISTS[0], &pem).then(|| LISTS[0].to_string()),
    }
}

/// The namespace, to enter for each agent command, and its id.
pub fn open() -> Option<(File, u64)> {
    let f = File::open(NS_FILE).ok()?;
    let ino = fs::metadata(NS_FILE).ok()?.ino();
    Some((f, ino))
}

/// Which mount namespace a process lives in.
pub fn mnt_of(pid: u32) -> Option<u64> {
    let l = fs::read_link(format!("/proc/{pid}/ns/mnt")).ok()?;
    let s = l.to_str()?;
    s.strip_prefix("mnt:[")?.strip_suffix(']')?.parse().ok()
}

/// Enter the namespace (for this whole process: only for a fresh, single-threaded one).
pub fn enter(f: &File) -> Result<(), String> {
    use std::os::unix::io::AsRawFd;
    if unsafe { libc::setns(f.as_raw_fd(), libc::CLONE_NEWNS) } != 0 {
        return Err(err("setns"));
    }
    Ok(())
}

// ---------------------------------------------------------------- the image's settings

#[derive(Clone, Default, Debug)]
pub struct Image {
    /// the name it was asked for by, like python:3.12-slim
    pub name: String,
    pub digest: String,
    pub env: Vec<(String, String)>,
    pub workdir: String,
    pub user: String,
}

pub fn image() -> Option<Image> {
    let v: Value = serde_json::from_str(&fs::read_to_string(IMAGE_JSON).ok()?).ok()?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let env = v
        .get("env")
        .and_then(|e| e.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).filter_map(|x| x.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect())
        .unwrap_or_default();
    Some(Image { name: s("name"), digest: s("digest"), env, workdir: s("workdir"), user: s("user") })
}

// ---------------------------------------------------------------- users

#[derive(Clone, Debug)]
pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub home: String,
}

impl User {
    pub fn root() -> User {
        User { name: "root".into(), uid: 0, gid: 0, groups: vec![0], home: "/root".into() }
    }
}

/// The user an image asks for ("", "node", "1000", "app:staff", "1000:1000"), looked up in the
/// image's own /etc/passwd and /etc/group.
pub fn user(root: &str, spec: &str) -> User {
    let passwd = fs::read_to_string(format!("{root}/etc/passwd")).unwrap_or_default();
    let group = fs::read_to_string(format!("{root}/etc/group")).unwrap_or_default();
    let (u, g) = match spec.split_once(':') {
        Some((u, g)) => (u.trim(), Some(g.trim())),
        None => (spec.trim(), None),
    };
    let u = if u.is_empty() { "0" } else { u };
    let entry = passwd.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f.len() >= 7 && (f[0] == u || f[2] == u));
    let mut me = match entry {
        Some(f) => User {
            name: f[0].to_string(),
            uid: f[2].parse().unwrap_or(0),
            gid: f[3].parse().unwrap_or(0),
            groups: vec![],
            home: f[5].to_string(),
        },
        None => {
            let uid = u.parse().unwrap_or(0);
            User { name: if uid == 0 { "root".into() } else { u.to_string() }, uid, gid: uid, groups: vec![], home: if uid == 0 { "/root".into() } else { "/".into() } }
        }
    };
    if let Some(g) = g.filter(|g| !g.is_empty()) {
        me.gid = group
            .lines()
            .map(|l| l.split(':').collect::<Vec<_>>())
            .find(|f| f.len() >= 3 && (f[0] == g || f[2] == g))
            .and_then(|f| f[2].parse().ok())
            .or_else(|| g.parse().ok())
            .unwrap_or(me.gid);
    }
    me.groups.push(me.gid);
    for l in group.lines() {
        let f: Vec<&str> = l.split(':').collect();
        if f.len() >= 4 && f[3].split(',').any(|m| m == me.name) {
            if let Ok(gid) = f[2].parse::<u32>() {
                if !me.groups.contains(&gid) {
                    me.groups.push(gid);
                }
            }
        }
    }
    if me.home.is_empty() {
        me.home = "/".into();
    }
    me
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_from_an_image() {
        let d = std::env::temp_dir().join(format!("nb-ns-{}", std::process::id()));
        fs::create_dir_all(d.join("etc")).unwrap();
        fs::write(d.join("etc/passwd"), "root:x:0:0:root:/root:/bin/bash\nnode:x:1000:1000::/home/node:/bin/bash\n").unwrap();
        fs::write(d.join("etc/group"), "root:x:0:\nnode:x:1000:\nstaff:x:50:node\n").unwrap();
        let r = d.to_str().unwrap();
        let u = user(r, "");
        assert_eq!((u.uid, u.gid, u.home.as_str()), (0, 0, "/root"));
        let u = user(r, "node");
        assert_eq!((u.uid, u.gid, u.home.as_str()), (1000, 1000, "/home/node"));
        assert!(u.groups.contains(&50));
        let u = user(r, "1000:50");
        assert_eq!((u.uid, u.gid), (1000, 50));
        let u = user(r, "4242");
        assert_eq!((u.uid, u.gid), (4242, 4242));
        let _ = fs::remove_dir_all(&d);
    }
}
