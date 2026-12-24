//! The guest agent's only `unsafe` code: Linux syscalls std does not wrap (vsock sockets,
//! `SO_ORIGINAL_DST`, pseudo-terminals, signals, `SO_LINGER`, the TUN uplink).
//!
//! vsock connections are returned as `UnixStream`: std's `UnixStream` only uses generic socket
//! syscalls (`read`, `write`, `shutdown`, `dup`) on its fd, which behave the same for `AF_VSOCK`.
#![allow(unsafe_code)]

use std::io;
use std::mem;
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

/// The host's vsock CID.
pub const VMADDR_CID_HOST: u32 = 2;
const VMADDR_CID_ANY: u32 = u32::MAX;
const SO_ORIGINAL_DST: libc::c_int = 80;
/// `_IOW('T', 202, int)` from `<linux/if_tun.h>`.
const TUNSETIFF: libc::c_ulong = 0x4004_54ca;
const IFF_TUN: libc::c_short = 0x0001;
const IFF_NO_PI: libc::c_short = 0x1000;

/// `struct ifreq` as `TUNSETIFF` reads it: the name, then the flags at the start of the union
/// (40 bytes in all on 64-bit Linux).
#[repr(C)]
struct IfReqFlags {
    name: [u8; 16],
    flags: libc::c_short,
    _pad: [u8; 22],
}

fn cvt(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc) }
}

fn vsock_addr(cid: u32, port: u32) -> libc::sockaddr_vm {
    // SAFETY: sockaddr_vm is plain old data; all-zero is a valid value.
    let mut addr: libc::sockaddr_vm = unsafe { mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_cid = cid;
    addr.svm_port = port;
    addr
}

fn vsock_socket() -> io::Result<OwnedFd> {
    // SAFETY: socket() has no memory preconditions.
    let fd = cvt(unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) })?;
    // SAFETY: `fd` is a fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Listens on vsock `port` for connections from the host.
pub fn vsock_listen(port: u32) -> io::Result<OwnedFd> {
    let fd = vsock_socket()?;
    let addr = vsock_addr(VMADDR_CID_ANY, port);
    // SAFETY: `addr` is a valid sockaddr_vm and the length matches it.
    cvt(unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        )
    })?;
    // SAFETY: plain fd and backlog.
    cvt(unsafe { libc::listen(fd.as_raw_fd(), 128) })?;
    Ok(fd)
}

/// Accepts one connection on a [`vsock_listen`] socket.
pub fn vsock_accept(listener: &OwnedFd) -> io::Result<UnixStream> {
    loop {
        // SAFETY: NULL address pointers are allowed by accept4.
        let rc = unsafe {
            libc::accept4(listener.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC)
        };
        match cvt(rc) {
            // SAFETY: `fd` is a fresh descriptor we own.
            Ok(fd) => return Ok(UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) })),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Connects to the host's vsock `port`.
pub fn vsock_connect_host(port: u32) -> io::Result<UnixStream> {
    let fd = vsock_socket()?;
    let addr = vsock_addr(VMADDR_CID_HOST, port);
    loop {
        // SAFETY: `addr` is a valid sockaddr_vm and the length matches it.
        let rc = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&raw const addr).cast::<libc::sockaddr>(),
                mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
            )
        };
        match cvt(rc) {
            Ok(_) => return Ok(UnixStream::from(fd)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The destination a connection had before nftables redirected it to us.
pub fn original_dst(stream: &TcpStream) -> io::Result<SocketAddrV4> {
    // SAFETY: sockaddr_in is plain old data; all-zero is valid.
    let mut addr: libc::sockaddr_in = unsafe { mem::zeroed() };
    let mut len = mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `addr`/`len` describe a writable sockaddr_in buffer.
    cvt(unsafe {
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_IP, SO_ORIGINAL_DST, (&raw mut addr).cast(), &mut len)
    })?;
    let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr));
    Ok(SocketAddrV4::new(ip, u16::from_be(addr.sin_port)))
}

/// Creates the TUN interface `name` (layer 3, no packet-info header) and returns its queue: each
/// `read` is one IPv4/IPv6 packet routed to the interface, each `write` one packet received from
/// it. The interface exists as long as the file is open.
pub fn tun_open(name: &str) -> io::Result<std::fs::File> {
    let mut req = IfReqFlags { name: [0; 16], flags: IFF_TUN | IFF_NO_PI, _pad: [0; 22] };
    let bytes = name.as_bytes();
    // Leave room for the terminating NUL.
    let slot = req.name.get_mut(..bytes.len()).filter(|_| bytes.len() < 16);
    let Some(slot) = slot else { return Err(io::Error::from(io::ErrorKind::InvalidInput)) };
    slot.copy_from_slice(bytes);
    let file = std::fs::OpenOptions::new().read(true).write(true).open("/dev/net/tun")?;
    // SAFETY: TUNSETIFF reads (and may update) a `struct ifreq`; `req` has its layout and size.
    cvt(unsafe { libc::ioctl(file.as_raw_fd(), TUNSETIFF as _, &raw mut req) })?;
    Ok(file)
}

/// Makes `close()` send a RST, so a refused upstream looks refused to the client.
pub fn set_linger_zero(stream: &TcpStream) {
    let l = libc::linger { l_onoff: 1, l_linger: 0 };
    // SAFETY: `l` is a valid linger struct of the given size.
    let _ = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&raw const l).cast(),
            mem::size_of::<libc::linger>() as libc::socklen_t,
        )
    };
}

fn winsize(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize { ws_row: rows.max(1), ws_col: cols.max(1), ws_xpixel: 0, ws_ypixel: 0 }
}

/// Opens a pseudo-terminal pair `(master, slave)` of the given size.
pub fn openpty(rows: u16, cols: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let ws = winsize(rows, cols);
    // SAFETY: out-pointers are valid; NULL name/termios are allowed.
    cvt(unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &ws) })?;
    // SAFETY: openpty returned two fresh descriptors we now own.
    let pair = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&pair.0, &pair.1] {
        // SAFETY: plain fcntl on an fd we own.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(pair)
}

/// Resizes a terminal.
pub fn set_winsize(fd: &OwnedFd, rows: u16, cols: u16) {
    let ws = winsize(rows, cols);
    // SAFETY: TIOCSWINSZ reads a winsize struct.
    let _ = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
}

/// Makes the calling process a session leader with stdin as its controlling terminal. Only
/// async-signal-safe calls: meant for `CommandExt::pre_exec`.
pub fn become_session_leader_with_ctty() -> io::Result<()> {
    // SAFETY: setsid and ioctl are async-signal-safe and have no memory preconditions.
    unsafe {
        cvt(libc::setsid())?;
        cvt(libc::ioctl(0, libc::TIOCSCTTY, 0))?;
    }
    Ok(())
}

/// Runs `f` between fork and exec of `cmd`.
pub fn set_pre_exec(cmd: &mut std::process::Command, f: fn() -> io::Result<()>) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `f` only makes async-signal-safe calls (see become_session_leader_with_ctty).
    unsafe {
        cmd.pre_exec(f);
    }
}

/// Sends `signal` to `pid`.
pub fn kill(pid: u32, signal: libc::c_int) -> io::Result<()> {
    let pid = libc::pid_t::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: kill has no memory preconditions.
    cvt(unsafe { libc::kill(pid, signal) }).map(drop)
}

/// Sets the open-file limit of the agent, inherited by dockerd, containerd and so containers:
/// hard `hard`, soft `soft` (the kernel default of 1024/4096 caps containers at 4096 descriptors,
/// and the agent itself holds two per UDP flow).
pub fn set_open_files(soft: u64, hard: u64) -> io::Result<()> {
    let lim = libc::rlimit { rlim_cur: soft.min(hard) as libc::rlim_t, rlim_max: hard as libc::rlim_t };
    // SAFETY: `lim` is a valid rlimit; raising the hard limit is allowed for root.
    cvt(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) }).map(drop)
}

/// Flushes filesystem buffers.
pub fn sync() {
    // SAFETY: sync has no preconditions.
    unsafe { libc::sync() };
}
