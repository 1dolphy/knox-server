//! Small OS bindings (macOS kqueue + Linux epoll): file-descriptor limit, process memory,
//! signal trapping, and socket readiness polling. Zero external crates (`std` + libc FFI only).

use std::os::fd::RawFd;

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
/// The last of SIGTERM or SIGINT received (0: none); set by `on_term`, read by `term_signal`.
static TERM_SIGNAL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// The handler only stores to an atomic (async-signal-safe); the run loop polls it.
extern "C" fn on_term(sig: i32) {
    TERM_SIGNAL.store(sig, std::sync::atomic::Ordering::Relaxed);
}

#[repr(C)]
struct RLimit {
    cur: u64,
    max: u64,
}

#[cfg(target_os = "macos")]
const RLIMIT_NOFILE: i32 = 8;
#[cfg(target_os = "linux")]
const RLIMIT_NOFILE: i32 = 7;

unsafe extern "C" {
    fn getrlimit(resource: i32, rlp: *mut RLimit) -> i32;
    fn setrlimit(resource: i32, rlp: *const RLimit) -> i32;
    fn close(fd: i32) -> i32;
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

/// From now on SIGTERM and SIGINT ask the run to stop cleanly instead of ending the process at once.
pub fn catch_term() {
    unsafe {
        signal(SIGTERM, on_term);
        signal(SIGINT, on_term);
    }
}

/// "SIGTERM" or "SIGINT" once one of them has been received.
pub fn term_signal() -> Option<&'static str> {
    match TERM_SIGNAL.load(std::sync::atomic::Ordering::Relaxed) {
        SIGTERM => Some("SIGTERM"),
        SIGINT => Some("SIGINT"),
        _ => None,
    }
}

/// Raises the soft open-file limit towards `want` (bounded by the hard limit).
/// Returns the resulting soft limit.
pub fn raise_fd_limit(want: u64) -> u64 {
    unsafe {
        let mut l = RLimit { cur: 0, max: 0 };
        if getrlimit(RLIMIT_NOFILE, &mut l) != 0 {
            return 0;
        }
        if l.cur < want {
            for target in [want, 65536, 24576, 10240] {
                let t = target.min(l.max);
                if t <= l.cur {
                    continue;
                }
                let n = RLimit { cur: t, max: l.max };
                if setrlimit(RLIMIT_NOFILE, &n) == 0 {
                    l.cur = t;
                    break;
                }
            }
        }
        l.cur
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Memory {
    /// Resident set size, bytes.
    pub resident: u64,
    /// Physical footprint, bytes.
    pub footprint: u64,
    pub user_ns: u64,
    pub system_ns: u64,
}

// =========================================================================
// macOS backend: proc_pid_rusage + kqueue
// =========================================================================

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    #[repr(C)]
    #[derive(Default)]
    struct RusageInfoV2 {
        uuid: [u8; 16],
        user_time: u64,
        system_time: u64,
        pkg_idle_wkups: u64,
        interrupt_wkups: u64,
        pageins: u64,
        wired_size: u64,
        resident_size: u64,
        phys_footprint: u64,
        proc_start_abstime: u64,
        proc_exit_abstime: u64,
        child_user_time: u64,
        child_system_time: u64,
        child_pkg_idle_wkups: u64,
        child_interrupt_wkups: u64,
        child_pageins: u64,
        child_elapsed_abstime: u64,
        diskio_bytesread: u64,
        diskio_byteswritten: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KEvent {
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: isize,
        udata: *mut std::ffi::c_void,
    }

    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct TimebaseInfo {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut RusageInfoV2) -> i32;
        fn getpid() -> i32;
        fn kqueue() -> i32;
        fn kevent(
            kq: i32,
            changes: *const KEvent,
            nchanges: i32,
            events: *mut KEvent,
            nevents: i32,
            timeout: *const Timespec,
        ) -> i32;
        fn mach_timebase_info(info: *mut TimebaseInfo) -> i32;
    }

    const RUSAGE_INFO_V2: i32 = 2;
    const EVFILT_READ: i16 = -1;
    const EV_ADD: u16 = 0x0001;
    const EV_DELETE: u16 = 0x0002;

    fn ticks_to_ns(t: u64) -> u64 {
        let mut tb = TimebaseInfo::default();
        unsafe { mach_timebase_info(&mut tb) };
        if tb.denom == 0 {
            return t;
        }
        (t as u128 * tb.numer as u128 / tb.denom as u128) as u64
    }

    pub fn memory() -> Memory {
        let mut r = RusageInfoV2::default();
        let rc = unsafe { proc_pid_rusage(getpid(), RUSAGE_INFO_V2, &mut r) };
        if rc != 0 {
            return Memory::default();
        }
        Memory {
            resident: r.resident_size,
            footprint: r.phys_footprint,
            user_ns: ticks_to_ns(r.user_time),
            system_ns: ticks_to_ns(r.system_time),
        }
    }

    pub struct Poller {
        kq: RawFd,
        events: Vec<KEvent>,
    }

    impl Poller {
        pub fn new(capacity: usize) -> std::io::Result<Poller> {
            let kq = unsafe { kqueue() };
            if kq < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let empty = KEvent {
                ident: 0,
                filter: 0,
                flags: 0,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            Ok(Poller { kq, events: vec![empty; capacity.max(16)] })
        }

        fn change(&self, fd: RawFd, token: usize, flags: u16) -> std::io::Result<()> {
            let ev = KEvent {
                ident: fd as usize,
                filter: EVFILT_READ,
                flags,
                fflags: 0,
                data: 0,
                udata: token as *mut _,
            };
            let rc = unsafe { kevent(self.kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            if rc < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        }

        pub fn add(&self, fd: RawFd, token: usize) -> std::io::Result<()> {
            self.change(fd, token, EV_ADD)
        }

        pub fn remove(&self, fd: RawFd) -> std::io::Result<()> {
            self.change(fd, 0, EV_DELETE)
        }

        pub fn wait(&mut self, timeout_us: u64, mut f: impl FnMut(usize)) -> std::io::Result<usize> {
            let ts = Timespec {
                sec: (timeout_us / 1_000_000) as i64,
                nsec: ((timeout_us % 1_000_000) * 1000) as i64,
            };
            let n = unsafe {
                kevent(
                    self.kq,
                    std::ptr::null(),
                    0,
                    self.events.as_mut_ptr(),
                    self.events.len() as i32,
                    &ts,
                )
            };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(0);
                }
                return Err(e);
            }
            for ev in &self.events[..n as usize] {
                f(ev.udata as usize);
            }
            Ok(n as usize)
        }
    }

    impl Drop for Poller {
        fn drop(&mut self) {
            unsafe {
                close(self.kq);
            }
        }
    }

    // SAFETY: the kqueue fd may be used from the thread that owns the Poller; udata is an integer token.
    unsafe impl Send for Poller {}
}

// =========================================================================
// Linux backend: /proc/self/statm + epoll
// =========================================================================

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    #[cfg(target_arch = "x86_64")]
    #[repr(C, packed)]
    #[derive(Clone, Copy)]
    struct EpollEvent {
        events: u32,
        data: u64,
    }

    #[cfg(not(target_arch = "x86_64"))]
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct EpollEvent {
        events: u32,
        data: u64,
    }

    const EPOLL_CTL_ADD: i32 = 1;
    const EPOLL_CTL_DEL: i32 = 2;
    const EPOLLIN: u32 = 0x001;
    const EPOLL_CLOEXEC: i32 = 0o2000000;

    unsafe extern "C" {
        fn epoll_create1(flags: i32) -> i32;
        fn epoll_ctl(epfd: i32, op: i32, fd: i32, event: *mut EpollEvent) -> i32;
        fn epoll_wait(epfd: i32, events: *mut EpollEvent, maxevents: i32, timeout_ms: i32) -> i32;
        fn sysconf(name: i32) -> isize;
    }

    const _SC_PAGESIZE: i32 = 30;

    pub fn memory() -> Memory {
        let page = unsafe { sysconf(_SC_PAGESIZE) }.max(4096) as u64;
        let rss = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()))
            .map(|pages| pages.saturating_mul(page))
            .unwrap_or(0);
        Memory {
            resident: rss,
            footprint: rss,
            user_ns: 0,
            system_ns: 0,
        }
    }

    pub struct Poller {
        epfd: RawFd,
        events: Vec<EpollEvent>,
    }

    impl Poller {
        pub fn new(capacity: usize) -> std::io::Result<Poller> {
            let epfd = unsafe { epoll_create1(EPOLL_CLOEXEC) };
            if epfd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let empty = EpollEvent { events: 0, data: 0 };
            Ok(Poller { epfd, events: vec![empty; capacity.max(16)] })
        }

        pub fn add(&self, fd: RawFd, token: usize) -> std::io::Result<()> {
            let mut ev = EpollEvent { events: EPOLLIN, data: token as u64 };
            let rc = unsafe { epoll_ctl(self.epfd, EPOLL_CTL_ADD, fd, &mut ev) };
            if rc < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        }

        pub fn remove(&self, fd: RawFd) -> std::io::Result<()> {
            let rc = unsafe { epoll_ctl(self.epfd, EPOLL_CTL_DEL, fd, std::ptr::null_mut()) };
            if rc < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
        }

        pub fn wait(&mut self, timeout_us: u64, mut f: impl FnMut(usize)) -> std::io::Result<usize> {
            let timeout_ms = if timeout_us == 0 { 0 } else { timeout_us.div_ceil(1000).min(i32::MAX as u64) as i32 };
            let n = unsafe {
                epoll_wait(self.epfd, self.events.as_mut_ptr(), self.events.len() as i32, timeout_ms)
            };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    return Ok(0);
                }
                return Err(e);
            }
            for ev in &self.events[..n as usize] {
                let data = ev.data;
                f(data as usize);
            }
            Ok(n as usize)
        }
    }

    impl Drop for Poller {
        fn drop(&mut self) {
            unsafe {
                close(self.epfd);
            }
        }
    }

    // SAFETY: the epoll fd is owned by one worker thread; data is a plain integer token.
    unsafe impl Send for Poller {}
}

pub use imp::{Poller, memory};

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::os::fd::AsRawFd;

    #[test]
    fn sigterm_is_caught_and_reported_not_fatal() {
        assert_eq!(super::term_signal(), None);
        super::catch_term();
        unsafe extern "C" {
            fn raise(sig: i32) -> i32;
        }
        unsafe { raise(super::SIGTERM) };
        assert_eq!(super::term_signal(), Some("SIGTERM"));
    }

    #[test]
    fn poller_reports_readable_sockets_by_token() {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut p = Poller::new(8).unwrap();
        p.add(a.as_raw_fd(), 11).unwrap();
        p.add(b.as_raw_fd(), 22).unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.send_to(b"x", b.local_addr().unwrap()).unwrap();
        let mut got = Vec::new();
        for _ in 0..50 {
            p.wait(10_000, |t| got.push(t)).unwrap();
            if !got.is_empty() {
                break;
            }
        }
        assert_eq!(got, vec![22]);
    }

    #[test]
    fn memory_reading_is_plausible() {
        let m = memory();
        assert!(m.resident > 100_000, "{m:?}");
        assert!(raise_fd_limit(4096) >= 256);
    }
}
