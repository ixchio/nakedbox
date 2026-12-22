//! An image's layers, flattened: the files a box sees once every layer is applied, as one
//! stream for a builder box to write onto the image's shared disk.
//!
//! Two passes over the layers. The first reads only the headers and works out the final tree
//! (later layers replace files, `.wh.NAME` deletes NAME below it, `.wh..wh..opq` empties a
//! folder below it). The second sends each final entry with its contents, in layer order.
//!
//! The stream (all numbers little-endian; nakedboxd's unpack.rs reads it):
//!   "NBX1"
//!   records: kind u8 (0 ends), mode u32, uid u32, gid u32, mtime i64, mtime_nsec u32, rdev u64,
//!            path (u16 length + bytes), link (u16 length + bytes),
//!            xattrs (u16 count, each: u8 name length + name, u32 value length + value),
//!            size u64 + that many bytes of contents (files and the settings record)
//!   kinds: 1 folder, 2 file, 3 symlink, 4 hard link, 5 char device, 6 block device, 7 fifo,
//!          8 the image's settings (nb.json, kept next to its files)

use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

pub const MAGIC: &[u8; 4] = b"NBX1";

pub const DIR: u8 = 1;
pub const FILE: u8 = 2;
pub const SYMLINK: u8 = 3;
pub const HARDLINK: u8 = 4;
pub const CHR: u8 = 5;
pub const BLK: u8 = 6;
pub const FIFO: u8 = 7;
pub const SETTINGS: u8 = 8;

/// How a layer is packed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Packing {
    Gzip,
    Zstd,
    Plain,
}

impl Packing {
    pub fn of(media_type: &str) -> Result<Packing, String> {
        if media_type.ends_with("gzip") {
            Ok(Packing::Gzip)
        } else if media_type.ends_with("zstd") {
            Ok(Packing::Zstd)
        } else if media_type.ends_with(".tar") || media_type.ends_with("tar") {
            Ok(Packing::Plain)
        } else {
            Err(format!("layers of type {media_type} are not supported"))
        }
    }
}

/// A layer file, unpacked as it is read. The packing is checked by its first bytes too (some
/// registries say gzip for a plain tar).
pub fn open_layer(path: &Path, said: Packing) -> Result<Box<dyn Read>, String> {
    let mut f = BufReader::with_capacity(1 << 20, File::open(path).map_err(|e| format!("{}: {e}", path.display()))?);
    let head = {
        f.fill_buf().map_err(|e| e.to_string())?.get(..4).map(|b| b.to_vec()).unwrap_or_default()
    };
    let packing = if head.starts_with(&[0x1f, 0x8b]) {
        Packing::Gzip
    } else if head == [0x28, 0xb5, 0x2f, 0xfd] {
        Packing::Zstd
    } else if said == Packing::Plain || !head.is_empty() {
        Packing::Plain
    } else {
        said
    };
    Ok(match packing {
        Packing::Gzip => Box::new(BufReader::with_capacity(1 << 20, flate2::read::MultiGzDecoder::new(f))),
        Packing::Zstd => Box::new(BufReader::with_capacity(1 << 20, Zstd { r: f, frame: FrameDecoder::new(), open: false })),
        Packing::Plain => Box::new(f),
    })
}

/// A zstd file, every frame of it. Podman and buildah give each file in a layer a frame of its
/// own, with notes for themselves in between ("zstd:chunked"), so one frame is not the layer.
struct Zstd<R: BufRead> {
    r: R,
    frame: FrameDecoder,
    /// we are inside a frame
    open: bool,
}

impl<R: BufRead> Read for Zstd<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bad = |e: FrameDecoderError| io::Error::other(format!("zstd: {e}"));
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.open {
                while self.frame.can_collect() == 0 && !self.frame.is_finished() {
                    self.frame.decode_blocks(&mut self.r, BlockDecodingStrategy::UptoBlocks(1)).map_err(bad)?;
                }
                let n = self.frame.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                self.open = false;
            }
            if self.r.fill_buf()?.is_empty() {
                return Ok(0);
            }
            match self.frame.reset(&mut self.r) {
                Ok(()) => self.open = true,
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame { length, .. })) => {
                    if io::copy(&mut (&mut self.r).take(length as u64), &mut io::sink())? < length as u64 {
                        return Err(cut_off());
                    }
                }
                Err(e) => return Err(bad(e)),
            }
        }
    }
}

// ------------------------------------------------------------------ reading tar

#[derive(Clone, Debug, Default)]
pub struct Header {
    pub path: Vec<u8>,
    pub link: Vec<u8>,
    pub kind: u8,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub rdev: u64,
    pub size: u64,
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

fn octal(b: &[u8]) -> u64 {
    if b.first().map(|c| c & 0x80 != 0).unwrap_or(false) {
        // base-256, for numbers too big for octal
        let mut v: u64 = (b[0] & 0x7f) as u64;
        for &c in &b[1..] {
            v = v.wrapping_shl(8) | c as u64;
        }
        return v;
    }
    let s: String = b.iter().take_while(|&&c| c != 0).map(|&c| c as char).collect();
    u64::from_str_radix(s.trim(), 8).unwrap_or(0)
}

fn cstr(b: &[u8]) -> Vec<u8> {
    b.iter().take_while(|&&c| c != 0).copied().collect()
}

// Limits on what an image may hold. They are far above any real image, and low enough that a
// made-up one cannot use up this computer's memory while its layers are read.
const MAX_FILES: u64 = 3_000_000;
const MAX_NAMES: u64 = 512 << 20;
const MAX_PATH: usize = 4096;
const MAX_EXTRA: u64 = 32 << 20;
const MAX_SIZE: u64 = 1 << 42;

pub struct TarReader<R: Read> {
    r: R,
    /// bytes of the current entry's contents not read yet, then its padding
    left: u64,
    pad: u64,
    done: bool,
}

fn cut_off() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "it ends too early (the image is damaged)")
}

impl<R: Read> TarReader<R> {
    pub fn new(r: R) -> Self {
        TarReader { r, left: 0, pad: 0, done: false }
    }

    fn skip(&mut self, mut n: u64) -> io::Result<()> {
        let mut b = [0u8; 16384];
        while n > 0 {
            let k = n.min(b.len() as u64) as usize;
            self.r.read_exact(&mut b[..k]).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { cut_off() } else { e })?;
            n -= k as u64;
        }
        Ok(())
    }

    /// The next 512-byte header. False when the layer ends here, between two entries.
    fn header(&mut self, h: &mut [u8; 512]) -> io::Result<bool> {
        let mut n = 0;
        while n < h.len() {
            match self.r.read(&mut h[n..]) {
                Ok(0) if n == 0 => return Ok(false),
                Ok(0) => return Err(cut_off()),
                Ok(k) => n += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // (the unpacker says this when a compressed layer stops halfway)
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(cut_off()),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn read_all(&mut self, n: u64) -> io::Result<Vec<u8>> {
        if n > 16 << 20 {
            return Err(io::Error::other("tar: extended header too big"));
        }
        let mut v = vec![0u8; n as usize];
        self.r.read_exact(&mut v)?;
        self.skip((512 - n % 512) % 512)?;
        Ok(v)
    }

    /// The next entry (its contents are read with `data`, or skipped by the next call).
    pub fn next_entry(&mut self) -> io::Result<Option<Header>> {
        if self.done {
            return Ok(None);
        }
        let (l, p) = (self.left, self.pad);
        self.skip(l + p)?;
        self.left = 0;
        self.pad = 0;
        let mut long_name: Option<Vec<u8>> = None;
        let mut long_link: Option<Vec<u8>> = None;
        let mut pax: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
        let mut extra = 0u64;
        loop {
            let mut h = [0u8; 512];
            if !self.header(&mut h)? || h.iter().all(|&b| b == 0) {
                self.done = true;
                return Ok(None);
            }
            let size = octal(&h[124..136]);
            let flag = h[156];
            if size > MAX_SIZE {
                return Err(io::Error::other("tar: a file with an impossible size"));
            }
            if matches!(flag, b'L' | b'K' | b'x' | b'X' | b'g') {
                extra += size + 512;
                if extra > MAX_EXTRA {
                    return Err(io::Error::other("tar: too many extended headers"));
                }
            }
            match flag {
                b'L' => {
                    long_name = Some(cstr(&self.read_all(size)?));
                    continue;
                }
                b'K' => {
                    long_link = Some(cstr(&self.read_all(size)?));
                    continue;
                }
                b'x' | b'X' => {
                    let data = self.read_all(size)?;
                    parse_pax(&data, &mut pax);
                    continue;
                }
                b'g' => {
                    self.read_all(size)?;
                    continue;
                }
                _ => {}
            }
            let ustar = &h[257..262] == b"ustar";
            let mut name = cstr(&h[0..100]);
            if ustar && h[345] != 0 {
                let mut pre = cstr(&h[345..500]);
                pre.push(b'/');
                pre.extend_from_slice(&name);
                name = pre;
            }
            let mut hd = Header {
                path: long_name.take().unwrap_or(name),
                link: long_link.take().unwrap_or_else(|| cstr(&h[157..257])),
                kind: 0,
                mode: (octal(&h[100..108]) & 0o7777) as u32,
                uid: octal(&h[108..116]) as u32,
                gid: octal(&h[116..124]) as u32,
                mtime: octal(&h[136..148]) as i64,
                mtime_nsec: 0,
                rdev: 0,
                size,
                xattrs: vec![],
            };
            let (maj, min) = (octal(&h[329..337]), octal(&h[337..345]));
            hd.rdev = libc_makedev(maj, min);
            for (k, v) in pax.drain() {
                let vs = || String::from_utf8_lossy(&v).trim().to_string();
                match k.as_slice() {
                    b"path" => hd.path = v.clone(),
                    b"linkpath" => hd.link = v.clone(),
                    b"size" => hd.size = vs().parse().unwrap_or(hd.size),
                    b"uid" => hd.uid = vs().parse().unwrap_or(hd.uid),
                    b"gid" => hd.gid = vs().parse().unwrap_or(hd.gid),
                    b"mtime" => {
                        let t = vs();
                        let (s, f) = t.split_once('.').unwrap_or((&t, ""));
                        hd.mtime = s.parse().unwrap_or(hd.mtime);
                        let f: String = f.chars().chain(std::iter::repeat('0')).take(9).collect();
                        hd.mtime_nsec = f.parse().unwrap_or(0);
                    }
                    _ => {
                        if let Some(name) = k.strip_prefix(b"SCHILY.xattr.") {
                            hd.xattrs.push((name.to_vec(), v.clone()));
                        }
                    }
                }
            }
            if hd.size > MAX_SIZE {
                return Err(io::Error::other("tar: a file with an impossible size"));
            }
            hd.kind = match flag {
                b'0' | 0 | b'7' => FILE,
                b'1' => HARDLINK,
                b'2' => SYMLINK,
                b'3' => CHR,
                b'4' => BLK,
                b'5' => DIR,
                b'6' => FIFO,
                // GNU sparse files and other rarities: their bytes are skipped
                _ => 0,
            };
            // an old-style name ending in / is a folder
            if hd.kind == FILE && hd.path.ends_with(b"/") {
                hd.kind = DIR;
            }
            let data = if matches!(hd.kind, FILE | 0) { hd.size } else { 0 };
            if hd.kind != FILE && hd.kind != 0 {
                // folders, links and devices carry no contents (skip any the header claims)
                self.left = hd.size;
                hd.size = 0;
            } else {
                self.left = data;
            }
            self.pad = (512 - self.left % 512) % 512;
            return Ok(Some(hd));
        }
    }

    /// The current entry's contents.
    pub fn data(&mut self) -> impl Read + '_ {
        let n = self.left;
        self.left = 0;
        (&mut self.r).take(n)
    }
}

fn libc_makedev(maj: u64, min: u64) -> u64 {
    // Linux's encoding (what the box's kernel expects)
    ((maj & 0xfffff000) << 32) | ((maj & 0xfff) << 8) | ((min & 0xffffff00) << 12) | (min & 0xff)
}

fn parse_pax(d: &[u8], out: &mut HashMap<Vec<u8>, Vec<u8>>) {
    let mut i = 0;
    while i < d.len() {
        let Some(sp) = d[i..].iter().position(|&b| b == b' ') else { break };
        let len: usize = std::str::from_utf8(&d[i..i + sp]).ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        if len == 0 || i + len > d.len() {
            break;
        }
        let rec = &d[i + sp + 1..i + len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(eq) = rec.iter().position(|&b| b == b'=') {
            out.insert(rec[..eq].to_vec(), rec[eq + 1..].to_vec());
        }
        i += len;
    }
}

/// A path inside the image: relative, with no . or .. parts. None for the image's top folder,
/// Err for a path that steps outside.
pub fn clean(p: &[u8]) -> Result<Option<Vec<u8>>, ()> {
    if p.len() > MAX_PATH {
        return Err(());
    }
    let mut out: Vec<u8> = Vec::with_capacity(p.len());
    for c in p.split(|&b| b == b'/') {
        match c {
            b"" | b"." => continue,
            b".." => return Err(()),
            _ => {
                if c.contains(&0) {
                    return Err(());
                }
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(c);
            }
        }
    }
    Ok((!out.is_empty()).then_some(out))
}

// ------------------------------------------------------------------ the final tree

#[derive(Clone, Debug)]
pub struct Final {
    pub layer: usize,
    pub seq: u64,
    pub kind: u8,
    pub size: u64,
    pub link: Vec<u8>,
}

#[derive(Default)]
pub struct Tree {
    pub map: BTreeMap<Vec<u8>, Final>,
    /// entries skipped because they would step outside the image, or are not supported
    pub skipped: u64,
    /// how many bytes of names went in
    names: u64,
}

fn under(p: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut lo = p.to_vec();
    lo.push(b'/');
    let mut hi = p.to_vec();
    hi.push(b'/' + 1);
    (lo, hi)
}

impl Tree {
    fn remove_below(&mut self, p: &[u8], below_layer: usize, and_itself: bool) {
        let (lo, hi) = under(p);
        let gone: Vec<Vec<u8>> = self.map.range(lo..hi).filter(|(_, f)| f.layer < below_layer).map(|(k, _)| k.clone()).collect();
        for k in gone {
            self.map.remove(&k);
        }
        if and_itself && self.map.get(p).map(|f| f.layer < below_layer).unwrap_or(false) {
            self.map.remove(p);
        }
    }

    /// Apply one entry of layer `layer`.
    pub fn apply(&mut self, layer: usize, seq: u64, h: &Header) {
        let p = match clean(&h.path) {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(()) => {
                self.skipped += 1;
                return;
            }
        };
        let (dir, base) = match p.iter().rposition(|&b| b == b'/') {
            Some(i) => (&p[..i], &p[i + 1..]),
            None => (&p[..0], &p[..]),
        };
        if let Some(name) = base.strip_prefix(b".wh.") {
            if name == b".wh..opq" {
                // an opaque folder: nothing from the layers below shows through
                self.remove_below(dir, layer, false);
            } else if !name.starts_with(b".wh.") {
                let mut t = dir.to_vec();
                if !t.is_empty() {
                    t.push(b'/');
                }
                t.extend_from_slice(name);
                self.remove_below(&t, layer, true);
            }
            return;
        }
        if h.kind == 0 {
            self.skipped += 1;
            return;
        }
        let link = if h.kind == HARDLINK {
            match clean(&h.link) {
                Ok(Some(l)) => l,
                _ => {
                    self.skipped += 1;
                    return;
                }
            }
        } else if h.link.len() > MAX_PATH {
            self.skipped += 1;
            return;
        } else {
            h.link.clone()
        };
        self.names += (p.len() + link.len()) as u64;
        if let Some(old) = self.map.get(&p) {
            if old.kind == DIR && h.kind != DIR {
                // a folder replaced by a file takes everything in it along
                let (lo, hi) = under(&p);
                let gone: Vec<Vec<u8>> = self.map.range(lo..hi).map(|(k, _)| k.clone()).collect();
                for k in gone {
                    self.map.remove(&k);
                }
            }
        }
        self.map.insert(p, Final { layer, seq, kind: h.kind, size: h.size, link });
    }

    /// Hard links whose target is gone or replaced by the time the image is done: they are
    /// sent as files (with the target's contents as of their own layer).
    pub fn copies_needed(&self) -> HashSet<(usize, Vec<u8>)> {
        let mut need = HashSet::new();
        for f in self.map.values() {
            if f.kind != HARDLINK {
                continue;
            }
            let ok = self.map.get(&f.link).map(|t| t.kind == FILE && t.layer == f.layer && t.seq < f.seq).unwrap_or(false);
            if !ok {
                need.insert((f.layer, f.link.clone()));
            }
        }
        need
    }

    /// The disk the image needs (MB) and one inode per how many bytes, with room to spare.
    /// The disk file is sparse: room not written takes no space on your computer.
    pub fn disk_plan(&self) -> (u64, u64, u64) {
        let blk = 4096u64;
        let mut blocks = 0u64;
        let mut files = 0u64;
        let mut bytes = 0u64;
        let mut entries_in: HashMap<&[u8], (u64, u64)> = HashMap::new();
        for (p, f) in &self.map {
            files += 1;
            let size = if f.kind == HARDLINK { 0 } else { f.size };
            bytes += size;
            let b = size.div_ceil(blk);
            // the blocks that list a big file's blocks
            blocks += b + if b > 12 { b.div_ceil(1024) + 1 } else { 0 };
            if f.kind == SYMLINK && f.link.len() > 59 {
                blocks += 1;
            }
            let parent = p.iter().rposition(|&c| c == b'/').map(|i| &p[..i]).unwrap_or(&[]);
            let e = entries_in.entry(parent).or_default();
            e.0 += 1;
            e.1 += 8 + (p.len() as u64).div_ceil(4) * 4;
        }
        for (_, (_, dir_bytes)) in entries_in {
            blocks += dir_bytes.div_ceil(blk).max(1);
        }
        let inodes = files + files / 8 + 2048;
        let data = blocks * blk;
        let mut total = data + data / 16 + inodes * 256 + (64 << 20);
        total = total.max(inodes * blk * 2);
        let mb = total.div_ceil(1 << 20);
        let ratio = ((mb << 20) / inodes).clamp(blk, 4 << 20);
        let _ = bytes;
        (mb, ratio, files)
    }
}

// ------------------------------------------------------------------ writing the stream

pub struct Writer<W: Write> {
    pub w: W,
    pub sent: u64,
}

impl<W: Write> Writer<W> {
    pub fn new(mut w: W) -> io::Result<Self> {
        w.write_all(MAGIC)?;
        Ok(Writer { w, sent: 4 })
    }

    fn put(&mut self, b: &[u8]) -> io::Result<()> {
        self.w.write_all(b)?;
        self.sent += b.len() as u64;
        Ok(())
    }

    /// One record's header (contents, if any, follow with `put_data`).
    pub fn record(&mut self, kind: u8, h: &Header, path: &[u8], link: &[u8], size: u64) -> io::Result<()> {
        if path.len() > u16::MAX as usize || link.len() > u16::MAX as usize {
            return Err(io::Error::other("name too long"));
        }
        let mut b = Vec::with_capacity(64 + path.len() + link.len());
        b.push(kind);
        b.extend_from_slice(&h.mode.to_le_bytes());
        b.extend_from_slice(&h.uid.to_le_bytes());
        b.extend_from_slice(&h.gid.to_le_bytes());
        b.extend_from_slice(&h.mtime.to_le_bytes());
        b.extend_from_slice(&h.mtime_nsec.to_le_bytes());
        b.extend_from_slice(&h.rdev.to_le_bytes());
        b.extend_from_slice(&(path.len() as u16).to_le_bytes());
        b.extend_from_slice(path);
        b.extend_from_slice(&(link.len() as u16).to_le_bytes());
        b.extend_from_slice(link);
        // only the attributes programs use (file capabilities, user.*)
        let xs: Vec<&(Vec<u8>, Vec<u8>)> = h
            .xattrs
            .iter()
            .filter(|(n, v)| (n.starts_with(b"user.") || n == b"security.capability") && n.len() < 256 && v.len() <= 64 << 10)
            .collect();
        b.extend_from_slice(&(xs.len() as u16).to_le_bytes());
        for (n, v) in xs {
            b.push(n.len() as u8);
            b.extend_from_slice(n);
            b.extend_from_slice(&(v.len() as u32).to_le_bytes());
            b.extend_from_slice(v);
        }
        b.extend_from_slice(&size.to_le_bytes());
        self.put(&b)
    }

    pub fn put_data(&mut self, r: &mut dyn Read, size: u64) -> io::Result<()> {
        let mut buf = vec![0u8; 256 << 10];
        let mut left = size;
        while left > 0 {
            let k = left.min(buf.len() as u64) as usize;
            r.read_exact(&mut buf[..k])?;
            self.put(&buf[..k])?;
            left -= k as u64;
        }
        Ok(())
    }

    pub fn settings(&mut self, json: &[u8]) -> io::Result<()> {
        let h = Header { mode: 0o644, ..Default::default() };
        self.record(SETTINGS, &h, b"nb.json", b"", json.len() as u64)?;
        self.put(json)
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.put(&[0])?;
        self.w.flush()?;
        Ok(self.w)
    }
}

/// Pass 1: the final tree of these layers.
pub fn plan(layers: &[(std::path::PathBuf, Packing)]) -> Result<Tree, String> {
    let mut t = Tree::default();
    let mut entries = 0u64;
    for (i, (p, pk)) in layers.iter().enumerate() {
        let mut tr = TarReader::new(open_layer(p, *pk)?);
        let mut seq = 0u64;
        while let Some(h) = tr.next_entry().map_err(|e| format!("layer {}: {e}", i + 1))? {
            t.apply(i, seq, &h);
            seq += 1;
            entries += 1;
            if entries > MAX_FILES || t.names > MAX_NAMES {
                return Err(format!("layer {}: more files than any real image has (the limit is {MAX_FILES})", i + 1));
            }
        }
    }
    Ok(t)
}

/// Pass 2: send every final entry. `tick` hears the bytes sent so far.
pub fn send<W: Write>(layers: &[(std::path::PathBuf, Packing)], t: &Tree, settings: &[u8], out: W, tmp: &Path, mut tick: impl FnMut(u64)) -> Result<W, String> {
    let io = |e: io::Error| format!("sending the image: {e}");
    let mut w = Writer::new(out).map_err(io)?;
    w.settings(settings).map_err(io)?;
    let need = t.copies_needed();
    for (i, (p, pk)) in layers.iter().enumerate() {
        let mut tr = TarReader::new(open_layer(p, *pk)?);
        let mut seq = 0u64;
        // contents kept for hard links that become files (their target changes later)
        let mut kept: HashMap<Vec<u8>, (Header, std::path::PathBuf)> = HashMap::new();
        while let Some(h) = tr.next_entry().map_err(|e| format!("layer {}: {e}", i + 1))? {
            let s = seq;
            seq += 1;
            let Ok(Some(path)) = clean(&h.path) else { continue };
            if h.kind == FILE && need.contains(&(i, path.clone())) {
                let kp = tmp.join(format!("link-{i}-{s}"));
                let mut f = File::create(&kp).map_err(io)?;
                io::copy(&mut tr.data(), &mut f).map_err(io)?;
                kept.insert(path.clone(), (h.clone(), kp));
            }
            let Some(fin) = t.map.get(&path) else { continue };
            if fin.layer != i || fin.seq != s {
                continue;
            }
            match h.kind {
                FILE => {
                    if let Some((_, kp)) = kept.get(&path) {
                        // its contents went to the side just now
                        w.record(FILE, &h, &path, b"", h.size).map_err(io)?;
                        w.put_data(&mut File::open(kp).map_err(io)?, h.size).map_err(io)?;
                    } else {
                        w.record(FILE, &h, &path, b"", h.size).map_err(io)?;
                        w.put_data(&mut tr.data(), h.size).map_err(io)?;
                    }
                }
                HARDLINK => {
                    if need.contains(&(i, fin.link.clone())) {
                        match kept.get(&fin.link) {
                            Some((th, kp)) => {
                                let size = std::fs::metadata(kp).map(|m| m.len()).unwrap_or(0);
                                w.record(FILE, th, &path, b"", size).map_err(io)?;
                                w.put_data(&mut File::open(kp).map_err(io)?, size).map_err(io)?;
                            }
                            None => continue,
                        }
                    } else {
                        w.record(HARDLINK, &h, &path, &fin.link, 0).map_err(io)?;
                    }
                }
                k => w.record(k, &h, &path, &h.link, 0).map_err(io)?,
            }
            tick(w.sent);
        }
        for (_, (_, kp)) in kept {
            let _ = std::fs::remove_file(kp);
        }
    }
    w.finish().map_err(io)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr(name: &str, flag: u8, size: usize, link: &str) -> Vec<u8> {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        let o = |v: u64, w: usize| format!("{:0w$o}\0", v, w = w - 1);
        h[100..108].copy_from_slice(o(0o644, 8).as_bytes());
        h[108..116].copy_from_slice(o(0, 8).as_bytes());
        h[116..124].copy_from_slice(o(0, 8).as_bytes());
        h[124..136].copy_from_slice(o(size as u64, 12).as_bytes());
        h[136..148].copy_from_slice(o(1_700_000_000, 12).as_bytes());
        h[156] = flag;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h.to_vec()
    }

    fn tar(entries: &[(&str, u8, &str, &str)]) -> Vec<u8> {
        let mut out = vec![];
        for (name, flag, data, link) in entries {
            out.extend(hdr(name, *flag, data.len(), link));
            out.extend_from_slice(data.as_bytes());
            out.extend(vec![0u8; (512 - data.len() % 512) % 512]);
        }
        out.extend(vec![0u8; 1024]);
        out
    }

    const ZSTD: [u8; 6] = [0x28, 0xb5, 0x2f, 0xfd, 0, 0x38]; // a frame's start: 128 KB window

    fn block(kind: usize, size: usize, last: bool) -> [u8; 3] {
        let v = (size << 3 | kind << 1 | last as usize).to_le_bytes();
        [v[0], v[1], v[2]]
    }

    fn frame(data: &[u8]) -> Vec<u8> {
        [&ZSTD[..], &block(0, data.len(), true), data].concat()
    }

    fn unzstd(data: &[u8]) -> io::Result<u64> {
        let mut r = Zstd { r: data, frame: FrameDecoder::new(), open: false };
        io::copy(&mut r, &mut io::sink())
    }

    #[test]
    fn zstd_layers_of_many_frames() {
        // the way podman and buildah pack a layer: a frame for each file, notes in between
        let t = tar(&[("a", b'0', "one", ""), ("b", b'0', "two", ""), ("c", b'0', "three", "")]);
        let mut z = vec![];
        for part in t.chunks(700) {
            z.extend(frame(part));
            z.extend([0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, b'n', b'b', b'x']);
        }
        let mut r = Zstd { r: &z[..], frame: FrameDecoder::new(), open: false };
        let mut got = vec![];
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, t);
        assert!(unzstd(&z[..z.len() - 1]).is_err(), "notes cut off");
        assert!(unzstd(&z[..z.len() - 12]).is_err(), "a frame cut off");
        assert!(unzstd(&[&z[..], b"more"].concat()).is_err(), "something else after it");
    }

    #[test]
    fn zstd_layers_that_blow_up_are_errors() {
        // 16,000 orders to repeat the last bytes 131,074 times each, in one 36 KB block: 2 GB in
        // memory for a decoder that does not look at a block's size (RUSTSEC-2026-0344)
        let mut orders = vec![0u8]; // no new text
        orders.extend((16_000u16 | 0x8000).to_be_bytes()); // this many orders
        orders.extend([0x54, 0, 2, 52]); // all of one kind: no text, 4 bytes back, the longest repeat
        orders.extend(vec![0xff; 16_000 * 18 / 8]); // 2 bits of distance and 16 of length, all ones
        orders.push(1);
        let bomb = [&ZSTD[..], &block(0, 8, false), b"nakedbox", &block(2, orders.len(), true), &orders].concat();
        assert!(orders.len() < 128 << 10);
        assert!(unzstd(&bomb).is_err());
    }

    #[test]
    fn layers_flatten_like_docker() {
        let d = std::env::temp_dir().join(format!("nb-flatten-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let l1 = tar(&[
            ("./", b'5', "", ""),
            ("etc/", b'5', "", ""),
            ("etc/a", b'0', "one", ""),
            ("etc/gone", b'0', "x", ""),
            ("usr/lib/old/", b'5', "", ""),
            ("usr/lib/old/f", b'0', "f", ""),
            ("bin/tool", b'0', "tool v1", ""),
            ("bin/tool2", b'1', "", "bin/tool"),
            ("../escape", b'0', "no", ""),
        ]);
        let l2 = tar(&[
            ("etc/a", b'0', "two", ""),
            ("etc/.wh.gone", b'0', "", ""),
            ("usr/lib/old/.wh..wh..opq", b'0', "", ""),
            ("usr/lib/old/new", b'0', "n", ""),
            ("bin/tool", b'0', "tool v2", ""),
            ("lnk", b'2', "", "/etc/a"),
        ]);
        std::fs::write(d.join("1.tar"), l1).unwrap();
        std::fs::write(d.join("2.tar"), l2).unwrap();
        let layers = vec![(d.join("1.tar"), Packing::Plain), (d.join("2.tar"), Packing::Plain)];
        let t = plan(&layers).unwrap();
        let names: Vec<String> = t.map.keys().map(|k| String::from_utf8_lossy(k).into_owned()).collect();
        assert_eq!(names, ["bin/tool", "bin/tool2", "etc", "etc/a", "lnk", "usr/lib/old", "usr/lib/old/new"]);
        assert_eq!(t.skipped, 1);
        // tool2 was a hard link to tool v1, which layer 2 replaced: it stays tool v1, as a file
        let out = send(&layers, &t, b"{}", Vec::new(), &d, |_| {}).unwrap();
        let s = String::from_utf8_lossy(&out);
        assert!(s.starts_with("NBX1"));
        assert!(s.contains("tool v1") && s.contains("tool v2") && s.contains("two") && !s.contains("one"));
        assert!(!s.contains("etc/gone") && !s.contains("old/f"));
        let (mb, ratio, files) = t.disk_plan();
        assert!(mb >= 64 && ratio >= 4096 && files == 7);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn damaged_and_made_up_layers_are_errors() {
        let whole = tar(&[("a", b'0', "hello", ""), ("b", b'0', "world", "")]);
        let read = |d: &[u8]| -> Result<usize, String> {
            let mut t = TarReader::new(d);
            let mut n = 0;
            while t.next_entry().map_err(|e| e.to_string())?.is_some() {
                n += 1;
            }
            Ok(n)
        };
        assert_eq!(read(&whole), Ok(2));
        // some programs leave out the empty blocks at the end: fine
        assert_eq!(read(&whole[..2048]), Ok(2));
        // cut in the middle of a header, or of a file: not fine
        assert!(read(&whole[..1300]).is_err());
        assert!(read(&whole[..515]).is_err());
        // a compressed layer that stops halfway
        let mut z = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
        z.write_all(&whole).unwrap();
        let z = z.finish().unwrap();
        let mut t = TarReader::new(flate2::read::MultiGzDecoder::new(&z[..z.len() / 2]));
        assert!((0..3).any(|_| t.next_entry().is_err()), "half a layer is not a small layer");
        // a file of 2^60 bytes, and extended headers without end
        let mut big = hdr("huge", b'0', 0, "");
        big[124..136].copy_from_slice(&[0x80, 0, 0, 0, 0x10, 0, 0, 0, 0, 0, 0, 0]);
        assert!(read(&big).is_err());
        let mut many = vec![];
        for _ in 0..5 {
            many.extend(hdr("x", b'x', 8 << 20, ""));
            many.extend(vec![b'1'; 8 << 20]);
        }
        assert!(read(&many).is_err());
        // names longer than Linux knows are skipped
        assert_eq!(clean(&vec![b'a'; 5000]), Err(()));
    }

    #[test]
    fn paths_stay_inside() {
        assert_eq!(clean(b"./usr//bin/").unwrap(), Some(b"usr/bin".to_vec()));
        assert_eq!(clean(b"./").unwrap(), None);
        assert!(clean(b"a/../../b").is_err());
    }
}
