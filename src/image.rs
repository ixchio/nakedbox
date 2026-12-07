//! The box itself (a Linux kernel and its whole disk) lives inside this program.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

pub static KERNEL: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/image/bzImage"));
pub static INITRD_GZ: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/image/initramfs.cpio.gz"));

fn fnv(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for chunk in data.chunks(8) {
        for &b in chunk {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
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

/// Write the kernel and disk to the cache folder once, and return their paths.
pub fn ensure() -> Result<(PathBuf, PathBuf), String> {
    let tag = format!("{}-{:08x}", env!("CARGO_PKG_VERSION"), (fnv(KERNEL) ^ fnv(INITRD_GZ).rotate_left(17)) as u32);
    let dir = cache_dir().join(tag);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let k = dir.join("bzImage");
    let i = dir.join("initramfs.cpio");
    let isize = u32::from_le_bytes(INITRD_GZ[INITRD_GZ.len() - 4..].try_into().unwrap()) as u64;
    for (p, gz) in [(&k, false), (&i, true)] {
        let want = if gz { isize } else { KERNEL.len() as u64 };
        let ok = fs::metadata(p).map(|m| m.len() == want).unwrap_or(false);
        if !ok {
            let owned;
            let data: &[u8] = if gz {
                owned = gunzip(INITRD_GZ)?;
                &owned
            } else {
                KERNEL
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

/// Unpack the box's disk (a gzip file) once.
fn gunzip(d: &[u8]) -> Result<Vec<u8>, String> {
    if d.len() < 18 || d[0] != 0x1f || d[1] != 0x8b || d[2] != 8 {
        return Err("the built-in disk is damaged".into());
    }
    let flags = d[3];
    let mut i = 10;
    if flags & 4 != 0 {
        let n = u16::from_le_bytes([d[i], d[i + 1]]) as usize;
        i += 2 + n;
    }
    for bit in [8u8, 16] {
        if flags & bit != 0 {
            while i < d.len() && d[i] != 0 {
                i += 1;
            }
            i += 1;
        }
    }
    if flags & 2 != 0 {
        i += 2;
    }
    miniz_oxide::inflate::decompress_to_vec(&d[i..d.len() - 8]).map_err(|e| format!("cannot unpack the built-in disk: {e:?}"))
}
