//! Making an image's shared disk (in a short-lived "builder" box).
//!
//! The nakedbox host pulls an image (python:3.12, node:22 ...) from its registry, works out its
//! final files from all its layers, and sends them to a builder box as one stream on its line
//! (the virtio port). The builder writes them, with exact owners, modes and times, onto the new
//! image disk: the files under root/, the image's settings next to them in nb.json.
//!
//! The stream (all numbers little-endian):
//!   "NBX1"
//!   records: kind u8 (0 ends), mode u32, uid u32, gid u32, mtime i64, mtime_nsec u32, rdev u64,
//!            path (u16 length + bytes), link (u16 length + bytes),
//!            xattrs (u16 count, each: u8 name length + name, u32 value length + value),
//!            size u64 + that many bytes of contents (files only)
//!   kinds: 1 folder, 2 file, 3 symlink, 4 hard link, 5 char device, 6 block device, 7 fifo,
//!          8 the image's settings (nb.json)

use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{lchown, symlink, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const MAGIC: &[u8; 4] = b"NBX1";

struct Rd<R: Read> {
    r: R,
}

impl<R: Read> Rd<R> {
    fn n<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut b = [0u8; N];
        self.r.read_exact(&mut b)?;
        Ok(b)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.n::<1>()?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.n()?))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.n()?))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.n()?))
    }
    fn i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_le_bytes(self.n()?))
    }
    fn bytes(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut v = vec![0u8; n];
        self.r.read_exact(&mut v)?;
        Ok(v)
    }
}

/// A path inside the new disk: relative, and never stepping out of it.
fn safe(p: &[u8]) -> Result<PathBuf, String> {
    let s = String::from_utf8_lossy(p);
    if p.is_empty() || p[0] == b'/' || p.contains(&0) {
        return Err(format!("bad path in image: {s}"));
    }
    for c in p.split(|&b| b == b'/') {
        if c.is_empty() || c == b"." || c == b".." {
            return Err(format!("bad path in image: {s}"));
        }
    }
    Ok(PathBuf::from(OsStr::from_bytes(p)))
}

fn cpath(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap_or_default()
}

fn times(p: &Path, sec: i64, nsec: u32) {
    let ts = [libc::timespec { tv_sec: sec as _, tv_nsec: nsec as _ }, libc::timespec { tv_sec: sec as _, tv_nsec: nsec as _ }];
    let c = cpath(p);
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

fn chmod(p: &Path, mode: u32) {
    let c = cpath(p);
    unsafe {
        libc::chmod(c.as_ptr(), (mode & 0o7777) as libc::mode_t);
    }
}

pub struct Done {
    pub files: u64,
    pub bytes: u64,
}

/// Write every record of `src` under `dst` (the settings record goes to `settings`).
/// `progress` is told the bytes written so far.
pub fn unpack<R: Read>(src: R, dst: &Path, settings: &mut dyn FnMut(&[u8]) -> io::Result<()>, mut progress: impl FnMut(u64, u64)) -> Result<Done, String> {
    let mut rd = Rd { r: BufReader::with_capacity(1 << 20, src) };
    let magic = rd.n::<4>().map_err(|e| format!("reading the image: {e}"))?;
    if &magic != MAGIC {
        return Err("this is not an image stream from nakedbox".into());
    }
    let mut dirs: Vec<(PathBuf, u32, u32, u32, i64, u32)> = vec![];
    let mut done = Done { files: 0, bytes: 0 };
    let mut last = Instant::now();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let kind = rd.u8().map_err(|e| format!("reading the image: {e}"))?;
        if kind == 0 {
            break;
        }
        let rec = (|| -> io::Result<_> {
            let mode = rd.u32()?;
            let uid = rd.u32()?;
            let gid = rd.u32()?;
            let mt = rd.i64()?;
            let mn = rd.u32()?;
            let rdev = rd.u64()?;
            let pl = rd.u16()? as usize;
            let path = rd.bytes(pl)?;
            let ll = rd.u16()? as usize;
            let link = rd.bytes(ll)?;
            let nx = rd.u16()?;
            let mut xattrs = vec![];
            for _ in 0..nx {
                let n = rd.u8()? as usize;
                let name = rd.bytes(n)?;
                let v = rd.u32()? as usize;
                if v > 64 << 10 {
                    return Err(io::Error::other("xattr too big"));
                }
                xattrs.push((name, rd.bytes(v)?));
            }
            let size = rd.u64()?;
            Ok((mode, uid, gid, mt, mn, rdev, path, link, xattrs, size))
        })()
        .map_err(|e| format!("reading the image: {e}"))?;
        let (mode, uid, gid, mt, mn, rdev, path, link, xattrs, size) = rec;
        if kind == 8 {
            if size > 4 << 20 {
                return Err("the image's settings are too big".into());
            }
            let data = rd.bytes(size as usize).map_err(|e| format!("reading the image: {e}"))?;
            settings(&data).map_err(|e| format!("nb.json: {e}"))?;
            continue;
        }
        let rel = safe(&path)?;
        let p = dst.join(&rel);
        if let Some(up) = p.parent() {
            if !up.is_dir() {
                fs::create_dir_all(up).map_err(|e| format!("{}: {e}", up.display()))?;
            }
        }
        let fail = |e: io::Error| format!("{}: {e}", rel.display());
        match kind {
            1 => {
                if !p.is_dir() {
                    let _ = fs::remove_file(&p);
                    fs::create_dir(&p).map_err(fail)?;
                }
                dirs.push((p.clone(), mode, uid, gid, mt, mn));
            }
            2 => {
                if fs::symlink_metadata(&p).is_ok() {
                    let _ = fs::remove_file(&p);
                }
                let mut f = OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(0o600).open(&p).map_err(fail)?;
                let mut left = size;
                while left > 0 {
                    let want = left.min(buf.len() as u64) as usize;
                    rd.r.read_exact(&mut buf[..want]).map_err(|e| format!("reading the image: {e}"))?;
                    f.write_all(&buf[..want]).map_err(fail)?;
                    left -= want as u64;
                    done.bytes += want as u64;
                }
                unsafe {
                    libc::fchown(f.as_raw_fd(), uid, gid);
                    libc::fchmod(f.as_raw_fd(), (mode & 0o7777) as libc::mode_t);
                }
                drop(f);
                times(&p, mt, mn);
            }
            3 => {
                if fs::symlink_metadata(&p).is_ok() {
                    let _ = fs::remove_file(&p);
                }
                symlink(OsStr::from_bytes(&link), &p).map_err(fail)?;
                let _ = lchown(&p, Some(uid), Some(gid));
                times(&p, mt, mn);
            }
            4 => {
                let to = dst.join(safe(&link)?);
                if fs::symlink_metadata(&p).is_ok() {
                    let _ = fs::remove_file(&p);
                }
                fs::hard_link(&to, &p).map_err(fail)?;
            }
            5..=7 => {
                let ty = match kind {
                    5 => libc::S_IFCHR,
                    6 => libc::S_IFBLK,
                    _ => libc::S_IFIFO,
                };
                if fs::symlink_metadata(&p).is_ok() {
                    let _ = fs::remove_file(&p);
                }
                let c = cpath(&p);
                if unsafe { libc::mknod(c.as_ptr(), ty | (mode & 0o7777) as libc::mode_t, rdev as libc::dev_t) } != 0 {
                    return Err(fail(io::Error::last_os_error()));
                }
                let _ = lchown(&p, Some(uid), Some(gid));
                chmod(&p, mode);
                times(&p, mt, mn);
            }
            k => return Err(format!("unknown record kind {k} in the image stream")),
        }
        for (name, val) in xattrs {
            // only the attributes programs use; the box's own (trusted.*) are never taken from an image
            if name.starts_with(b"user.") || name == b"security.capability" {
                let (c, n) = (cpath(&p), CString::new(name).unwrap_or_default());
                unsafe {
                    libc::lsetxattr(c.as_ptr(), n.as_ptr(), val.as_ptr() as *const libc::c_void, val.len(), 0);
                }
            }
        }
        done.files += 1;
        if last.elapsed().as_millis() >= 500 {
            progress(done.bytes, done.files);
            last = Instant::now();
        }
    }
    // folders last, deepest first: writing into a folder changes its time
    dirs.sort_by(|a, b| b.0.cmp(&a.0));
    for (p, mode, uid, gid, mt, mn) in dirs {
        let _ = lchown(&p, Some(uid), Some(gid));
        chmod(&p, mode);
        times(&p, mt, mn);
    }
    progress(done.bytes, done.files);
    Ok(done)
}

/// Builder box: read the stream from nakedbox on `port`, write the image's files under
/// `dst`/root and its settings in `dst`/nb.json, and say how it went on the same port.
///
/// The files are written from inside the image's own root (chroot), so a link in the image
/// that points to /usr/bin means the image's /usr/bin, and nothing can land outside it.
pub fn build(port: &str, dst: &str) -> i32 {
    let dev = match OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(port) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("nakedboxd: {port}: {e}");
            return 1;
        }
    };
    crate::make_raw(dev.as_raw_fd());
    let mut out = match dev.try_clone() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("nakedboxd: {port}: {e}");
            return 1;
        }
    };
    let mut send = |v: serde_json::Value| {
        let _ = out.write_all(format!("{v}\n").as_bytes());
        let _ = out.flush();
    };
    let t0 = Instant::now();
    let res = (|| -> Result<Done, String> {
        let top = File::open(dst).map_err(|e| format!("{dst}: {e}"))?;
        let root = Path::new(dst).join("root");
        std::os::unix::fs::DirBuilderExt::mode(fs::DirBuilder::new().recursive(true), 0o755).create(&root).map_err(|e| format!("{}: {e}", root.display()))?;
        let r = cpath(&root);
        unsafe {
            if libc::chroot(r.as_ptr()) != 0 || libc::chdir(c"/".as_ptr()) != 0 {
                return Err(format!("chroot: {}", io::Error::last_os_error()));
            }
            libc::umask(0o022);
        }
        let mut settings = |data: &[u8]| -> io::Result<()> {
            let name = c"nb.json";
            let fd = unsafe { libc::openat(top.as_raw_fd(), name.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o644) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut f = unsafe { <File as std::os::unix::io::FromRawFd>::from_raw_fd(fd) };
            f.write_all(data)
        };
        send(serde_json::json!({"event": "building"}));
        let d = unpack(&dev, Path::new("/"), &mut settings, |_, _| {})?;
        unsafe {
            libc::syncfs(top.as_raw_fd());
        }
        Ok(d)
    })();
    match res {
        Ok(d) => {
            send(serde_json::json!({"event": "built", "ok": true, "files": d.files, "bytes": d.bytes, "ms": t0.elapsed().as_millis() as u64}));
            0
        }
        Err(e) => {
            send(serde_json::json!({"event": "built", "ok": false, "error": e}));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(out: &mut Vec<u8>, kind: u8, mode: u32, path: &str, link: &str, data: &[u8]) {
        out.push(kind);
        for v in [mode, 0, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&1_700_000_000i64.to_le_bytes());
        out.extend_from_slice(&5u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&(path.len() as u16).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(&(link.len() as u16).to_le_bytes());
        out.extend_from_slice(link.as_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(data);
    }

    #[test]
    fn unpacks_a_stream() {
        let d = std::env::temp_dir().join(format!("nb-unpack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let mut s = MAGIC.to_vec();
        rec(&mut s, 1, 0o755, "root", "", b"");
        rec(&mut s, 1, 0o700, "root/etc", "", b"");
        rec(&mut s, 2, 0o644, "root/etc/hello", "", b"hi there\n");
        rec(&mut s, 3, 0o777, "root/etc/link", "hello", b"");
        rec(&mut s, 4, 0o644, "root/etc/same", "root/etc/hello", b"");
        rec(&mut s, 2, 0o755, "root/usr/bin/tool", "", b"#!/bin/sh\n");
        s.push(0);
        let mut meta = vec![];
        let n = unpack(&s[..], &d, &mut |b: &[u8]| { meta.extend_from_slice(b); Ok(()) }, |_, _| {}).unwrap();
        assert_eq!(n.files, 6);
        assert_eq!(fs::read_to_string(d.join("root/etc/same")).unwrap(), "hi there\n");
        assert_eq!(fs::read_link(d.join("root/etc/link")).unwrap().to_str(), Some("hello"));
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(d.join("root/etc")).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(fs::metadata(d.join("root/usr/bin/tool")).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(fs::metadata(d.join("root/etc/hello")).unwrap().mtime(), 1_700_000_000);
        // nothing can step out of the disk
        let mut bad = MAGIC.to_vec();
        rec(&mut bad, 2, 0o644, "root/../../escape", "", b"x");
        bad.push(0);
        assert!(unpack(&bad[..], &d, &mut |_: &[u8]| Ok(()), |_, _| {}).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
