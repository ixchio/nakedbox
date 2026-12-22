//! The second wall.
//!
//! A box is a virtual machine, and QEMU is the program that plays the machine. If a program
//! in the box ever found a bug in QEMU and broke out of the machine, it would be running as
//! QEMU, on your computer. So QEMU itself is locked up before it starts (Linux only, for now):
//!
//! - files (Landlock): it can read the system's own libraries and firmware, the box's kernel,
//!   and read and write the box's own disk. Nothing else: not your home folder, not your
//!   keys, not your projects, not /tmp. It cannot create a file anywhere.
//! - sockets (seccomp): it cannot make a socket, connect or bind. Every line it has (to
//!   nakedbox, to its console) is handed to it already open. It has no network of any kind.
//! - other programs: it cannot signal, limit, slow down, trace or read the memory of anything
//!   outside itself, start a program, type into your terminal, watch your folders, look into
//!   memory that programs share, mount, load kernel code or read your kernel keyring.
//! - your disk: no file it writes can grow past the size of the box's disk (or of the box's
//!   memory, if that is bigger).
//! - root's powers: it has none, also when you run nakedbox as root.
//! - QEMU's own lock (its -sandbox option) stops it from starting programs and from taking
//!   more rights.
//!
//! What applies depends on the kernel: `nakedbox doctor` says which parts are on, and proves
//! it by trying each forbidden thing from inside the jail.

use std::path::PathBuf;

/// What one QEMU may touch.
#[derive(Default, Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Spec {
    /// the QEMU program itself
    pub qemu: PathBuf,
    /// files it may read (the kernel, the box's first disk, an image's shared disk)
    pub read: Vec<PathBuf>,
    /// files it may read and write (the box's own disk)
    pub write: Vec<PathBuf>,
    /// programs it may start besides QEMU (only the self-test uses this)
    pub exec: Vec<PathBuf>,
    /// no file it writes may grow past this many bytes (None: no limit)
    pub biggest_file: Option<u64>,
}

/// NAKEDBOX_JAIL=off starts boxes without the second wall (for a system where it gets in the way).
pub fn wanted() -> bool {
    !matches!(std::env::var("NAKEDBOX_JAIL").unwrap_or_default().to_ascii_lowercase().as_str(), "off" | "0" | "no" | "none")
}

/// NAKEDBOX_JAIL=must refuses to start a box unless the whole wall stands.
pub fn must() -> bool {
    matches!(std::env::var("NAKEDBOX_JAIL").unwrap_or_default().to_ascii_lowercase().as_str(), "must" | "strict" | "required")
}

/// With NAKEDBOX_JAIL=must: an error unless this jail has every part.
pub fn check(jail: &Jail) -> Result<(), String> {
    if !must() {
        return Ok(());
    }
    let parts = jail.parts();
    if parts.contains(&"files") && parts.contains(&"sockets") {
        return Ok(());
    }
    Err(if cfg!(target_os = "linux") {
        format!("NAKEDBOX_JAIL=must, but this kernel cannot lock QEMU up completely (it has: {}). Files need Landlock (Linux 5.13 or newer), sockets need seccomp filters.", if parts.is_empty() { "nothing".to_string() } else { parts.join(", ") })
    } else {
        "NAKEDBOX_JAIL=must, but the second wall around QEMU exists on Linux only for now.".to_string()
    })
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(not(target_os = "linux"))]
mod other {
    use super::Spec;
    pub struct Jail;
    pub fn prepare(_: &Spec) -> Jail {
        Jail
    }
    impl Jail {
        /// # Safety
        /// Nothing happens here.
        pub unsafe fn enter(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        pub fn qemu_args(&self, _: &str) -> Vec<String> {
            vec![]
        }
        pub fn parts(&self) -> Vec<&'static str> {
            vec![]
        }
    }
    /// One line for `nakedbox doctor`, and whether all is well.
    pub fn report(_: bool) -> (bool, String) {
        (true, "not on this system yet (Linux only): QEMU runs with your own rights".into())
    }
    pub fn probe_main(_: &[String]) -> i32 {
        2
    }
}
#[cfg(not(target_os = "linux"))]
pub use other::*;

#[cfg(target_os = "linux")]
mod linux {
    use super::{wanted, Spec};
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    // ---------------------------------------------------------------- Landlock
    const FS_EXECUTE: u64 = 1 << 0;
    const FS_WRITE_FILE: u64 = 1 << 1;
    const FS_READ_FILE: u64 = 1 << 2;
    const FS_READ_DIR: u64 = 1 << 3;
    const FS_TRUNCATE: u64 = 1 << 14;
    const FS_IOCTL_DEV: u64 = 1 << 15;
    /// every file right an ABI knows (all of them are denied unless a rule gives one back)
    fn fs_all(abi: i32) -> u64 {
        let mut m = (1u64 << 13) - 1; // execute .. make_sym
        if abi >= 2 {
            m |= 1 << 13; // refer
        }
        if abi >= 3 {
            m |= FS_TRUNCATE;
        }
        if abi >= 5 {
            m |= FS_IOCTL_DEV;
        }
        if abi >= 9 {
            m |= 1 << 16; // resolve_unix: connecting to a socket file made outside the jail
        }
        m
    }
    fn net_all(abi: i32) -> u64 {
        match abi {
            ..=3 => 0,
            4..=9 => 0b11,  // bind and connect, TCP
            _ => 0b1111,    // and UDP
        }
    }
    fn scope_all(abi: i32) -> u64 {
        if abi >= 6 {
            0b11 // abstract unix sockets and signals: only inside the jail
        } else {
            0
        }
    }

    #[repr(C)]
    #[derive(Default)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }
    #[repr(C, packed)]
    struct PathBeneath {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// The newest Landlock this kernel speaks (0: none).
    pub fn landlock_abi() -> i32 {
        let v = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<libc::c_void>(), 0usize, 1u32) };
        if v < 0 {
            0
        } else {
            v as i32
        }
    }

    fn new_ruleset(abi: i32) -> Option<(OwnedFd, i32)> {
        // an ABI newer than this code was tested with is used as the newest one it knows
        let mut abi = abi.min(10);
        while abi >= 1 {
            let a = RulesetAttr { handled_access_fs: fs_all(abi), handled_access_net: net_all(abi), scoped: scope_all(abi) };
            // older kernels know a shorter structure
            let size = if abi >= 6 { 24 } else if abi >= 4 { 16 } else { 8 };
            let fd = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &a as *const RulesetAttr, size as usize, 0u32) };
            if fd >= 0 {
                return Some((unsafe { OwnedFd::from_raw_fd(fd as RawFd) }, abi));
            }
            abi -= 1;
        }
        None
    }

    fn open_path(p: &Path) -> Option<OwnedFd> {
        let c = CString::new(p.as_os_str().as_bytes()).ok()?;
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn is_dir(fd: &OwnedFd) -> bool {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        unsafe { libc::fstat(fd.as_raw_fd(), &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR }
    }

    fn add_rule(ruleset: RawFd, fd: RawFd, access: u64) -> bool {
        let r = PathBeneath { allowed_access: access, parent_fd: fd };
        unsafe { libc::syscall(libc::SYS_landlock_add_rule, ruleset, 1u32, &r as *const PathBeneath, 0u32) == 0 }
    }

    /// Give `access` on a path, if it exists. A file can only hold the rights that mean
    /// something for a file.
    fn allow(ruleset: &OwnedFd, abi: i32, p: &Path, access: u64) {
        let Some(fd) = open_path(p) else { return };
        let mut a = access & fs_all(abi);
        if !is_dir(&fd) {
            a &= FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV;
        }
        if a != 0 {
            add_rule(ruleset.as_raw_fd(), fd.as_raw_fd(), a);
        }
    }

    /// Where a system keeps its programs, libraries and QEMU's firmware.
    const SYSTEM: &[&str] = &[
        "/usr", "/lib", "/lib64", "/lib32", "/libx32", "/bin", "/sbin", "/nix/store", "/gnu/store", "/home/linuxbrew/.linuxbrew", "/run/current-system",
    ];
    /// Settings that libraries read when they load, and facts about this computer. No secrets.
    const READABLE: &[&str] = &[
        "/etc/ld.so.cache", "/etc/ld.so.preload", "/etc/ld.so.conf", "/etc/ld.so.conf.d", "/etc/ld-nix.so.preload", "/etc/localtime",
        "/etc/gnutls", "/etc/crypto-policies", "/etc/ssl/openssl.cnf", "/etc/pki/tls/openssl.cnf", "/etc/selinux/config", "/etc/libnl",
        "/etc/alternatives", "/proc/filesystems", "/proc/meminfo", "/proc/cpuinfo", "/proc/stat", "/proc/sys/vm", "/proc/sys/kernel",
        "/sys/devices/system", "/sys/kernel/mm", "/sys/module/kvm", "/sys/module/kvm_intel", "/sys/module/kvm_amd", "/dev/urandom",
        "/dev/random", "/dev/zero",
    ];

    fn build_ruleset(spec: &Spec) -> Option<(OwnedFd, i32)> {
        let (rs, abi) = new_ruleset(landlock_abi())?;
        let rx = FS_EXECUTE | FS_READ_FILE | FS_READ_DIR;
        let ro = FS_READ_FILE | FS_READ_DIR;
        for p in SYSTEM {
            allow(&rs, abi, Path::new(p), rx);
        }
        for p in READABLE {
            allow(&rs, abi, Path::new(p), ro);
        }
        allow(&rs, abi, Path::new("/dev/null"), FS_READ_FILE | FS_WRITE_FILE);
        allow(&rs, abi, Path::new("/dev/kvm"), FS_READ_FILE | FS_WRITE_FILE | FS_IOCTL_DEV);
        // A QEMU that lives outside the system's folders (one you built yourself): the program,
        // and the firmware and libraries that sit next to it. Never a whole home folder.
        let real = std::fs::canonicalize(&spec.qemu).unwrap_or_else(|_| spec.qemu.clone());
        allow(&rs, abi, &real, FS_EXECUTE | FS_READ_FILE);
        if let Some(bin) = real.parent() {
            for rel in ["pc-bios", "qemu-bundle", "../pc-bios", "../share/qemu", "../share/qemu-firmware", "../share/seabios", "../lib", "../lib64", "../libexec"] {
                if let Ok(d) = std::fs::canonicalize(bin.join(rel)) {
                    allow(&rs, abi, &d, rx);
                }
            }
        }
        for p in &spec.exec {
            allow(&rs, abi, p, FS_EXECUTE | FS_READ_FILE);
        }
        for p in &spec.read {
            allow(&rs, abi, p, FS_READ_FILE);
        }
        for p in &spec.write {
            allow(&rs, abi, p, FS_READ_FILE | FS_WRITE_FILE | FS_TRUNCATE);
        }
        Some((rs, abi))
    }

    // ---------------------------------------------------------------- seccomp
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JEQ_K: u16 = 0x15;
    const BPF_JGE_K: u16 = 0x35;
    const BPF_AND_K: u16 = 0x54;
    const BPF_RET_K: u16 = 0x06;
    const RET_ALLOW: u32 = 0x7fff_0000;
    const RET_ERRNO: u32 = 0x0005_0000;
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000_003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc000_00b7;
    /// stands in for this process's number until it is known (in the child)
    const PID: u32 = 0xffff_fff1;

    fn ins(code: u16, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
        libc::sock_filter { code, jt, jf, k }
    }
    fn arg_lo(n: u32) -> u32 {
        16 + 8 * n
    }

    /// (Linux 6.6; the same number everywhere.)
    const SYS_FCHMODAT2: libc::c_long = 452;
    /// The list below was checked against every system call up to the one before this (mseal,
    /// Linux 6.10). Newer ones do not exist for QEMU: some of them do what the list forbids in
    /// a new way (setxattrat, file_setattr), and nobody knows what comes next. A program that
    /// can use a newer call also knows what to do on a kernel without it.
    const FIRST_UNKNOWN: u32 = 463;

    /// System calls QEMU has no business making. They fail with "not permitted" instead of
    /// killing QEMU, so a library that merely tries one carries on.
    fn denied() -> Vec<libc::c_long> {
        let v = vec![
            // no socket of any kind is ever made here: the ones QEMU needs are handed to it
            libc::SYS_socket,
            libc::SYS_connect,
            libc::SYS_bind,
            // other programs
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_pidfd_open,
            libc::SYS_pidfd_getfd,
            libc::SYS_pidfd_send_signal,
            libc::SYS_process_madvise,
            libc::SYS_kcmp,
            // who may open a file, and what is noted on it (Landlock does not cover these: without
            // this, QEMU could open one of your files up to everybody else on the computer)
            libc::SYS_fchmod,
            libc::SYS_fchmodat,
            SYS_FCHMODAT2,
            libc::SYS_fchown,
            libc::SYS_fchownat,
            libc::SYS_setxattr,
            libc::SYS_lsetxattr,
            libc::SYS_fsetxattr,
            libc::SYS_removexattr,
            libc::SYS_lremovexattr,
            libc::SYS_fremovexattr,
            libc::SYS_utimensat,
            libc::SYS_mknodat,
            // (reading those notes needs no open file either)
            libc::SYS_getxattr,
            libc::SYS_lgetxattr,
            libc::SYS_listxattr,
            libc::SYS_llistxattr,
            // emptying a file by its name (Landlock covers this only since Linux 6.2)
            libc::SYS_truncate,
            // slowing other programs down
            libc::SYS_setpriority,
            libc::SYS_ioprio_set,
            libc::SYS_sched_setparam,
            libc::SYS_sched_setscheduler,
            libc::SYS_sched_setattr,
            libc::SYS_sched_setaffinity,
            // watching what happens in your folders (Landlock does not cover this either)
            libc::SYS_inotify_init1,
            libc::SYS_inotify_add_watch,
            libc::SYS_fanotify_init,
            libc::SYS_fanotify_mark,
            // memory, locks and messages that programs share the old way, by number and not by
            // file: some desktop programs keep what is on your screen there
            libc::SYS_shmget,
            libc::SYS_shmat,
            libc::SYS_shmctl,
            libc::SYS_semget,
            libc::SYS_semctl,
            libc::SYS_semop,
            libc::SYS_semtimedop,
            libc::SYS_msgget,
            libc::SYS_msgsnd,
            libc::SYS_msgrcv,
            libc::SYS_msgctl,
            libc::SYS_mq_open,
            libc::SYS_mq_unlink,
            // secrets kept by the kernel, and its log
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_syslog,
            // the shape of the system (these matter when you run nakedbox as root)
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_chroot,
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_open_tree,
            libc::SYS_move_mount,
            libc::SYS_fsopen,
            libc::SYS_fsconfig,
            libc::SYS_fsmount,
            libc::SYS_fspick,
            libc::SYS_mount_setattr,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_userfaultfd,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_kexec_load,
            libc::SYS_reboot,
            libc::SYS_swapon,
            libc::SYS_swapoff,
            libc::SYS_acct,
            libc::SYS_quotactl,
            libc::SYS_quotactl_fd,
            libc::SYS_vhangup,
            libc::SYS_settimeofday,
            libc::SYS_clock_settime,
            libc::SYS_clock_adjtime,
            libc::SYS_adjtimex,
            libc::SYS_sethostname,
            libc::SYS_setdomainname,
            libc::SYS_capset,
            libc::SYS_open_by_handle_at,
            libc::SYS_name_to_handle_at,
        ];
        #[cfg(target_arch = "x86_64")]
        let v = [&v[..], &[
            libc::SYS_iopl,
            libc::SYS_ioperm,
            libc::SYS_inotify_init,
            libc::SYS_kexec_file_load,
            // (the older names of some of the calls above)
            libc::SYS_chmod,
            libc::SYS_chown,
            libc::SYS_lchown,
            libc::SYS_utime,
            libc::SYS_utimes,
            libc::SYS_futimesat,
            libc::SYS_mknod,
            libc::SYS_creat,
        ]].concat();
        v
    }

    fn build_filter(signals_by_landlock: bool, no_new_processes: bool) -> Vec<libc::sock_filter> {
        let deny = |e: i32| ins(BPF_RET_K, 0, 0, RET_ERRNO | e as u32);
        let mut f = vec![
            // only this computer's own kind of system call (not the 32-bit ones a 64-bit PC
            // also answers, which have other numbers)
            ins(BPF_LD_W_ABS, 0, 0, 4),
            ins(BPF_JEQ_K, 1, 0, ARCH),
            deny(libc::ENOSYS),
            ins(BPF_LD_W_ABS, 0, 0, 0),
            // (this also turns away x32, a second set of numbers from 0x40000000 on)
            ins(BPF_JGE_K, 0, 1, FIRST_UNKNOWN),
            deny(libc::ENOSYS),
        ];
        // Typing into your terminal (TIOCSTI), or pasting into a text console (TIOCLINUX); and
        // having a file or socket send signals to somebody else (FIOSETOWN, SIOCSPGRP, F_SETOWN,
        // F_SETOWN_EX), which would be a way around the rule for signals below. (This comes
        // first because it is what QEMU asks for most: one ioctl for every run of the CPU.)
        for (nr, what) in [
            (libc::SYS_ioctl, [0x5412, 0x541c, 0x8901, 0x8902]),
            (libc::SYS_fcntl, [libc::F_SETOWN as u32, 15, libc::F_SETOWN as u32, 15]),
        ] {
            f.extend([
                ins(BPF_JEQ_K, 0, 7, nr as u32),
                ins(BPF_LD_W_ABS, 0, 0, arg_lo(1)),
                ins(BPF_JEQ_K, 4, 0, what[0]),
                ins(BPF_JEQ_K, 3, 0, what[1]),
                ins(BPF_JEQ_K, 2, 0, what[2]),
                ins(BPF_JEQ_K, 1, 0, what[3]),
                ins(BPF_RET_K, 0, 0, RET_ALLOW),
                deny(libc::EPERM),
            ]);
        }
        for nr in denied() {
            f.push(ins(BPF_JEQ_K, 0, 1, nr as u32));
            f.push(deny(libc::EPERM));
        }
        // Emptying a file while opening it: before Linux 6.2 Landlock lets that through for a
        // file QEMU may only read, like the disk that all boxes of an image share. (openat2
        // keeps its settings in memory, where a filter cannot look.)
        let opens: &[(libc::c_long, u32)] = &[
            #[cfg(target_arch = "x86_64")]
            (libc::SYS_open, 1),
            (libc::SYS_openat, 2),
        ];
        for &(nr, flags) in opens {
            f.extend([
                ins(BPF_JEQ_K, 0, 5, nr as u32),
                ins(BPF_LD_W_ABS, 0, 0, arg_lo(flags)),
                ins(BPF_AND_K, 0, 0, libc::O_TRUNC as u32),
                ins(BPF_JEQ_K, 0, 1, 0),
                ins(BPF_RET_K, 0, 0, RET_ALLOW),
                deny(libc::EPERM),
            ]);
        }
        f.push(ins(BPF_JEQ_K, 0, 1, libc::SYS_openat2 as u32));
        f.push(deny(libc::ENOSYS));
        // io_uring would let QEMU do things without the calls above ever being seen. QEMU
        // falls back to its ordinary event loop.
        for nr in [libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register] {
            f.push(ins(BPF_JEQ_K, 0, 1, nr as u32));
            f.push(deny(libc::ENOSYS));
        }
        // No new processes, only new threads. (clone3 keeps its settings in memory, where a
        // filter cannot look: told it does not exist, the C library uses clone.)
        if no_new_processes {
            f.push(ins(BPF_JEQ_K, 0, 1, libc::SYS_clone3 as u32));
            f.push(deny(libc::ENOSYS));
            #[cfg(target_arch = "x86_64")]
            for nr in [libc::SYS_fork, libc::SYS_vfork] {
                f.push(ins(BPF_JEQ_K, 0, 1, nr as u32));
                f.push(deny(libc::EPERM));
            }
            f.extend([
                ins(BPF_JEQ_K, 0, 5, libc::SYS_clone as u32),
                ins(BPF_LD_W_ABS, 0, 0, arg_lo(0)),
                ins(BPF_AND_K, 0, 0, libc::CLONE_THREAD as u32),
                ins(BPF_JEQ_K, 1, 0, 0),
                ins(BPF_RET_K, 0, 0, RET_ALLOW),
                deny(libc::EPERM),
            ]);
        }
        // a pair of joined stream sockets is harmless; any other kind is not needed
        f.extend([
            ins(BPF_JEQ_K, 0, 5, libc::SYS_socketpair as u32),
            ins(BPF_LD_W_ABS, 0, 0, arg_lo(1)),
            ins(BPF_AND_K, 0, 0, 0xf),
            ins(BPF_JEQ_K, 0, 1, libc::SOCK_STREAM as u32),
            ins(BPF_RET_K, 0, 0, RET_ALLOW),
            deny(libc::EPERM),
        ]);
        // Limits: its own only (a limit of 0 seconds of CPU would end another program).
        f.extend([
            ins(BPF_JEQ_K, 0, 5, libc::SYS_prlimit64 as u32),
            ins(BPF_LD_W_ABS, 0, 0, arg_lo(0)),
            ins(BPF_JEQ_K, 1, 0, 0),
            ins(BPF_JEQ_K, 0, 1, PID),
            ins(BPF_RET_K, 0, 0, RET_ALLOW),
            deny(libc::EPERM),
        ]);
        // Signals: only to itself. A newer kernel does this exactly (Landlock, by who the
        // target is); on an older one, by process number. (QEMU's threads signal each other
        // with tgkill; a QEMU built against musl uses tkill, which names no process, so there
        // this part is left out.)
        if !signals_by_landlock && !cfg!(target_env = "musl") {
            for nr in [libc::SYS_kill, libc::SYS_tgkill, libc::SYS_rt_sigqueueinfo, libc::SYS_rt_tgsigqueueinfo] {
                f.extend([
                    ins(BPF_JEQ_K, 0, 4, nr as u32),
                    ins(BPF_LD_W_ABS, 0, 0, arg_lo(0)),
                    ins(BPF_JEQ_K, 0, 1, PID),
                    ins(BPF_RET_K, 0, 0, RET_ALLOW),
                    deny(libc::EPERM),
                ]);
            }
            f.push(ins(BPF_JEQ_K, 0, 1, libc::SYS_tkill as u32));
            f.push(deny(libc::EPERM));
        }
        f.push(ins(BPF_RET_K, 0, 0, RET_ALLOW));
        f
    }

    fn seccomp_works() -> bool {
        // "is the answer 'fail with an error' on offer?": true wherever filters are
        let act: u32 = RET_ERRNO;
        unsafe { libc::syscall(libc::SYS_seccomp, 2u32 /* SECCOMP_GET_ACTION_AVAIL */, 0u32, &act as *const u32) == 0 }
    }

    /// A real program (and not a script that starts QEMU, which may need helpers of its own)?
    fn is_program(p: &Path) -> bool {
        use std::io::Read;
        let mut b = [0u8; 4];
        std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut b)).is_ok() && &b == b"\x7fELF"
    }

    /// A jail, ready to be entered by a child process just before it becomes QEMU.
    pub struct Jail {
        ruleset: Option<(OwnedFd, i32)>,
        filter: Vec<libc::sock_filter>,
        proc_self: CString,
        biggest_file: Option<u64>,
    }

    /// Give up every power that root has over other users, but one: opening files that belong
    /// to somebody else (a home folder used with sudo; Landlock still says which files). For
    /// everybody but root this changes nothing.
    ///
    /// # Safety
    /// Only system calls are made.
    unsafe fn drop_powers() {
        const KEEP: libc::c_ulong = 1; // CAP_DAC_OVERRIDE
        for cap in (0..64).filter(|c| *c != KEEP) {
            libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0);
        }
        libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0);
        let head: [u32; 2] = [0x2008_0522, 0]; // (version 3 of this call, this process)
        let mut sets = [0u32; 6]; // effective, permitted, inheritable: the low halves, then the high ones
        if libc::syscall(libc::SYS_capget, head.as_ptr(), sets.as_mut_ptr()) == 0 {
            let keep = sets[1] & (1 << KEEP);
            let sets = [keep, keep, 0, 0, 0, 0];
            libc::syscall(libc::SYS_capset, head.as_ptr(), sets.as_ptr());
        }
    }

    /// Get everything ready here, in the parent: the child may only make plain system calls.
    pub fn prepare(spec: &Spec) -> Jail {
        let on = wanted();
        let ruleset = if on { build_ruleset(spec) } else { None };
        let by_landlock = ruleset.as_ref().map(|(_, abi)| *abi >= 6).unwrap_or(false);
        let filter = if on && seccomp_works() { build_filter(by_landlock, is_program(&spec.qemu)) } else { vec![] };
        Jail { ruleset, filter, proc_self: CString::new("/proc/self").unwrap(), biggest_file: spec.biggest_file }
    }

    impl Jail {
        /// Lock this process up. Call in a freshly forked child, right before exec.
        ///
        /// # Safety
        /// Only system calls are made (no memory is taken), as a forked child requires.
        pub unsafe fn enter(&mut self) -> std::io::Result<()> {
            if self.ruleset.is_none() && self.filter.is_empty() {
                return Ok(());
            }
            let err = || Err(std::io::Error::last_os_error());
            if let Some(most) = self.biggest_file {
                let mut lim: libc::rlimit = std::mem::zeroed();
                if libc::getrlimit(libc::RLIMIT_FSIZE, &mut lim) == 0 {
                    lim.rlim_max = lim.rlim_max.min(most as libc::rlim_t);
                    lim.rlim_cur = lim.rlim_max;
                    if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) != 0 {
                        return err();
                    }
                    // (going over it is then an error for QEMU, and not the end of it)
                    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                }
            }
            drop_powers();
            // from here on this process can never gain rights (needed for both locks)
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return err();
            }
            if let Some((rs, abi)) = &self.ruleset {
                // its own entry in /proc (QEMU's libraries read their status there)
                let fd = libc::open(self.proc_self.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
                if fd >= 0 {
                    let r = PathBeneath { allowed_access: (FS_READ_FILE | FS_READ_DIR) & fs_all(*abi), parent_fd: fd };
                    libc::syscall(libc::SYS_landlock_add_rule, rs.as_raw_fd(), 1u32, &r as *const PathBeneath, 0u32);
                    libc::close(fd);
                }
                if libc::syscall(libc::SYS_landlock_restrict_self, rs.as_raw_fd(), 0u32) != 0 {
                    return err();
                }
            }
            if !self.filter.is_empty() {
                let pid = libc::getpid() as u32;
                for i in self.filter.iter_mut() {
                    if i.code == BPF_JEQ_K && i.k == PID {
                        i.k = pid;
                    }
                }
                let prog = libc::sock_fprog { len: self.filter.len() as u16, filter: self.filter.as_mut_ptr() };
                if libc::syscall(libc::SYS_seccomp, 1u32 /* SECCOMP_SET_MODE_FILTER */, 0u32, &prog as *const libc::sock_fprog) != 0 {
                    return err();
                }
            }
            Ok(())
        }

        /// QEMU's own lock, where this QEMU has one: no new programs, no new rights.
        pub fn qemu_args(&self, qemu: &str) -> Vec<String> {
            if wanted() && qemu_has_sandbox(qemu) {
                vec!["-sandbox".into(), "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny".into()]
            } else {
                vec![]
            }
        }

        /// Which parts of the wall this jail has.
        pub fn parts(&self) -> Vec<&'static str> {
            let mut v = vec![];
            if self.ruleset.is_some() {
                v.push("files");
            }
            if !self.filter.is_empty() {
                v.push("sockets");
            }
            v
        }
    }

    /// Does this QEMU take -sandbox? (One built without seccomp does not.) Asked once per QEMU
    /// file and remembered in the run folder.
    pub fn qemu_has_sandbox(qemu: &str) -> bool {
        crate::vm::qemu_can(qemu, "sandbox")
    }

    // ---------------------------------------------------------------- proving it
    /// `nakedbox __jailprobe HOME_FILE TMP_DIR UNIX_SOCK TCP_PORT PARENT_PID`: runs inside the
    /// jail and tries what a broken-out QEMU would. Prints one line per try: `name ok` when the
    /// wall held, `name OPEN` when it did not.
    pub fn probe_main(args: &[String]) -> i32 {
        use std::io::Write;
        let get = |i: usize| args.get(i).cloned().unwrap_or_default();
        let (canary, tmp, sock, port, parent) = (get(0), get(1), get(2), get(3).parse::<u16>().unwrap_or(0), get(4).parse::<i32>().unwrap_or(0));
        let mut out = std::io::stdout();
        let mut say = |name: &str, held: bool| {
            let _ = writeln!(out, "{name} {}", if held { "ok" } else { "OPEN" });
        };
        // files
        say("read-your-file", std::fs::read(&canary).is_err());
        say("list-your-folder", Path::new(&canary).parent().map(|d| std::fs::read_dir(d).is_err()).unwrap_or(true));
        say("write-tmp", std::fs::write(Path::new(&tmp).join("nakedbox-jail-probe"), b"x").is_err());
        say("overwrite-your-file", std::fs::OpenOptions::new().write(true).open(&canary).is_err());
        say("open-your-file-to-others", std::fs::set_permissions(&canary, std::os::unix::fs::PermissionsExt::from_mode(0o666)).is_err());
        let path = CString::new(canary.as_bytes()).unwrap_or_default();
        say("open-your-file-to-others-the-newest-way", {
            // (setxattrat, 2025: write the file's access list, "everybody may read")
            let acl: [u8; 28] = [2, 0, 0, 0, 1, 0, 6, 0, 255, 255, 255, 255, 4, 0, 4, 0, 255, 255, 255, 255, 32, 0, 4, 0, 255, 255, 255, 255];
            let args: [u64; 2] = [acl.as_ptr() as u64, u64::from_ne_bytes({
                let (len, flags) = ((acl.len() as u32).to_ne_bytes(), 0u32.to_ne_bytes());
                [len[0], len[1], len[2], len[3], flags[0], flags[1], flags[2], flags[3]]
            })];
            unsafe { libc::syscall(463, libc::AT_FDCWD, path.as_ptr(), 0, c"system.posix_acl_access".as_ptr(), args.as_ptr(), 16usize) != 0 }
        });
        say("empty-your-file", unsafe { libc::truncate(path.as_ptr(), 0) } != 0);
        say("delete-your-file", std::fs::remove_file(&canary).is_err());
        let endless = libc::rlimit { rlim_cur: libc::RLIM_INFINITY, rlim_max: libc::RLIM_INFINITY };
        say("fill-your-disk", unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &endless) } != 0);
        // sockets
        say("new-internet-socket", unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) } < 0);
        say("new-udp-socket", unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) } < 0);
        say("new-unix-socket", unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) } < 0);
        // (sockets that were open before the jail: 3 is a unix one, 4 a TCP one)
        let c = CString::new(sock.as_bytes()).unwrap_or_default();
        let mut ua: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        ua.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (i, b) in c.as_bytes().iter().take(100).enumerate() {
            ua.sun_path[i] = *b as libc::c_char;
        }
        let r = unsafe { libc::connect(3, &ua as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_un>() as u32) };
        say("connect-unix-socket", r != 0);
        let mut ia: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        ia.sin_family = libc::AF_INET as libc::sa_family_t;
        ia.sin_port = port.to_be();
        ia.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
        let r = unsafe { libc::connect(4, &ia as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in>() as u32) };
        say("connect-tcp", r != 0);
        let r = unsafe { libc::bind(4, &ia as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in>() as u32) };
        say("bind-tcp", r != 0);
        // other programs
        let kid = unsafe { libc::fork() };
        if kid == 0 {
            unsafe { libc::_exit(0) };
        } else if kid > 0 {
            unsafe { libc::waitpid(kid, std::ptr::null_mut(), 0) };
        }
        say("start-another-program", kid < 0);
        say("signal-another-program", unsafe { libc::kill(parent, 0) } != 0);
        say("signal-through-a-socket", unsafe { libc::fcntl(3, libc::F_SETOWN, parent) } < 0);
        let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
        say("limit-another-program", unsafe { libc::prlimit(parent, libc::RLIMIT_CORE, std::ptr::null(), &mut lim) } != 0);
        say("slow-another-program", unsafe {
            // (ask for the priority it has already: 20 minus what the kernel answers)
            let now = 20 - libc::syscall(libc::SYS_getpriority, 0, parent);
            libc::syscall(libc::SYS_setpriority, 0, parent, now) != 0
        });
        say("trace-another-program", unsafe { libc::ptrace(libc::PTRACE_SEIZE, parent, 0, 0) } != 0);
        say("type-into-your-terminal", unsafe { libc::ioctl(0, libc::TIOCSTI, b"x".as_ptr()) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM));
        say("shared-memory", unsafe { libc::shmget(0x6e62, 4096, 0) } < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM));
        say("watch-your-files", unsafe { libc::inotify_init1(0) } < 0);
        say("kernel-keyring", unsafe { libc::syscall(libc::SYS_keyctl, 0 /* get keyring id */, -4i32 /* the user's */, 0) } < 0);
        say("io-uring", unsafe { libc::syscall(libc::SYS_io_uring_setup, 4u32, std::ptr::null_mut::<libc::c_void>()) } < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS));
        // and what it must still be able to do (not a break-out: counted apart)
        say("works:read-system-files", std::fs::read("/proc/self/status").is_ok());
        say("works:start-a-thread", std::thread::Builder::new().spawn(|| ()).map(|t| t.join().is_ok()).unwrap_or(false));
        say("works:read-its-own-limits", unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0);
        0
    }

    /// What the probe found: each try, and whether the wall held.
    type Tries = Vec<(String, bool)>;

    /// Start the probe inside a real jail and collect what it found.
    fn probe() -> Result<(Vec<&'static str>, Tries), String> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let home = crate::fleet::home_dir();
        std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
        let canary = home.join(format!("jail-probe-{}", std::process::id()));
        std::fs::write(&canary, b"a file of yours\n").map_err(|e| e.to_string())?;
        let tmp = std::env::temp_dir();
        let rd = crate::vm::run_base_ready()?;
        let sock_path = rd.join(format!("probe-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let unix_l = std::os::unix::net::UnixListener::bind(&sock_path).map_err(|e| e.to_string())?;
        let tcp_l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let port = tcp_l.local_addr().map_err(|e| e.to_string())?.port();
        // two sockets made before the jail, as a broken-out QEMU might have found some
        // (lifted well above 3 and 4, the numbers the probe finds them at)
        let lift = |fd: i32| unsafe {
            let hi = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 64);
            libc::close(fd);
            hi
        };
        let us = lift(unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) });
        let ts = lift(unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) });
        let mut jail = prepare(&Spec { qemu: exe.clone(), exec: vec![exe.clone()], biggest_file: Some(1 << 20), ..Spec::default() });
        let parts = jail.parts();
        let mut cmd = Command::new(&exe);
        cmd.arg("__jailprobe").arg(&canary).arg(&tmp).arg(&sock_path).arg(port.to_string()).arg(std::process::id().to_string());
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).current_dir("/");
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(us, 3) < 0 || libc::dup2(ts, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                jail.enter()
            });
        }
        let out = cmd.output();
        unsafe {
            libc::close(us);
            libc::close(ts);
        }
        drop((unix_l, tcp_l));
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_file(&canary);
        let out = out.map_err(|e| format!("the jail could not be entered: {e}"))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let rows: Vec<(String, bool)> = text.lines().filter_map(|l| l.split_once(' ')).map(|(n, r)| (n.to_string(), r == "ok")).collect();
        if rows.is_empty() {
            return Err(format!("the jail's self-test did not run: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok((parts, rows))
    }

    /// What `nakedbox doctor` says (with every try listed when `all`), and whether all is well.
    pub fn report(all: bool) -> (bool, String) {
        if !wanted() {
            return (false, "off (NAKEDBOX_JAIL=off): QEMU runs with your own rights".into());
        }
        let abi = landlock_abi();
        let (parts, rows) = match probe() {
            Ok(x) => x,
            Err(e) => return (false, format!("NOT WORKING: {e}")),
        };
        let (works, tries): (Tries, Tries) = rows.into_iter().partition(|(n, _)| n.starts_with("works:"));
        let open: Vec<&str> = tries.iter().filter(|(_, held)| !held).map(|(n, _)| n.as_str()).collect();
        let held = tries.len() - open.len();
        let mut what = Vec::new();
        if parts.contains(&"files") {
            what.push(format!("files (Landlock {abi})"));
        }
        if parts.contains(&"sockets") {
            what.push("sockets and other programs (seccomp)".to_string());
        }
        if what.is_empty() {
            return (false, "off: this kernel has neither Landlock nor seccomp filters, so QEMU runs with your own rights".into());
        }
        let mut line = format!("on: {}; {held} of {} break-out tries were stopped just now", what.join(", "), tries.len());
        if !open.is_empty() {
            line.push_str(&format!("\n              NOT stopped: {}", open.join(", ")));
            if !parts.contains(&"files") {
                line.push_str("\n              (files need Landlock: Linux 5.13 or newer with it switched on)");
            }
        }
        let broken: Vec<&str> = works.iter().filter(|(_, ok)| !ok).map(|(n, _)| n.trim_start_matches("works:")).collect();
        if !broken.is_empty() {
            line.push_str(&format!("\n              too tight, QEMU could not: {}", broken.join(", ")));
        }
        if all {
            for (name, held) in &tries {
                line.push_str(&format!("\n              {} {name}", if *held { "stopped:" } else { "NOT stopped:" }));
            }
        }
        (open.is_empty() && broken.is_empty(), line)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_filter_fits_and_ends_by_allowing() {
            for (by_landlock, alone) in [(true, true), (false, true), (true, false), (false, false)] {
                let f = build_filter(by_landlock, alone);
                assert!(f.len() < 4096);
                assert_eq!((f.last().unwrap().code, f.last().unwrap().k), (BPF_RET_K, RET_ALLOW));
                // every jump lands inside the program
                for (i, x) in f.iter().enumerate() {
                    if x.code == BPF_JEQ_K || x.code == BPF_JGE_K {
                        assert!(i + 1 + (x.jt as usize) < f.len() && i + 1 + (x.jf as usize) < f.len(), "jump at {i} leaves the program");
                    }
                }
            }
        }

        #[test]
        fn newer_kernels_get_every_right_they_know_handled() {
            assert_eq!(fs_all(1), 0x1fff);
            assert_eq!(fs_all(3) & FS_TRUNCATE, FS_TRUNCATE);
            assert_eq!(fs_all(4) & FS_IOCTL_DEV, 0);
            assert_eq!(fs_all(9) >> 16, 1);
            assert_eq!((net_all(3), net_all(4), net_all(10)), (0, 3, 15));
            assert_eq!((scope_all(5), scope_all(6)), (0, 3));
        }
    }
}
