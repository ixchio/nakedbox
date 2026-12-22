//! One line, many connections.
//!
//! A box has no network card. A program in it that wants the internet connects to the door's
//! address inside the box; nakedboxd carries that connection over one virtio port to nakedbox
//! on your computer, where the door (the proxy that checks every request) lives. A port you
//! open with `nakedbox expose` travels the same line the other way.
//!
//! This is that line: every connection gets a number and its own flow control, so a slow one
//! cannot hold up the rest. The same code runs on both ends. The end on your computer treats
//! whatever arrives from the box as hostile: sizes, counts and windows are checked, and the
//! memory one connection can take is bounded.
//!
//! On the wire, a frame is: kind (1 byte), connection (4 bytes), length (4 bytes), payload.
//! The box always writes a whole frame in one piece, so a nakedboxd that is killed and
//! started again cannot leave half a frame behind; it says hello with a random number, and
//! reads past everything until that number comes back.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// What one connection may have in flight in one direction, in bytes.
pub const WINDOW: u32 = 256 * 1024;
/// The most data one frame carries.
pub const MAX_FRAME: usize = 16 * 1024;
/// Connections at once on one line. More wait their turn.
pub const MAX_STREAMS: usize = 128;

const HELLO: u8 = 1;
const OPEN: u8 = 2;
const DATA: u8 = 3;
const FIN: u8 = 4;
const RST: u8 = 5;
const CREDIT: u8 = 6;
/// "Whoever was here has hung up: nothing you still send will be read."
const GONE: u8 = 7;
const HEAD: usize = 9;
const NONCE: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Side {
    /// nakedbox on your computer
    Host,
    /// nakedboxd in the box
    Box,
}

/// Called when the other end opens a connection: gives back the socket to join it to.
/// It may take its time (it runs on the connection's own thread).
pub type Accept = Box<dyn Fn(&[u8]) -> Option<OwnedFd> + Send + Sync>;

#[derive(Clone)]
pub struct Mux {
    inner: Arc<Inner>,
}

struct Inner {
    side: Side,
    /// frames waiting to be written (one thread writes them: nobody else ever waits on the
    /// line itself, least of all the thread that reads it)
    out: Mutex<Out>,
    out_cv: Condvar,
    streams: Mutex<HashMap<u32, Arc<Stream>>>,
    /// a connection ended (waits with `streams`)
    freed: Condvar,
    next: AtomicU32,
    /// the other end has said hello
    up: Mutex<bool>,
    up_cv: Condvar,
    dead: AtomicBool,
    accept: Accept,
}

struct Out {
    q: VecDeque<Vec<u8>>,
    bytes: usize,
}

/// Data waits when this much is queued for the line.
const OUT_MAX: usize = 512 * 1024;
/// Answers the reading thread wants to send (it never waits): past this many, they are dropped.
const URGENT_MAX: usize = 4096;

struct Stream {
    id: u32,
    s: Mutex<State>,
    cv: Condvar,
}

struct State {
    sock: Option<Arc<OwnedFd>>,
    /// bytes we may still send
    credit: u32,
    /// data from the other end, waiting to be written to our socket
    queue: VecDeque<Vec<u8>>,
    /// bytes received and not yet handed back as credit
    held: u32,
    /// the other end has no more to say
    fin: bool,
    /// the other end has hung up: it does not listen any more either
    gone: bool,
    /// all that the other end said has reached our socket
    passed: bool,
    rst: bool,
}

impl State {
    fn new(sock: Option<OwnedFd>) -> Mutex<State> {
        Mutex::new(State { sock: sock.map(Arc::new), credit: WINDOW, queue: VecDeque::new(), held: 0, fin: false, gone: false, passed: false, rst: false })
    }
}

fn frame(kind: u8, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(HEAD + payload.len());
    f.push(kind);
    f.extend_from_slice(&id.to_le_bytes());
    f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    f.extend_from_slice(payload);
    f
}

fn sock_read(fd: &OwnedFd, buf: &mut [u8]) -> isize {
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return n;
    }
}

fn sock_write_all(fd: &OwnedFd, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd.as_raw_fd(), data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if n == 0 {
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

fn sock_shut(fd: &OwnedFd, how: libc::c_int) {
    unsafe { libc::shutdown(fd.as_raw_fd(), how) };
}

/// A program that has nothing more to say may still be waiting for an answer, or it may be
/// long gone: over TCP both look the same. Have the system ask once a second (a living
/// program's end answers by itself).
fn keep_asking(fd: &OwnedFd) {
    let set = |level: libc::c_int, name: libc::c_int| unsafe {
        let one: libc::c_int = 1;
        libc::setsockopt(fd.as_raw_fd(), level, name, &one as *const libc::c_int as *const libc::c_void, std::mem::size_of::<libc::c_int>() as libc::socklen_t);
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE);
    #[cfg(target_os = "linux")]
    for name in [libc::TCP_KEEPIDLE, libc::TCP_KEEPINTVL] {
        set(libc::IPPROTO_TCP, name);
    }
}

/// Has whoever was at the other end of this socket hung up? (macOS does not tell.)
fn hung_up(fd: &OwnedFd) -> bool {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: 0, revents: 0 };
    unsafe { libc::poll(&mut p, 1, 0) > 0 }
}

fn spawn(f: impl FnOnce() + Send + 'static) -> bool {
    std::thread::Builder::new().name("nb-line".into()).stack_size(160 * 1024).spawn(f).is_ok()
}

enum Bad {
    /// the line itself is gone
    Io,
    /// what arrived makes no sense
    Garbage,
}

struct Frame {
    kind: u8,
    id: u32,
    payload: Vec<u8>,
}

fn read_frame(input: &mut impl Read) -> Result<Frame, Bad> {
    let mut h = [0u8; HEAD];
    input.read_exact(&mut h).map_err(|_| Bad::Io)?;
    let kind = h[0];
    let id = u32::from_le_bytes([h[1], h[2], h[3], h[4]]);
    let len = u32::from_le_bytes([h[5], h[6], h[7], h[8]]) as usize;
    let ok = match kind {
        HELLO => len == NONCE && id == 0,
        OPEN => len <= 64,
        DATA => (1..=MAX_FRAME).contains(&len),
        FIN | RST | GONE => len == 0,
        CREDIT => len == 4,
        _ => false,
    };
    if !ok {
        return Err(Bad::Garbage);
    }
    let mut payload = vec![0u8; len];
    input.read_exact(&mut payload).map_err(|_| Bad::Io)?;
    Ok(Frame { kind, id, payload })
}

/// Read until `pattern` has gone by.
fn seek(input: &mut impl Read, pattern: &[u8]) -> io::Result<()> {
    let mut last: VecDeque<u8> = VecDeque::with_capacity(pattern.len());
    let mut b = [0u8; 1];
    loop {
        input.read_exact(&mut b)?;
        if last.len() == pattern.len() {
            last.pop_front();
        }
        last.push_back(b[0]);
        if last.len() == pattern.len() && last.iter().eq(pattern.iter()) {
            return Ok(());
        }
    }
}

fn nonce() -> [u8; NONCE] {
    let mut n = [0u8; NONCE];
    let ok = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut n)).is_ok();
    if !ok {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        n[..8].copy_from_slice(&(t as u64).to_le_bytes());
        n[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    }
    n
}

impl Mux {
    pub fn new(side: Side, mut out: impl Write + Send + 'static, accept: Accept) -> Mux {
        let inner = Arc::new(Inner {
            side,
            out: Mutex::new(Out { q: VecDeque::new(), bytes: 0 }),
            out_cv: Condvar::new(),
            streams: Mutex::new(HashMap::new()),
            freed: Condvar::new(),
            next: AtomicU32::new(if side == Side::Box { 1 } else { 2 }),
            up: Mutex::new(false),
            up_cv: Condvar::new(),
            dead: AtomicBool::new(false),
            accept,
        });
        let me = inner.clone();
        let m = Mux { inner };
        let m2 = m.clone();
        // the one writer: a frame goes out whole, in one write
        let started = std::thread::Builder::new().name("nb-line-out".into()).spawn(move || {
            loop {
                let f = {
                    let mut o = me.out.lock().unwrap();
                    loop {
                        if me.dead.load(Ordering::SeqCst) {
                            return;
                        }
                        if let Some(f) = o.q.pop_front() {
                            o.bytes -= f.len();
                            me.out_cv.notify_all();
                            break f;
                        }
                        o = me.out_cv.wait(o).unwrap();
                    }
                };
                if out.write_all(&f).and_then(|_| out.flush()).is_err() {
                    m2.close();
                    return;
                }
            }
        });
        if started.is_err() {
            m.close();
        }
        m
    }

    /// Read the line until it ends. Call this on a thread of its own.
    pub fn run(&self, input: impl Read) {
        let i = &self.inner;
        let mut input = io::BufReader::with_capacity(64 * 1024, input);
        if i.side == Side::Box {
            // say hello, and read past whatever an earlier nakedboxd left unread
            let hello = frame(HELLO, 0, &nonce());
            i.send_now(hello.clone());
            if seek(&mut input, &hello).is_err() {
                self.close();
                return;
            }
            i.set_up();
        }
        loop {
            match read_frame(&mut input) {
                Ok(f) => self.got(f),
                Err(Bad::Garbage) if i.side == Side::Host => {
                    // The box sent nonsense. Drop its connections and wait for a fresh hello.
                    i.drop_all();
                    let mut n = [0u8; NONCE];
                    if seek(&mut input, &frame(HELLO, 0, &[])[..HEAD - 4]).is_err() {
                        break;
                    }
                    // (the pattern above stops before the length: read it, then the number)
                    let mut len = [0u8; 4];
                    if input.read_exact(&mut len).is_err() {
                        break;
                    }
                    if u32::from_le_bytes(len) as usize != NONCE {
                        continue;
                    }
                    if input.read_exact(&mut n).is_err() {
                        break;
                    }
                    self.got(Frame { kind: HELLO, id: 0, payload: n.to_vec() });
                }
                Err(_) => break,
            }
        }
        self.close();
    }

    /// The line is gone: end every connection.
    pub fn close(&self) {
        let i = &self.inner;
        i.dead.store(true, Ordering::SeqCst);
        i.drop_all();
        i.up_cv.notify_all();
        i.out_cv.notify_all();
    }

    pub fn is_dead(&self) -> bool {
        self.inner.dead.load(Ordering::SeqCst)
    }

    /// Connections open right now.
    #[cfg(test)]
    pub fn open_count(&self) -> usize {
        self.inner.streams.lock().unwrap().len()
    }

    /// Carry `sock` to the other end as a new connection. Waits for a free place when
    /// MAX_STREAMS are in use, and (on your computer) for the box to be ready, up to `wait`.
    pub fn open(&self, payload: &[u8], sock: OwnedFd, wait: Duration) -> Result<(), &'static str> {
        let i = &self.inner;
        let until = Instant::now() + wait;
        {
            let mut up = i.up.lock().unwrap();
            while !*up {
                if i.dead.load(Ordering::SeqCst) {
                    return Err("the line to the box is closed");
                }
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err("the box is not ready for connections");
                }
                up = i.up_cv.wait_timeout(up, left).unwrap().0;
            }
        }
        let st = {
            let mut m = i.streams.lock().unwrap();
            loop {
                if i.dead.load(Ordering::SeqCst) {
                    return Err("the line to the box is closed");
                }
                if m.len() < MAX_STREAMS {
                    break;
                }
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err("too many connections at once");
                }
                m = i.freed.wait_timeout(m, left).unwrap().0;
            }
            let id = loop {
                let id = i.next.fetch_add(2, Ordering::SeqCst);
                if id != 0 && !m.contains_key(&id) {
                    break id;
                }
            };
            let st = Arc::new(Stream {
                id,
                s: State::new(Some(sock)),
                cv: Condvar::new(),
            });
            m.insert(id, st.clone());
            st
        };
        if !i.send(OPEN, st.id, payload) {
            i.forget(&st);
            return Err("the line to the box is closed");
        }
        let me = self.inner.clone();
        let st2 = st.clone();
        if !spawn(move || me.serve(st2, None)) {
            i.send(RST, st.id, &[]);
            i.forget(&st);
            return Err("out of threads");
        }
        Ok(())
    }

    fn got(&self, f: Frame) {
        let i = &self.inner;
        match f.kind {
            HELLO => {
                if i.side == Side::Host {
                    // a new nakedboxd: whatever was open belonged to the old one
                    i.drop_all();
                    i.send_now(frame(HELLO, 0, &f.payload));
                    i.set_up();
                }
            }
            OPEN => {
                let theirs = if i.side == Side::Host { !f.id.is_multiple_of(2) } else { f.id.is_multiple_of(2) && f.id != 0 };
                let st = {
                    let mut m = i.streams.lock().unwrap();
                    if !theirs || m.contains_key(&f.id) || m.len() >= MAX_STREAMS {
                        None
                    } else {
                        let st = Arc::new(Stream {
                            id: f.id,
                            s: State::new(None),
                            cv: Condvar::new(),
                        });
                        m.insert(f.id, st.clone());
                        Some(st)
                    }
                };
                match st {
                    Some(st) => {
                        let me = self.inner.clone();
                        let st2 = st.clone();
                        if !spawn(move || me.serve(st2, Some(f.payload))) {
                            i.send_now(frame(RST, st.id, &[]));
                            i.forget(&st);
                        }
                    }
                    None => {
                        if theirs {
                            i.send_now(frame(RST, f.id, &[]));
                        }
                    }
                }
            }
            DATA => {
                let Some(st) = i.get(f.id) else { return };
                let mut s = st.s.lock().unwrap();
                if s.rst || s.fin {
                    return;
                }
                if s.held as usize + f.payload.len() > WINDOW as usize {
                    // more than it was allowed to send
                    drop(s);
                    st.reset();
                    i.send_now(frame(RST, f.id, &[]));
                    return;
                }
                s.held += f.payload.len() as u32;
                s.queue.push_back(f.payload);
                st.cv.notify_all();
            }
            CREDIT => {
                let Some(st) = i.get(f.id) else { return };
                let n = u32::from_le_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]);
                let mut s = st.s.lock().unwrap();
                s.credit = s.credit.saturating_add(n).min(WINDOW);
                st.cv.notify_all();
            }
            FIN => {
                let Some(st) = i.get(f.id) else { return };
                st.s.lock().unwrap().fin = true;
                st.cv.notify_all();
            }
            GONE => {
                let Some(st) = i.get(f.id) else { return };
                let mut s = st.s.lock().unwrap();
                s.gone = true;
                // (what it said before it left is still passed on first)
                if let (true, Some(sock)) = (s.passed, &s.sock) {
                    sock_shut(sock, libc::SHUT_RDWR);
                }
            }
            RST => {
                if let Some(st) = i.get(f.id) {
                    st.reset();
                }
            }
            _ => {}
        }
    }
}

impl Stream {
    /// End this connection now, in both directions.
    fn reset(&self) {
        let mut s = self.s.lock().unwrap();
        s.rst = true;
        s.queue.clear();
        if let Some(fd) = &s.sock {
            sock_shut(fd, libc::SHUT_RDWR);
        }
        self.cv.notify_all();
    }
}

impl Inner {
    /// Queue a frame for the line. Waits while the line is behind (that is the back pressure
    /// a connection's own threads should feel). False when the line is gone.
    fn send(&self, kind: u8, id: u32, payload: &[u8]) -> bool {
        let f = frame(kind, id, payload);
        let mut o = self.out.lock().unwrap();
        loop {
            if self.dead.load(Ordering::SeqCst) {
                return false;
            }
            if o.bytes < OUT_MAX {
                break;
            }
            o = self.out_cv.wait(o).unwrap();
        }
        o.bytes += f.len();
        o.q.push_back(f);
        self.out_cv.notify_all();
        true
    }

    /// The same for the thread that reads the line, which must never wait. When a flood of
    /// nonsense has queued thousands of answers already, this one is dropped.
    fn send_now(&self, f: Vec<u8>) {
        let mut o = self.out.lock().unwrap();
        if o.q.len() >= URGENT_MAX {
            return;
        }
        o.bytes += f.len();
        o.q.push_back(f);
        self.out_cv.notify_all();
    }

    fn set_up(&self) {
        *self.up.lock().unwrap() = true;
        self.up_cv.notify_all();
    }

    fn get(&self, id: u32) -> Option<Arc<Stream>> {
        self.streams.lock().unwrap().get(&id).cloned()
    }

    fn forget(&self, st: &Arc<Stream>) {
        let mut m = self.streams.lock().unwrap();
        if m.get(&st.id).map(|x| Arc::ptr_eq(x, st)).unwrap_or(false) {
            m.remove(&st.id);
        }
        self.freed.notify_all();
    }

    /// End every connection and forget it at once (their threads finish by themselves).
    fn drop_all(&self) {
        let all: Vec<Arc<Stream>> = self.streams.lock().unwrap().drain().map(|(_, st)| st).collect();
        for st in all {
            st.reset();
        }
        self.freed.notify_all();
    }

    /// One connection, from start to end. `asked`: what the other end sent when it opened it
    /// (then our socket is still to be made).
    fn serve(self: Arc<Self>, st: Arc<Stream>, asked: Option<Vec<u8>>) {
        if let Some(payload) = asked {
            match (self.accept)(&payload) {
                Some(fd) => {
                    let mut s = st.s.lock().unwrap();
                    if s.rst {
                        drop(s);
                        self.forget(&st);
                        return;
                    }
                    s.sock = Some(Arc::new(fd));
                }
                None => {
                    st.reset();
                    self.send(RST, st.id, &[]);
                    self.forget(&st);
                    return;
                }
            }
        }
        let Some(sock) = st.s.lock().unwrap().sock.clone() else {
            self.forget(&st);
            return;
        };
        // our socket to the other end
        let up = {
            let (me, st, sock) = (self.clone(), st.clone(), sock.clone());
            std::thread::Builder::new().name("nb-line".into()).stack_size(160 * 1024).spawn(move || {
                let mut buf = vec![0u8; MAX_FRAME];
                loop {
                    let room = {
                        let mut s = st.s.lock().unwrap();
                        while s.credit == 0 && !s.rst {
                            s = st.cv.wait(s).unwrap();
                        }
                        if s.rst {
                            return;
                        }
                        (s.credit as usize).min(MAX_FRAME)
                    };
                    let n = sock_read(&sock, &mut buf[..room]);
                    if n <= 0 {
                        // our side has no more to say (or broke: the other end learns either way)
                        if !st.s.lock().unwrap().rst {
                            me.send(if n == 0 { FIN } else { RST }, st.id, &[]);
                            if n < 0 {
                                st.reset();
                            }
                        }
                        me.tell_when_gone(&st, &sock);
                        return;
                    }
                    let n = n as usize;
                    {
                        let mut s = st.s.lock().unwrap();
                        if s.rst {
                            return;
                        }
                        s.credit -= n as u32;
                    }
                    if !me.send(DATA, st.id, &buf[..n]) {
                        st.reset();
                        return;
                    }
                }
            })
        };
        // the other end to our socket
        let mut done = 0u32;
        loop {
            let chunk = {
                let mut s = st.s.lock().unwrap();
                loop {
                    if s.rst {
                        break None;
                    }
                    if let Some(c) = s.queue.pop_front() {
                        break Some(c);
                    }
                    if s.fin {
                        s.passed = true;
                        sock_shut(&sock, if s.gone { libc::SHUT_RDWR } else { libc::SHUT_WR });
                        break None;
                    }
                    s = st.cv.wait(s).unwrap();
                }
            };
            let Some(chunk) = chunk else { break };
            if !sock_write_all(&sock, &chunk) {
                if !st.s.lock().unwrap().rst {
                    st.reset();
                    self.send(RST, st.id, &[]);
                }
                break;
            }
            done += chunk.len() as u32;
            let idle = st.s.lock().unwrap().queue.is_empty();
            if done >= WINDOW / 4 || idle {
                st.s.lock().unwrap().held -= done;
                if !self.send(CREDIT, st.id, &done.to_le_bytes()) {
                    st.reset();
                    break;
                }
                done = 0;
            }
        }
        st.cv.notify_all(); // (nothing more to wait for, if it is still waiting to see our side go)
        match up {
            Ok(t) => {
                let _ = t.join();
            }
            Err(_) => {
                st.reset();
                self.send(RST, st.id, &[]);
            }
        }
        self.forget(&st);
    }

    /// Our side has no more to say. Until the other end is done too, watch whether our side
    /// has hung up altogether, and say so if it has: a site that never answers would
    /// otherwise hold the place of a program that stopped waiting for it long ago.
    fn tell_when_gone(&self, st: &Stream, sock: &OwnedFd) {
        keep_asking(sock);
        let mut wait = Duration::from_millis(50);
        let mut s = st.s.lock().unwrap();
        while !s.rst && !s.passed {
            if hung_up(sock) {
                drop(s);
                self.send(GONE, st.id, &[]);
                return;
            }
            s = st.cv.wait_timeout(s, wait).unwrap().0;
            wait = (wait * 2).min(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    /// Two ends joined by a socket pair. The host end answers every connection the box opens
    /// with `serve`, the box end with `serve_box`.
    fn pair(host: Accept, boxed: Accept) -> (Mux, Mux) {
        let (a, b) = UnixStream::pair().unwrap();
        let h = Mux::new(Side::Host, a.try_clone().unwrap(), host);
        let g = Mux::new(Side::Box, b.try_clone().unwrap(), boxed);
        let (h2, g2) = (h.clone(), g.clone());
        std::thread::spawn(move || h2.run(a));
        std::thread::spawn(move || g2.run(b));
        (h, g)
    }

    fn echo() -> Accept {
        Box::new(|_| {
            let (a, b) = UnixStream::pair().ok()?;
            std::thread::spawn(move || {
                let mut r = a.try_clone().unwrap();
                let mut w = a;
                let _ = io::copy(&mut r, &mut w);
                let _ = w.shutdown(std::net::Shutdown::Write);
            });
            Some(b.into())
        })
    }

    fn none() -> Accept {
        Box::new(|_| None)
    }

    fn bytes(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9e3779b97f4a7c15) | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn round_trip(m: &Mux, seed: u64, n: usize) {
        let (mine, theirs) = UnixStream::pair().unwrap();
        m.open(&[], theirs.into(), Duration::from_secs(10)).unwrap();
        let data = bytes(seed, n);
        let d2 = data.clone();
        let mut w = mine.try_clone().unwrap();
        let t = std::thread::spawn(move || {
            w.write_all(&d2).unwrap();
            w.shutdown(std::net::Shutdown::Write).unwrap();
        });
        let mut back = Vec::new();
        let mut r = mine;
        r.read_to_end(&mut back).unwrap();
        t.join().unwrap();
        assert_eq!(back.len(), data.len());
        assert!(back == data, "what came back differs");
    }

    #[test]
    fn many_connections_each_get_their_own_bytes_back() {
        let (h, g) = pair(echo(), echo());
        let mut ts = Vec::new();
        for k in 0..24u64 {
            let g = g.clone();
            ts.push(std::thread::spawn(move || round_trip(&g, k, 1 + (k as usize * 37_123) % 900_000)));
        }
        // and the other way, as an opened port does
        for k in 0..8u64 {
            let h = h.clone();
            ts.push(std::thread::spawn(move || round_trip(&h, 100 + k, 300_000)));
        }
        for t in ts {
            t.join().unwrap();
        }
        for _ in 0..200 {
            if h.open_count() == 0 && g.open_count() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!((h.open_count(), g.open_count()), (0, 0));
    }

    #[test]
    fn a_stuck_connection_does_not_hold_up_the_others() {
        // the host end never reads what this one sends
        let stuck: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));
        let keep = stuck.clone();
        let first = Arc::new(AtomicBool::new(true));
        let host: Accept = Box::new(move |_| {
            let (a, b) = UnixStream::pair().ok()?;
            if first.swap(false, Ordering::SeqCst) {
                keep.lock().unwrap().push(a);
            } else {
                std::thread::spawn(move || {
                    let mut r = a.try_clone().unwrap();
                    let mut w = a;
                    let _ = io::copy(&mut r, &mut w);
                    let _ = w.shutdown(std::net::Shutdown::Write);
                });
            }
            Some(b.into())
        });
        let (_h, g) = pair(host, none());
        let (mine, theirs) = UnixStream::pair().unwrap();
        g.open(&[], theirs.into(), Duration::from_secs(10)).unwrap();
        let mut w = mine.try_clone().unwrap();
        w.set_write_timeout(Some(Duration::from_millis(300))).unwrap();
        // far more than one window: this writer must stall, not the line
        let junk = vec![7u8; 64 * 1024];
        let mut sent = 0usize;
        while sent < 64 << 20 {
            match w.write(&junk) {
                Ok(n) => sent += n,
                Err(_) => break,
            }
        }
        assert!(sent < 8 << 20, "a connection nobody reads took {sent} bytes");
        for k in 0..6 {
            round_trip(&g, 50 + k, 400_000);
        }
        drop(stuck);
    }

    /// A site that takes every connection and never says a word. It keeps them all.
    fn silent(keep: &Arc<Mutex<Vec<UnixStream>>>) -> Accept {
        let keep = keep.clone();
        Box::new(move |_| {
            let (a, b) = UnixStream::pair().ok()?;
            keep.lock().unwrap().push(a);
            Some(b.into())
        })
    }

    fn wait_until(what: &str, secs: u64, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(secs), "still waiting: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(target_os = "linux")] // (macOS does not tell when the other end of a socket is gone)
    #[test]
    fn a_program_that_hangs_up_gives_its_place_back_while_the_site_stays_silent() {
        let site = Arc::new(Mutex::new(Vec::new()));
        let (h, g) = pair(silent(&site), none());
        // over TCP, as programs in a box connect
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut programs = Vec::new();
        for _ in 0..20 {
            let mut c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
            // (a box sets this for all of them: how long the system answers for a closed end)
            let one: libc::c_int = 1;
            unsafe { libc::setsockopt(c.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_LINGER2, &one as *const _ as *const libc::c_void, 4) };
            g.open(&[], l.accept().unwrap().0.into(), Duration::from_secs(10)).unwrap();
            c.write_all(b"anybody there?").unwrap();
            programs.push(c);
        }
        // one of them only stops talking, and goes on listening
        let mut patient = programs.pop().unwrap();
        patient.shutdown(std::net::Shutdown::Write).unwrap();
        drop(programs);
        wait_until("places given back", 20, || h.open_count() == 1 && g.open_count() == 1);
        std::thread::sleep(Duration::from_millis(3500));
        assert_eq!((h.open_count(), g.open_count()), (1, 1), "the one that listens keeps its place");
        // the site heard them all, and its late answer still reaches the one that waits
        for s in site.lock().unwrap().iter_mut() {
            let mut b = [0u8; 14];
            s.read_exact(&mut b).unwrap();
            assert_eq!(&b, b"anybody there?");
            let _ = s.write_all(b"yes");
        }
        let mut b = [0u8; 3];
        patient.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        patient.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"yes");
        drop(patient);
        wait_until("the last place", 20, || h.open_count() == 0 && g.open_count() == 0);
    }

    #[test]
    fn what_a_program_said_before_it_hung_up_still_arrives() {
        let site = Arc::new(Mutex::new(Vec::new()));
        let to_site = silent(&site);
        let slow = move |p: &[u8]| {
            // little room on the way to the site: what it has not read yet waits on the line
            let fd = to_site(p)?;
            let small: libc::c_int = 8192;
            unsafe { libc::setsockopt(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, &small as *const libc::c_int as *const libc::c_void, 4) };
            Some(fd)
        };
        let (h, g) = pair(Box::new(slow), none());
        // (the last 100,000 bytes fit on the line, so the program can leave before they are read)
        let data = bytes(9, 1_600_000);
        let (mut mine, theirs) = UnixStream::pair().unwrap();
        g.open(&[], theirs.into(), Duration::from_secs(10)).unwrap();
        let d2 = data.clone();
        let t = std::thread::spawn(move || mine.write_all(&d2).unwrap()); // and gone
        wait_until("the site", 10, || !site.lock().unwrap().is_empty());
        let mut s = site.lock().unwrap().pop().unwrap();
        let mut got = vec![0u8; 1_500_000];
        s.read_exact(&mut got).unwrap();
        t.join().unwrap();
        std::thread::sleep(Duration::from_millis(500)); // (time for "gone" to overtake the rest, if it could)
        s.read_to_end(&mut got).unwrap();
        assert!(got == data, "{} of {} bytes, or not the same ones", got.len(), data.len());
        drop(s);
        wait_until("its place", 10, || h.open_count() == 0 && g.open_count() == 0);
    }

    #[test]
    fn a_refused_connection_closes_at_once() {
        let (_h, g) = pair(none(), none());
        let (mut mine, theirs) = UnixStream::pair().unwrap();
        g.open(&[], theirs.into(), Duration::from_secs(10)).unwrap();
        mine.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut b = [0u8; 8];
        assert_eq!(mine.read(&mut b).unwrap_or(99), 0);
    }

    #[test]
    fn nonsense_from_the_box_ends_its_connections_and_a_new_hello_starts_over() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let h = Mux::new(Side::Host, a.try_clone().unwrap(), echo());
        let h2 = h.clone();
        std::thread::spawn(move || h2.run(a));
        // a hello, by hand
        let n1 = [1u8; NONCE];
        b.write_all(&frame(HELLO, 0, &n1)).unwrap();
        let mut back = vec![0u8; HEAD + NONCE];
        b.read_exact(&mut back).unwrap();
        assert_eq!(back, frame(HELLO, 0, &n1));
        // open a connection, then send a frame far too long, then rubbish
        b.write_all(&frame(OPEN, 1, &[])).unwrap();
        b.write_all(&frame(DATA, 1, b"hi")).unwrap();
        b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        seek(&mut b, &frame(DATA, 1, b"hi")).unwrap();
        let mut bad = vec![DATA];
        bad.extend_from_slice(&1u32.to_le_bytes());
        bad.extend_from_slice(&(64u32 << 20).to_le_bytes());
        b.write_all(&bad).unwrap();
        b.write_all(&[0xffu8; 4096]).unwrap();
        // a fresh hello gets through, and the old connection is gone
        let n2 = [2u8; NONCE];
        b.write_all(&frame(HELLO, 0, &n2)).unwrap();
        let want = frame(HELLO, 0, &n2);
        seek(&mut b, &want).unwrap();
        for _ in 0..200 {
            if h.open_count() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(h.open_count(), 0);
        b.write_all(&frame(OPEN, 3, &[])).unwrap();
        b.write_all(&frame(DATA, 3, b"again")).unwrap();
        seek(&mut b, &frame(DATA, 3, b"again")).unwrap();
    }

    #[test]
    fn a_box_that_sends_more_than_its_window_loses_that_connection() {
        // (nobody reads: data piles up in the line's own queue)
        let site = Arc::new(Mutex::new(Vec::new()));
        let (a, mut b) = UnixStream::pair().unwrap();
        let h = Mux::new(Side::Host, a.try_clone().unwrap(), silent(&site));
        let h2 = h.clone();
        std::thread::spawn(move || h2.run(a));
        b.write_all(&frame(HELLO, 0, &[3u8; NONCE])).unwrap();
        b.write_all(&frame(OPEN, 1, &[])).unwrap();
        let chunk = vec![0u8; MAX_FRAME];
        let mut reader = b.try_clone().unwrap();
        reader.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let t = std::thread::spawn(move || seek(&mut reader, &frame(RST, 1, &[])).is_ok());
        // ignore every window: 64 MB
        for _ in 0..4096 {
            if b.write_all(&frame(DATA, 1, &chunk)).is_err() {
                break;
            }
        }
        assert!(t.join().unwrap(), "the connection was not cut");
        drop(site);
    }

    #[test]
    fn opening_more_than_the_limit_waits_for_a_free_place() {
        let (_h, g) = pair(echo(), none());
        let mut held = Vec::new();
        for _ in 0..MAX_STREAMS {
            let (mine, theirs) = UnixStream::pair().unwrap();
            g.open(&[], theirs.into(), Duration::from_secs(10)).unwrap();
            held.push(mine);
        }
        let (_mine, theirs) = UnixStream::pair().unwrap();
        assert!(g.open(&[], theirs.into(), Duration::from_millis(200)).is_err());
        held.clear();
        let (mine, theirs) = UnixStream::pair().unwrap();
        g.open(&[], theirs.into(), Duration::from_secs(10)).unwrap();
        drop(mine);
    }
}
