//! The box's end of its network line.
//!
//! A box has no network card. The door (the proxy that nakedbox runs on your computer) has
//! an address inside the box all the same, 10.0.2.100:3128 on the box's own loopback: this
//! listens there, and carries every connection over the virtio port nb.door to nakedbox.
//! Ports you open with `nakedbox expose` arrive over the same port, and are joined to the
//! program that listens in the box.

use crate::mux::{Accept, Mux, Side};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Where programs in the box find the door.
pub const LISTEN: &str = "0.0.0.0:3128";

fn open_port(dev: &str) -> Option<File> {
    // (an earlier nakedboxd that is just going away may still hold the port for a moment)
    for _ in 0..100 {
        if let Ok(f) = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(dev) {
            return Some(f);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// A connection from your computer to a port of this box: find the program that listens.
fn into_box() -> Accept {
    Box::new(|asked: &[u8]| {
        if asked.len() != 2 {
            return None;
        }
        let port = u16::from_le_bytes([asked[0], asked[1]]);
        for ip in [[127, 0, 0, 1], [10, 0, 2, 15]] {
            if let Ok(s) = TcpStream::connect_timeout(&SocketAddr::from((ip, port)), Duration::from_secs(5)) {
                let _ = s.set_nodelay(true);
                return Some(s.into());
            }
        }
        // (a program that listens on IPv6 only)
        let s = TcpStream::connect_timeout(&SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)), Duration::from_secs(5)).ok()?;
        let _ = s.set_nodelay(true);
        Some(s.into())
    })
}

fn start(dev: &str) -> Option<Mux> {
    let port = open_port(dev)?;
    let out = port.try_clone().ok()?;
    let m = Mux::new(Side::Box, out, into_box());
    let m2 = m.clone();
    std::thread::spawn(move || {
        m2.run(port);
        // the line ended: start over (init runs a fresh nakedboxd)
        std::thread::sleep(Duration::from_millis(500));
        std::process::exit(1);
    });
    Some(m)
}

/// `nakedboxd --door PORT [listen]`: runs for as long as the box does.
pub fn serve(dev: &str, listen: bool) -> i32 {
    let Some(m) = start(dev) else {
        eprintln!("nakedboxd: cannot open {dev}");
        std::thread::sleep(Duration::from_secs(1));
        return 1;
    };
    if !listen {
        // no internet for this box: only ports opened from your computer use the line
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    let l = match TcpListener::bind(LISTEN) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("nakedboxd: cannot listen on {LISTEN}: {e}");
            std::thread::sleep(Duration::from_secs(1));
            return 1;
        }
    };
    for c in l.incoming() {
        match c {
            Ok(c) => {
                let _ = c.set_nodelay(true);
                // (waits here when every place on the line is taken: the next one queues)
                if m.open(&[], c.into(), Duration::from_secs(600)).is_err() && m.is_dead() {
                    return 1;
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    1
}

/// `nakedboxd --door-fetch PORT URL FILE`: one request to the door, before anything else
/// in the box runs (the certificates your computer trusts beyond the public ones).
pub fn fetch(dev: &str, url: &str, file: &str) -> i32 {
    let Some(m) = start(dev) else { return 1 };
    let Ok((mut mine, theirs)) = UnixStream::pair() else { return 1 };
    if m.open(&[], theirs.into(), Duration::from_secs(10)).is_err() {
        return 1;
    }
    let host = url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("");
    let _ = mine.set_read_timeout(Some(Duration::from_secs(10)));
    if mine.write_all(format!("GET {url} HTTP/1.0\r\nHost: {host}\r\n\r\n").as_bytes()).is_err() {
        return 1;
    }
    let mut all = Vec::new();
    let _ = mine.read_to_end(&mut all);
    let Some(at) = all.windows(4).position(|w| w == b"\r\n\r\n") else { return 1 };
    let head = String::from_utf8_lossy(&all[..at]);
    if head.split_whitespace().nth(1) != Some("200") {
        return 1;
    }
    match std::fs::write(file, &all[at + 4..]) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}
