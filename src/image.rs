//! The box itself (a 64-bit Linux kernel and its whole first disk) lives inside this program,
//! built for the kind of computer this program runs on: Intel/AMD (x86_64) or ARM (aarch64,
//! Apple silicon Macs too).

use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::PathBuf;

#[cfg(target_arch = "x86_64")]
mod built_in {
    pub static KERNEL: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/image/x86_64/kernel"));
    pub static INITRD_GZ: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/image/x86_64/initramfs.cpio.gz"));
}
#[cfg(target_arch = "aarch64")]
mod built_in {
    pub static KERNEL: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/image/aarch64/kernel"));
    pub static INITRD_GZ: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/image/aarch64/initramfs.cpio.gz"));
}
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("nakedbox runs on x86_64 and aarch64 computers");

pub use built_in::{INITRD_GZ, KERNEL};

/// The box's kind of computer, as Linux and OCI images name it.
pub const ARCH: &str = if cfg!(target_arch = "x86_64") { "x86_64" } else { "aarch64" };
/// The same, as registries name it in image indexes.
pub const OCI_ARCH: &str = if cfg!(target_arch = "x86_64") { "amd64" } else { "arm64" };

fn fnv(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn cache_dir() -> PathBuf {
    if let Some(x) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(x).join("nakedbox");
    }
    home().join(".cache").join("nakedbox")
}

/// Make a folder that only you can open (boxes' disks, recordings and pulled images live in
/// such folders). One that an older nakedbox left open to others is closed.
pub fn private_dir(d: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
    let md = fs::metadata(d)?;
    if md.mode() & 0o077 != 0 && md.uid() == unsafe { libc::getuid() } {
        fs::set_permissions(d, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Wait until this lock file is free, and hold it until what comes back is dropped.
pub fn lock(p: &std::path::Path) -> Result<fs::File, String> {
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) };
    Ok(f)
}

/// Write the kernel and disk to the cache folder once (unpacked, so a box starts without
/// unpacking anything), and return their paths.
pub fn ensure() -> Result<(PathBuf, PathBuf), String> {
    let tag = format!("{}-{ARCH}-{:08x}", env!("CARGO_PKG_VERSION"), (fnv(KERNEL) ^ fnv(INITRD_GZ).rotate_left(17)) as u32);
    let dir = cache_dir().join(tag);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let k = dir.join("kernel");
    let i = dir.join("initramfs.cpio");
    // an ARM kernel comes gzipped (an x86 one unpacks itself)
    let kgz = KERNEL.starts_with(&[0x1f, 0x8b]);
    for (p, src, gz) in [(&k, KERNEL, kgz), (&i, INITRD_GZ, true)] {
        let want = if gz { gz_size(src) } else { src.len() as u64 };
        let there = || fs::metadata(p).map(|m| m.len() == want).unwrap_or(false);
        if there() {
            continue;
        }
        // Many boxes may start for the first time at once. One of them writes the file and the
        // others wait for it: the jail lets a box's QEMU open this very file, so a good one must
        // never be replaced by another, not even by its twin.
        let _one_at_a_time = lock(&dir.join(".lock"))?;
        if !there() {
            let owned;
            let data: &[u8] = if gz {
                owned = gunzip(src)?;
                &owned
            } else {
                src
            };
            let tmp = p.with_extension(format!("tmp{}", std::process::id()));
            let mut f = fs::File::create(&tmp).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
            f.write_all(data).map_err(|e| e.to_string())?;
            drop(f);
            fs::rename(&tmp, p).map_err(|e| e.to_string())?;
        }
    }
    Ok((k, i))
}

/// The unpacked size a gzip file says it has (its last 4 bytes).
fn gz_size(d: &[u8]) -> u64 {
    u32::from_le_bytes(d[d.len() - 4..].try_into().unwrap()) as u64
}

/// Unpack a built-in gzip file.
fn gunzip(d: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(gz_size(d) as usize);
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(d), &mut out).map_err(|e| format!("cannot unpack the built-in box: {e}"))?;
    Ok(out)
}
