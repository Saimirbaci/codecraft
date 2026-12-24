//! The daemon's only `unsafe` code: process liveness/signals, waiting for SIGTERM/SIGINT, free
//! disk space, a socket buffer size and the open-file limit.
#![allow(unsafe_code)]

use std::ffi::CString;
use std::io;
use std::mem;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Bytes available to an unprivileged user on the filesystem holding `path` (`statvfs`:
/// `f_bavail * f_frsize`). On macOS this does not count purgeable space, so it can read lower
/// than Finder: the guard errs on the safe side.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let c = CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: statvfs is plain data; zeroed is a valid initial value and statvfs fills it.
    let mut st: libc::statvfs = unsafe { mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a valid out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)] // the field widths differ between macOS and Linux
    let (avail, frsize) = (st.f_bavail as u64, st.f_frsize as u64);
    Ok(avail.saturating_mul(frsize))
}
use std::os::fd::AsRawFd;

/// Whether a process with `pid` exists (it may belong to another user).
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only checks for existence and permission.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Sends `sig` to `pid`.
pub fn signal(pid: u32, sig: libc::c_int) -> io::Result<()> {
    let pid = libc::pid_t::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    if pid <= 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // SAFETY: kill has no memory preconditions; pid > 0 targets one process.
    if unsafe { libc::kill(pid, sig) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

pub const SIGKILL: libc::c_int = libc::SIGKILL;

fn termination_set() -> libc::sigset_t {
    // SAFETY: sigset_t is plain data; sigemptyset/sigaddset initialise it.
    unsafe {
        let mut set: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        set
    }
}

/// Blocks SIGTERM/SIGINT/SIGHUP in the calling thread. Call before spawning threads so every
/// thread inherits the mask and [`wait_for_termination`] receives them.
pub fn block_termination_signals() {
    let set = termination_set();
    // SAFETY: `set` is initialised; a NULL old-mask pointer is allowed.
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

/// Waits until SIGTERM or SIGINT arrives (SIGHUP is swallowed: the daemon outlives the
/// terminal that started it); returns the signal number.
pub fn wait_for_termination() -> libc::c_int {
    let set = termination_set();
    let mut sig: libc::c_int = 0;
    loop {
        // SAFETY: `set` is initialised and `sig` is a valid out-pointer.
        let rc = unsafe { libc::sigwait(&set, &mut sig) };
        if rc == 0 && sig != libc::SIGHUP {
            return sig;
        }
    }
}

/// Sets `SO_SNDBUF` and `SO_RCVBUF` of a socket. On macOS a UDP socket cannot send a datagram
/// larger than its send buffer (9216 bytes by default), while a guest may send up to 64 KiB.
pub fn set_socket_buffers(socket: &impl AsRawFd, bytes: usize) -> io::Result<()> {
    let value = libc::c_int::try_from(bytes).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    for opt in [libc::SO_SNDBUF, libc::SO_RCVBUF] {
        // SAFETY: `value` is a valid c_int and the length matches it.
        let rc = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                opt,
                (&raw const value).cast(),
                mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The soft limit to ask for: `want`, but never above `hard` and never below `soft`.
pub fn open_files_target(soft: u64, hard: u64, want: u64) -> u64 {
    want.min(hard).max(soft)
}

/// Raises the soft open-file limit to `want` (bounded by the hard limit). Every published port,
/// proxied connection and UDP flow holds descriptors, and a daemon started from a GUI app on
/// macOS gets a soft limit of 256. macOS refuses more than `OPEN_MAX` (10240) for some hard
/// limits, so that is the fallback. The VM process inherits the limit. Returns the soft limit
/// now in effect.
pub fn raise_open_files(want: u64) -> io::Result<u64> {
    // SAFETY: rlimit is plain data; getrlimit fills it.
    let mut lim: libc::rlimit = unsafe { mem::zeroed() };
    // SAFETY: `lim` is a valid out-pointer.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (soft, hard) = (lim.rlim_cur as u64, lim.rlim_max as u64);
    let target = open_files_target(soft, hard, want);
    if target == soft {
        return Ok(soft);
    }
    for t in [target, open_files_target(soft, hard, 10_240)] {
        lim.rlim_cur = t as libc::rlim_t;
        // SAFETY: `lim` is initialised; only the soft limit changed, within the hard limit.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } == 0 {
            return Ok(t);
        }
    }
    Err(io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_bytes_of_a_real_and_a_missing_path() {
        let free = free_bytes(&std::env::temp_dir()).unwrap();
        assert!(free > 0);
        assert!(free_bytes(Path::new("/definitely/not/here")).is_err());
        assert!(free_bytes(Path::new("/tmp/nul\0in/path")).is_err());
    }

    #[test]
    fn open_file_target_is_bounded_by_the_hard_limit_and_never_lowers() {
        assert_eq!(open_files_target(256, u64::MAX, 65_536), 65_536);
        assert_eq!(open_files_target(256, 4096, 65_536), 4096);
        assert_eq!(open_files_target(100_000, u64::MAX, 65_536), 100_000);
    }

    #[test]
    fn raising_the_open_file_limit_works_or_reports() {
        let now = raise_open_files(4096).unwrap();
        assert!(now >= 256);
    }

    #[test]
    fn large_datagrams_can_be_sent_after_raising_the_buffers() {
        let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        set_socket_buffers(&rx, 256 * 1024).unwrap();
        let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        set_socket_buffers(&tx, 256 * 1024).unwrap();
        let big = vec![5u8; 65_507];
        tx.send_to(&big, rx.local_addr().unwrap()).unwrap();
        let mut buf = vec![0u8; 70_000];
        rx.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        assert_eq!(rx.recv(&mut buf).unwrap(), big.len());
    }
}
