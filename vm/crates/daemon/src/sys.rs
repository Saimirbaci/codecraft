//! The daemon's only `unsafe` code: process liveness/signals, waiting for SIGTERM/SIGINT and a
//! socket buffer size.
#![allow(unsafe_code)]

use std::io;
use std::mem;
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

#[cfg(test)]
mod tests {
    use super::*;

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
