//! The raw Linux system calls Asta's programs need and std doesn't offer.
//!
//! All of Asta's `unsafe` lives here, in small wrappers that check every
//! return value and turn it into a `Result`. No libc crate: each call is a
//! plain x86_64 `syscall` instruction, with arguments the wrapper builds itself.

pub mod drm;
pub mod spec;
pub mod settings;
pub mod sound;

use std::ffi::CString;
use std::fmt;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

/// An error number returned by the kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Errno(pub i32);

pub const EINTR: Errno = Errno(4);
pub const EBUSY: Errno = Errno(16);
pub const EINVAL: Errno = Errno(22);

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (errno {})", std::io::Error::from_raw_os_error(self.0), self.0)
    }
}

impl std::error::Error for Errno {}

/// Raw x86_64 system call with up to five arguments.
///
/// # Safety
/// The caller must pass a valid syscall number and arguments that are valid
/// for it: pointers to live, correctly sized and aligned memory that the
/// kernel may read or write for the duration of the call.
#[inline(always)]
pub(crate) unsafe fn syscall5(n: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize) -> isize {
    let ret: isize;
    // SAFETY: the `syscall` instruction clobbers only rcx and r11, both
    // declared; the caller guarantees the arguments are valid (see above).
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") n => ret,
            in("rdi") a1, in("rsi") a2, in("rdx") a3, in("r10") a4, in("r8") a5,
            lateout("rcx") _, lateout("r11") _,
            options(nostack)
        )
    };
    ret
}

/// Turn a raw return value into a Result: negative values are -errno.
pub(crate) fn check(r: isize) -> Result<usize, Errno> {
    if r < 0 {
        // -4095..-1 are the kernel's error range, so this always fits in i32.
        Err(Errno(i32::try_from(r.saturating_neg()).unwrap_or(i32::MAX)))
    } else {
        // Non-negative, so it fits in usize.
        Ok(r.unsigned_abs())
    }
}

/// A file descriptor as the kernel's unsigned argument. Valid descriptors are
/// never negative; a negative one is turned into EBADF by the kernel anyway.
pub(crate) fn fd_arg(fd: BorrowedFd<'_>) -> usize {
    usize::try_from(fd.as_raw_fd()).unwrap_or(usize::MAX)
}

fn cstring(s: &str) -> Result<CString, Errno> {
    // The only possible error is a NUL byte inside the string.
    CString::new(s).map_err(|_nul_byte| EINVAL)
}

const SYS_IOCTL: usize = 16;
const SYS_WAIT4: usize = 61;
const SYS_SETSID: usize = 112;
const SYS_SETGROUPS: usize = 116;
const SYS_SETRESUID: usize = 117;
const SYS_GETRESUID: usize = 118;
const SYS_SETRESGID: usize = 119;
const SYS_GETRESGID: usize = 120;
const SYS_SYNC: usize = 162;
const SYS_MOUNT: usize = 165;
const SYS_REBOOT: usize = 169;
const SYS_SETHOSTNAME: usize = 170;

// ------------------------------------------------------------------ filesystems and power

pub const MS_RDONLY: usize = 1;
pub const MS_NOSUID: usize = 2;
pub const MS_NODEV: usize = 4;
pub const MS_NOEXEC: usize = 8;

pub fn mount(source: &str, target: &str, fstype: &str, flags: usize, data: &str) -> Result<(), Errno> {
    let (s, t, f, d) = (cstring(source)?, cstring(target)?, cstring(fstype)?, cstring(data)?);
    // SAFETY: every pointer is a valid NUL-terminated string that outlives the call.
    let r = unsafe {
        syscall5(SYS_MOUNT, s.as_ptr() as usize, t.as_ptr() as usize, f.as_ptr() as usize, flags, d.as_ptr() as usize)
    };
    check(r).map(drop)
}

/// Unmount (umount2 with no flags).
pub fn umount(target: &str) -> Result<(), Errno> {
    const SYS_UMOUNT2: usize = 166;
    let t = cstring(target)?;
    // SAFETY: a valid NUL-terminated string that outlives the call.
    check(unsafe { syscall5(SYS_UMOUNT2, t.as_ptr() as usize, 0, 0, 0, 0) }).map(drop)
}

pub fn sync() {
    // SAFETY: sync takes no arguments and touches no memory of ours.
    unsafe {
        syscall5(SYS_SYNC, 0, 0, 0, 0, 0);
    }
}

pub const POWER_OFF: usize = 0x4321_fedc;
pub const RESTART: usize = 0x0123_4567;

/// Only returns if the kernel refused.
pub fn reboot(cmd: usize) -> Errno {
    // SAFETY: plain integer arguments; the magic numbers are the kernel's.
    let r = unsafe { syscall5(SYS_REBOOT, 0xfee1_dead, 672_274_793, cmd, 0, 0) };
    check(r).err().unwrap_or(EINVAL)
}

pub fn sethostname(name: &str) -> Result<(), Errno> {
    // SAFETY: a pointer and length describing `name`, which outlives the call.
    let r = unsafe { syscall5(SYS_SETHOSTNAME, name.as_ptr() as usize, name.len(), 0, 0, 0) };
    check(r).map(drop)
}

// ------------------------------------------------------------------ processes

/// Wait for any child (including orphans re-parented to PID 1).
/// Returns (pid, raw wait status).
pub fn wait_any() -> Result<(i32, i32), Errno> {
    let mut status: i32 = 0;
    // SAFETY: wait4(-1, &status, 0, NULL); `status` is a live i32 for the call.
    let r = unsafe { syscall5(SYS_WAIT4, usize::MAX, &mut status as *mut i32 as usize, 0, 0, 0) };
    let pid = check(r)?;
    Ok((i32::try_from(pid).unwrap_or(i32::MAX), status))
}

/// Start a new session with this process as its leader (and no terminal yet).
pub fn setsid() -> Result<(), Errno> {
    // SAFETY: setsid takes no arguments.
    check(unsafe { syscall5(SYS_SETSID, 0, 0, 0, 0, 0) }).map(drop)
}

/// Become `uid`/`gid` for good: no supplementary groups, and real, effective
/// and saved IDs all set, then read back. Any failure is an error; the caller
/// must not go on as the old user.
pub fn drop_privileges(uid: u32, gid: u32) -> Result<(), Errno> {
    let (u, g) = (uid as usize, gid as usize);
    // SAFETY: setgroups(0, NULL) passes no list, so no memory is read.
    check(unsafe { syscall5(SYS_SETGROUPS, 0, 0, 0, 0, 0) })?;
    // SAFETY: plain integer arguments.
    check(unsafe { syscall5(SYS_SETRESGID, g, g, g, 0, 0) })?;
    // SAFETY: plain integer arguments.
    check(unsafe { syscall5(SYS_SETRESUID, u, u, u, 0, 0) })?;
    let (mut r, mut e, mut s) = (0u32, 0u32, 0u32);
    // SAFETY: three live u32s for the kernel to fill in.
    check(unsafe {
        syscall5(SYS_GETRESUID, &mut r as *mut u32 as usize, &mut e as *mut u32 as usize, &mut s as *mut u32 as usize, 0, 0)
    })?;
    if (r, e, s) != (uid, uid, uid) {
        return Err(EINVAL);
    }
    // SAFETY: three live u32s for the kernel to fill in.
    check(unsafe {
        syscall5(SYS_GETRESGID, &mut r as *mut u32 as usize, &mut e as *mut u32 as usize, &mut s as *mut u32 as usize, 0, 0)
    })?;
    if (r, e, s) != (gid, gid, gid) {
        return Err(EINVAL);
    }
    Ok(())
}

// ------------------------------------------------------------------ terminals

const TCGETS: usize = 0x5401;
const TCSETS: usize = 0x5402;
const TIOCSCTTY: usize = 0x540E;
const TIOCGWINSZ: usize = 0x5413;
const TIOCSWINSZ: usize = 0x5414;

/// Make `fd` (a terminal) the controlling terminal of this session.
/// The caller must be a session leader without one (see `setsid`).
pub fn set_controlling_tty(fd: BorrowedFd<'_>) -> Result<(), Errno> {
    // SAFETY: TIOCSCTTY takes an integer argument (0: don't steal), no memory.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), TIOCSCTTY, 0, 0, 0) }).map(drop)
}

/// The kernel's `struct winsize`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinSize {
    pub rows: u16,
    pub cols: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

pub fn window_size(fd: BorrowedFd<'_>) -> Result<WinSize, Errno> {
    let mut ws = WinSize::default();
    // SAFETY: TIOCGWINSZ writes one struct winsize into `ws`, which is live and repr(C).
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), TIOCGWINSZ, &mut ws as *mut WinSize as usize, 0, 0) })?;
    Ok(ws)
}

pub fn set_window_size(fd: BorrowedFd<'_>, ws: WinSize) -> Result<(), Errno> {
    // SAFETY: TIOCSWINSZ reads one struct winsize from `ws`, which is live and repr(C).
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), TIOCSWINSZ, &ws as *const WinSize as usize, 0, 0) }).map(drop)
}

/// The kernel's `struct termios` (asm-generic layout, as TCGETS uses on x86_64).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Termios {
    pub iflag: u32,
    pub oflag: u32,
    pub cflag: u32,
    pub lflag: u32,
    pub line: u8,
    pub cc: [u8; 19],
}

/// Open a new pseudo-terminal: (master, path of the slave side).
pub fn open_pty() -> Result<(std::fs::File, String), Errno> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NOCTTY: i32 = 0o400;
    const TIOCSPTLCK: usize = 0x4004_5431;
    const TIOCGPTN: usize = 0x8004_5430;
    let master = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOCTTY)
        .open("/dev/ptmx")
        .map_err(|e| Errno(e.raw_os_error().unwrap_or(5)))?;
    let fd = master.as_fd();
    let unlock: i32 = 0;
    // SAFETY: TIOCSPTLCK reads one int from `unlock`, which is live.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), TIOCSPTLCK, &unlock as *const i32 as usize, 0, 0) })?;
    let mut n: u32 = 0;
    // SAFETY: TIOCGPTN writes one unsigned int into `n`, which is live.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), TIOCGPTN, &mut n as *mut u32 as usize, 0, 0) })?;
    Ok((master, format!("/dev/pts/{}", n)))
}

/// Attach a file to a free loop device, read-only; returns the device path
/// (e.g. /dev/loop0), so a filesystem image can be mounted.
pub fn attach_loop(file: &std::fs::File) -> Result<String, Errno> {
    const LOOP_CTL_GET_FREE: usize = 0x4C82;
    const LOOP_SET_FD: usize = 0x4C00;
    let ctl = std::fs::OpenOptions::new().read(true).write(true).open("/dev/loop-control").map_err(|e| Errno(e.raw_os_error().unwrap_or(5)))?;
    // SAFETY: LOOP_CTL_GET_FREE takes no argument and returns a number.
    let n = check(unsafe { syscall5(SYS_IOCTL, fd_arg(ctl.as_fd()), LOOP_CTL_GET_FREE, 0, 0, 0) })?;
    let path = format!("/dev/loop{}", n);
    let dev = std::fs::OpenOptions::new().read(true).open(&path).map_err(|e| Errno(e.raw_os_error().unwrap_or(5)))?;
    // SAFETY: LOOP_SET_FD takes a file descriptor number as its argument; the
    // kernel takes its own reference, so `file` may be closed afterwards.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(dev.as_fd()), LOOP_SET_FD, fd_arg(file.as_fd()), 0, 0) })?;
    Ok(path)
}

pub const ICANON: u32 = 0o2;
pub const ECHO: u32 = 0o10;
pub const ICRNL: u32 = 0o400;
pub const VTIME: usize = 5;
pub const VMIN: usize = 6;

pub fn termios(fd: BorrowedFd<'_>) -> Result<Termios, Errno> {
    let mut t = Termios::default();
    // SAFETY: TCGETS writes one kernel struct termios into `t`, which is live and repr(C).
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), TCGETS, &mut t as *mut Termios as usize, 0, 0) })?;
    Ok(t)
}

pub fn set_termios(fd: BorrowedFd<'_>, t: &Termios) -> Result<(), Errno> {
    // SAFETY: TCSETS reads one kernel struct termios from `t`, which is live and repr(C).
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), TCSETS, t as *const Termios as usize, 0, 0) }).map(drop)
}

// ------------------------------------------------------------------ network interfaces

const SIOCGIFFLAGS: usize = 0x8913;
const SIOCSIFFLAGS: usize = 0x8914;
pub const IFF_UP: u16 = 0x1;

/// The kernel's `struct ifreq` as used for interface flags: a 16-byte name,
/// then a 24-byte union whose first member here is the flags.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IfReqFlags {
    name: [u8; 16],
    flags: u16,
    _pad: [u8; 22],
}

fn ifreq(name: &str) -> Result<IfReqFlags, Errno> {
    let mut req = IfReqFlags::default();
    // At most 15 bytes plus the terminating NUL; no NUL inside.
    if name.is_empty() || name.len() > 15 || name.as_bytes().contains(&0) {
        return Err(EINVAL);
    }
    for (dst, src) in req.name.iter_mut().zip(name.bytes()) {
        *dst = src;
    }
    Ok(req)
}

/// Bring a network interface up (or down). `sock` is any IPv4 datagram
/// socket, used only as a handle for the ioctl.
pub fn set_interface_up(sock: BorrowedFd<'_>, name: &str, up: bool) -> Result<(), Errno> {
    let mut req = ifreq(name)?;
    // SAFETY: SIOCGIFFLAGS reads and writes one struct ifreq in `req`, which is live and repr(C).
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(sock), SIOCGIFFLAGS, &mut req as *mut IfReqFlags as usize, 0, 0) })?;
    if up {
        req.flags |= IFF_UP;
    } else {
        req.flags &= !IFF_UP;
    }
    // SAFETY: SIOCSIFFLAGS reads one struct ifreq from `req`, which is live and repr(C).
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(sock), SIOCSIFFLAGS, &req as *const IfReqFlags as usize, 0, 0) }).map(drop)
}

const SIOCGIFADDR: usize = 0x8915;
const SIOCSIFADDR: usize = 0x8916;
const SIOCGIFNETMASK: usize = 0x891b;
const SIOCSIFNETMASK: usize = 0x891c;
const SIOCADDRT: usize = 0x890B;
const SIOCDELRT: usize = 0x890C;
const AF_INET: u16 = 2;

/// The kernel's `struct sockaddr_in` (16 bytes; port and address in network order).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SockAddrIn {
    family: u16,
    port: u16,
    addr: [u8; 4],
    zero: [u8; 8],
}

impl SockAddrIn {
    fn v4(ip: std::net::Ipv4Addr) -> Self {
        SockAddrIn { family: AF_INET, port: 0, addr: ip.octets(), zero: [0; 8] }
    }
}

/// `struct ifreq` holding an address: the name, then a sockaddr_in, then padding.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct IfReqAddr {
    name: [u8; 16],
    addr: SockAddrIn,
    _pad: [u8; 8],
}

fn ifreq_addr(name: &str) -> Result<IfReqAddr, Errno> {
    let base = ifreq(name)?;
    Ok(IfReqAddr { name: base.name, ..IfReqAddr::default() })
}

fn get_ifaddr(sock: BorrowedFd<'_>, name: &str, req_code: usize) -> Result<Option<std::net::Ipv4Addr>, Errno> {
    let mut req = ifreq_addr(name)?;
    // SAFETY: the ioctl writes one struct ifreq into `req`, which is live and repr(C).
    match check(unsafe { syscall5(SYS_IOCTL, fd_arg(sock), req_code, &mut req as *mut IfReqAddr as usize, 0, 0) }) {
        Ok(_) => Ok(Some(std::net::Ipv4Addr::from(req.addr.addr))),
        Err(Errno(99)) => Ok(None), // EADDRNOTAVAIL: no address assigned
        Err(e) => Err(e),
    }
}

fn set_ifaddr(sock: BorrowedFd<'_>, name: &str, req_code: usize, ip: std::net::Ipv4Addr) -> Result<(), Errno> {
    let mut req = ifreq_addr(name)?;
    req.addr = SockAddrIn::v4(ip);
    // SAFETY: the ioctl reads one struct ifreq from `req`, which is live and repr(C).
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(sock), req_code, &req as *const IfReqAddr as usize, 0, 0) }).map(drop)
}

/// The interface's IPv4 address and netmask, if it has one.
pub fn interface_address(sock: BorrowedFd<'_>, name: &str) -> Result<Option<(std::net::Ipv4Addr, std::net::Ipv4Addr)>, Errno> {
    let Some(addr) = get_ifaddr(sock, name, SIOCGIFADDR)? else { return Ok(None) };
    let mask = get_ifaddr(sock, name, SIOCGIFNETMASK)?.unwrap_or(std::net::Ipv4Addr::UNSPECIFIED);
    Ok(Some((addr, mask)))
}

/// Give the interface an IPv4 address and netmask (0.0.0.0 removes it).
pub fn set_interface_address(sock: BorrowedFd<'_>, name: &str, addr: std::net::Ipv4Addr, mask: std::net::Ipv4Addr) -> Result<(), Errno> {
    set_ifaddr(sock, name, SIOCSIFADDR, addr)?;
    if !addr.is_unspecified() {
        set_ifaddr(sock, name, SIOCSIFNETMASK, mask)?;
    }
    Ok(())
}

/// The kernel's `struct rtentry` (x86_64 layout; repr(C) adds the same padding).
#[repr(C)]
struct RtEntry {
    pad1: u64,
    dst: SockAddrIn,
    gateway: SockAddrIn,
    genmask: SockAddrIn,
    flags: u16,
    pad2: i16,
    pad3: u64,
    pad4: usize,
    metric: i16,
    dev: usize,
    mtu: u64,
    window: u64,
    irtt: u16,
}

const RTF_UP: u16 = 0x1;
const RTF_GATEWAY: u16 = 0x2;

fn route(sock: BorrowedFd<'_>, code: usize, dst: std::net::Ipv4Addr, mask: std::net::Ipv4Addr, gateway: std::net::Ipv4Addr) -> Result<(), Errno> {
    let entry = RtEntry {
        pad1: 0,
        dst: SockAddrIn::v4(dst),
        gateway: SockAddrIn::v4(gateway),
        genmask: SockAddrIn::v4(mask),
        flags: RTF_UP | RTF_GATEWAY,
        pad2: 0,
        pad3: 0,
        pad4: 0,
        metric: 0,
        dev: 0,
        mtu: 0,
        window: 0,
        irtt: 0,
    };
    // SAFETY: the ioctl reads one struct rtentry from `entry`, which is live and repr(C);
    // `dev` is NULL, so the kernel follows no other pointer.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(sock), code, &entry as *const RtEntry as usize, 0, 0) }).map(drop)
}

/// Add a route through a gateway (0.0.0.0/0 for the default route).
pub fn add_route(sock: BorrowedFd<'_>, dst: std::net::Ipv4Addr, mask: std::net::Ipv4Addr, gateway: std::net::Ipv4Addr) -> Result<(), Errno> {
    route(sock, SIOCADDRT, dst, mask, gateway)
}

pub fn delete_route(sock: BorrowedFd<'_>, dst: std::net::Ipv4Addr, mask: std::net::Ipv4Addr, gateway: std::net::Ipv4Addr) -> Result<(), Errno> {
    route(sock, SIOCDELRT, dst, mask, gateway)
}

const SYS_SETSOCKOPT: usize = 54;
const SYS_KILL: usize = 62;
const SOL_SOCKET: usize = 1;
const SO_BINDTODEVICE: usize = 25;

/// Send and receive only through interface `name` (DHCP before it has an address).
pub fn bind_to_device(sock: BorrowedFd<'_>, name: &str) -> Result<(), Errno> {
    let req = ifreq(name)?;
    // SAFETY: setsockopt reads `len` bytes of the NUL-terminated name in `req.name`, which is live.
    check(unsafe { syscall5(SYS_SETSOCKOPT, fd_arg(sock), SOL_SOCKET, SO_BINDTODEVICE, req.name.as_ptr() as usize, req.name.len()) })
        .map(drop)
}

pub const SIGTERM: i32 = 15;
pub const SIGKILL: i32 = 9;

/// Send a signal to every process in process group `pgid` (never 0 or 1).
pub fn kill_group(pgid: i32, signal: i32) -> Result<(), Errno> {
    if pgid <= 1 {
        return Err(EINVAL);
    }
    let (p, s) = (usize::try_from(pgid).map_err(|_negative| EINVAL)?, usize::try_from(signal).map_err(|_negative| EINVAL)?);
    // SAFETY: plain integer arguments; kill(-pgid) is the group.
    check(unsafe { syscall5(SYS_KILL, 0usize.wrapping_sub(p), s, 0, 0, 0) }).map(drop)
}

/// Send a signal to a process. Refuses pid 0, 1 and negative values (groups, init).
pub fn kill(pid: i32, signal: i32) -> Result<(), Errno> {
    if pid <= 1 {
        return Err(EINVAL);
    }
    let (p, s) = (usize::try_from(pid).map_err(|_negative| EINVAL)?, usize::try_from(signal).map_err(|_negative| EINVAL)?);
    // SAFETY: plain integer arguments.
    check(unsafe { syscall5(SYS_KILL, p, s, 0, 0, 0) }).map(drop)
}

const SYS_POLL: usize = 7;

/// The kernel's `struct pollfd`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

pub const POLLIN: i16 = 0x1;
pub const POLLOUT: i16 = 0x4;
pub const POLLERR: i16 = 0x8;
pub const POLLHUP: i16 = 0x10;

impl PollFd {
    pub fn new(fd: BorrowedFd<'_>, events: i16) -> PollFd {
        PollFd { fd: fd.as_raw_fd(), events, revents: 0 }
    }
}

/// Wait until one of `fds` is ready, or `timeout_ms` passes (-1: forever).
pub fn poll(fds: &mut [PollFd], timeout_ms: i32) -> Result<usize, Errno> {
    // A negative timeout means forever; pass it through as the kernel's int.
    let timeout = isize::try_from(timeout_ms).unwrap_or(-1).cast_unsigned();
    // SAFETY: the kernel reads and writes fds.len() pollfd structs in `fds`,
    // which is live, exclusive and repr(C).
    check(unsafe { syscall5(SYS_POLL, fds.as_mut_ptr() as usize, fds.len(), timeout, 0, 0) })
}

const SYS_UNSHARE: usize = 272;
pub const CLONE_NEWNS: usize = 0x0002_0000;
pub const CLONE_NEWUTS: usize = 0x0400_0000;
pub const CLONE_NEWIPC: usize = 0x0800_0000;
pub const CLONE_NEWPID: usize = 0x2000_0000;
pub const CLONE_NEWNET: usize = 0x4000_0000;
pub const MS_REMOUNT: usize = 32;
pub const MS_BIND: usize = 4096;
pub const MS_REC: usize = 16384;
pub const MS_PRIVATE: usize = 1 << 18;

/// Move this process into new namespaces (CLONE_NEW* flags).
pub fn unshare(flags: usize) -> Result<(), Errno> {
    // SAFETY: plain integer argument.
    check(unsafe { syscall5(SYS_UNSHARE, flags, 0, 0, 0, 0) }).map(drop)
}

const SYS_PRCTL: usize = 157;
const PR_CAPBSET_DROP: usize = 24;

/// Remove a capability from this process's bounding set: no program it (or
/// its children) runs afterwards can hold it, even as root.
pub fn drop_bounding_capability(cap: u32) -> Result<(), Errno> {
    // SAFETY: prctl(PR_CAPBSET_DROP, cap): plain integer arguments.
    check(unsafe { syscall5(SYS_PRCTL, PR_CAPBSET_DROP, usize::try_from(cap).unwrap_or(usize::MAX), 0, 0, 0) }).map(drop)
}

/// Limit how many processes each user may have (RLIMIT_NPROC), for this
/// process and what it starts. Not enforced against root.
pub fn limit_processes(max: u64) -> Result<(), Errno> {
    const SYS_SETRLIMIT: usize = 160;
    const RLIMIT_NPROC: usize = 6;
    let lim: [u64; 2] = [max, max];
    // SAFETY: setrlimit reads one struct rlimit (two u64s) from `lim`, which outlives the call.
    check(unsafe { syscall5(SYS_SETRLIMIT, RLIMIT_NPROC, lim.as_ptr() as usize, 0, 0, 0) }).map(drop)
}

/// After this, nothing this process runs can gain privileges through
/// setuid programs or file capabilities.
pub fn set_no_new_privs() -> Result<(), Errno> {
    const PR_SET_NO_NEW_PRIVS: usize = 38;
    // SAFETY: prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0): plain integer arguments.
    check(unsafe { syscall5(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) }).map(drop)
}

/// Empty the ambient capability set (kept across exec otherwise).
pub fn clear_ambient_capabilities() -> Result<(), Errno> {
    const PR_CAP_AMBIENT: usize = 47;
    const PR_CAP_AMBIENT_CLEAR_ALL: usize = 4;
    // SAFETY: prctl(PR_CAP_AMBIENT, CLEAR_ALL, 0, 0, 0): plain integer arguments.
    check(unsafe { syscall5(SYS_PRCTL, PR_CAP_AMBIENT, PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) }).map(drop)
}

/// Mark every descriptor from `first` up close-on-exec, so a program this
/// process runs inherits only what it was given.
pub fn cloexec_from(first: u32) -> Result<(), Errno> {
    const SYS_CLOSE_RANGE: usize = 436;
    const CLOSE_RANGE_CLOEXEC: usize = 4;
    // SAFETY: close_range(first, ~0, CLOEXEC) only sets flags on this
    // process's descriptors; nothing is closed and no memory is touched.
    check(unsafe { syscall5(SYS_CLOSE_RANGE, usize::try_from(first).unwrap_or(usize::MAX), usize::try_from(u32::MAX).unwrap_or(usize::MAX), CLOSE_RANGE_CLOEXEC, 0, 0) }).map(drop)
}

/// flock(2) on an open file: shared or exclusive, optionally without waiting.
pub fn flock(fd: BorrowedFd<'_>, exclusive: bool, wait: bool) -> Result<(), Errno> {
    const SYS_FLOCK: usize = 73;
    let mut op: usize = if exclusive { 2 } else { 1 };
    if !wait {
        op |= 4;
    }
    // SAFETY: flock on a descriptor we borrow for the call; integer arguments.
    check(unsafe { syscall5(SYS_FLOCK, fd_arg(fd), op, 0, 0, 0) }).map(drop)
}

/// Make every mount below `path` private to this mount namespace.
pub fn make_private(path: &str) -> Result<(), Errno> {
    let p = cstring(path)?;
    // SAFETY: mount(NULL, path, NULL, MS_REC|MS_PRIVATE, NULL): only `path` is
    // read, a valid NUL-terminated string that outlives the call.
    check(unsafe { syscall5(SYS_MOUNT, 0, p.as_ptr() as usize, 0, MS_REC | MS_PRIVATE, 0) }).map(drop)
}

const SYS_SOCKET: usize = 41;

/// A raw ICMP socket (root only), for ping. Returned as a UdpSocket because
/// std's send_to/recv_from are exactly the datagram calls a raw socket takes.
pub fn raw_icmp_socket() -> Result<std::net::UdpSocket, Errno> {
    const AF_INET: usize = 2;
    const SOCK_RAW: usize = 3;
    const SOCK_CLOEXEC: usize = 0o2_000_000;
    const IPPROTO_ICMP: usize = 1;
    // SAFETY: plain integer arguments.
    let fd = check(unsafe { syscall5(SYS_SOCKET, AF_INET, SOCK_RAW | SOCK_CLOEXEC, IPPROTO_ICMP, 0, 0) })?;
    let fd = i32::try_from(fd).map_err(|_too_big| EINVAL)?;
    // SAFETY: the kernel just returned this descriptor to us; nothing else owns it.
    let owned = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    Ok(std::net::UdpSocket::from(owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_layouts_match_the_kernel() {
        assert_eq!(std::mem::size_of::<WinSize>(), 8);
        assert_eq!(std::mem::size_of::<Termios>(), 36);
        assert_eq!(std::mem::size_of::<IfReqFlags>(), 40);
        assert!(ifreq("a-name-that-is-too-long").is_err());
        assert!(ifreq("lo").is_ok());
        assert_eq!(std::mem::size_of::<SockAddrIn>(), 16);
        assert_eq!(std::mem::size_of::<IfReqAddr>(), 40);
        assert_eq!(std::mem::size_of::<RtEntry>(), 120);
        assert_eq!(std::mem::size_of::<PollFd>(), 8);
        assert_eq!(kill(1, SIGTERM), Err(EINVAL));
        assert_eq!(kill(0, SIGTERM), Err(EINVAL));
    }

    #[test]
    fn errors_come_back_as_errno() {
        assert_eq!(check(-22), Err(EINVAL));
        assert_eq!(check(3), Ok(3));
        // A path with a NUL byte never reaches the kernel.
        assert_eq!(mount("a\0b", "/x", "tmpfs", 0, ""), Err(EINVAL));
    }
}

// ------------------------------------------------------------------ virtual terminals

/// Text or graphics: in graphics mode the kernel doesn't draw on the screen
/// while this terminal is shown (a compositor does).
pub const KD_TEXT: usize = 0;
pub const KD_GRAPHICS: usize = 1;
/// Keyboard modes: K_OFF stops the terminal reading keys (a compositor reads
/// evdev itself); K_UNICODE is the normal text mode.
pub const K_UNICODE: usize = 3;
pub const K_OFF: usize = 4;

/// One ioctl whose argument is a plain integer value (no memory).
fn ioctl_value(fd: BorrowedFd<'_>, req: usize, value: usize) -> Result<usize, Errno> {
    // SAFETY: the callers only pass requests that take an integer by value,
    // so the kernel reads no memory through `value`.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), req, value, 0, 0) })
}

/// The terminal shown on the screen now (1-based), from any VT descriptor.
pub fn vt_active(fd: BorrowedFd<'_>) -> Result<u16, Errno> {
    const VT_GETSTATE: usize = 0x5603;
    let mut st = [0u16; 3]; // struct vt_stat { v_active, v_signal, v_state }
    // SAFETY: VT_GETSTATE writes one struct vt_stat (three u16) into `st`.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), VT_GETSTATE, st.as_mut_ptr() as usize, 0, 0) })?;
    Ok(st[0])
}

/// The first terminal nobody has open.
pub fn vt_free(fd: BorrowedFd<'_>) -> Result<u16, Errno> {
    const VT_OPENQRY: usize = 0x5600;
    let mut n: i32 = -1;
    // SAFETY: VT_OPENQRY writes one int into `n`.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), VT_OPENQRY, &mut n as *mut i32 as usize, 0, 0) })?;
    u16::try_from(n).ok().filter(|n| *n > 0).ok_or(Errno(16)) // EBUSY: none free
}

/// Ask for terminal `n` to be shown, and wait (at most 2 s) until it is.
/// Never VT_WAITACTIVE: the kernel ignores a switch away from a terminal in
/// KD_GRAPHICS with automatic switching (the caller sets KD_TEXT first), and
/// VT_WAITACTIVE would then wait forever. Ok(false) if it didn't happen.
pub fn vt_switch(fd: BorrowedFd<'_>, n: u16) -> Result<bool, Errno> {
    const VT_ACTIVATE: usize = 0x5606;
    ioctl_value(fd, VT_ACTIVATE, usize::from(n))?;
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(2) {
        if vt_active(fd)? == n {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(false)
}

/// KDSETMODE: KD_TEXT or KD_GRAPHICS, on the terminal `fd` is.
pub fn kd_set_mode(fd: BorrowedFd<'_>, mode: usize) -> Result<(), Errno> {
    ioctl_value(fd, 0x4B3A, mode).map(drop)
}

/// KDSKBMODE: K_OFF or K_UNICODE, on the terminal `fd` is.
pub fn kd_set_keyboard(fd: BorrowedFd<'_>, mode: usize) -> Result<(), Errno> {
    ioctl_value(fd, 0x4B45, mode).map(drop)
}

/// Take (or give back) control of a DRM device's display, so another
/// program (the kernel's text console, another compositor) can draw.
pub fn drm_master(card: BorrowedFd<'_>, take: bool) -> Result<(), Errno> {
    const DRM_IOCTL_SET_MASTER: usize = 0x641e;
    const DRM_IOCTL_DROP_MASTER: usize = 0x641f;
    ioctl_value(card, if take { DRM_IOCTL_SET_MASTER } else { DRM_IOCTL_DROP_MASTER }, 0).map(drop)
}

/// KDGETMODE: KD_TEXT or KD_GRAPHICS, of the terminal `fd` is.
pub fn kd_mode(fd: BorrowedFd<'_>) -> Result<usize, Errno> {
    const KDGETMODE: usize = 0x4B3B;
    let mut mode: i32 = 0;
    // SAFETY: KDGETMODE writes one int into `mode`.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), KDGETMODE, &mut mode as *mut i32 as usize, 0, 0) })?;
    usize::try_from(mode).map_err(|_negative| EINVAL)
}

/// Whether the terminal turns "\n" into "\r\n" itself (OPOST and ONLCR, a
/// terminal's normal state). Programs that left it raw turn that off; then
/// text must carry its own "\r".
pub fn adds_carriage_returns(fd: BorrowedFd<'_>) -> bool {
    const OPOST: u32 = 0o1;
    const ONLCR: u32 = 0o4;
    termios(fd).map(|t| t.oflag & (OPOST | ONLCR) == (OPOST | ONLCR)).unwrap_or(false)
}

/// Text ready to write on a terminal: "\n" as is if it adds the "\r", else "\r\n".
pub fn terminal_text(fd: BorrowedFd<'_>, text: &str) -> String {
    let plain = text.replace("\r\n", "\n");
    if adds_carriage_returns(fd) {
        plain
    } else {
        plain.replace('\n', "\r\n")
    }
}

/// Send `signal` to every process but init and the caller (kill(-1)): what
/// init does at shutdown.
pub fn kill_all(signal: i32) -> Result<(), Errno> {
    let s = usize::try_from(signal).map_err(|_negative| EINVAL)?;
    // SAFETY: plain integer arguments; pid -1 means every process we may signal.
    check(unsafe { syscall5(SYS_KILL, usize::MAX, s, 0, 0, 0) }).map(drop)
}

/// Make a named pipe (FIFO) at `path` with `mode` (as mknod would).
pub fn mkfifo(path: &str, mode: u32) -> Result<(), Errno> {
    const SYS_MKNODAT: usize = 259;
    const AT_FDCWD: isize = -100;
    const S_IFIFO: u32 = 0o010_000;
    let p = cstring(path)?;
    // SAFETY: mknodat(AT_FDCWD, path, S_IFIFO | mode, 0): only `path` is read,
    // a valid NUL-terminated string that outlives the call.
    check(unsafe { syscall5(SYS_MKNODAT, AT_FDCWD.cast_unsigned(), p.as_ptr() as usize, usize::try_from(S_IFIFO | (mode & 0o777)).unwrap_or(0), 0, 0) }).map(drop)
}

/// Ignore SIGHUP (the terminal hanging up), so this process outlives its session.
pub fn ignore_hangup() -> Result<(), Errno> {
    const SYS_RT_SIGACTION: usize = 13;
    const SIGHUP: usize = 1;
    const SIG_IGN: usize = 1;
    // The kernel's struct sigaction on x86_64: handler, flags, restorer, mask.
    let act: [usize; 4] = [SIG_IGN, 0, 0, 0];
    // SAFETY: rt_sigaction reads one struct sigaction (four words) from
    // `act`, which is live; no old action is asked for; sigsetsize is 8.
    check(unsafe { syscall5(SYS_RT_SIGACTION, SIGHUP, act.as_ptr() as usize, 0, 8, 0) }).map(drop)
}

/// Tell the kernel a partition's new extent (BLKPG_RESIZE_PARTITION, what
/// `partx -u` does): works while it's mounted. `disk` is the whole disk;
/// start and length are in bytes; `number` is the partition's number.
pub fn resize_partition(disk: BorrowedFd<'_>, number: i32, start: i64, length: i64) -> Result<(), Errno> {
    const BLKPG: usize = 0x1269;
    const BLKPG_RESIZE_PARTITION: i32 = 3;
    /// struct blkpg_partition: start, length, pno, devname[64], volname[64].
    #[repr(C)]
    struct Partition {
        start: i64,
        length: i64,
        pno: i32,
        devname: [u8; 64],
        volname: [u8; 64],
    }
    /// struct blkpg_ioctl_arg: op, flags, datalen, data.
    #[repr(C)]
    struct Arg {
        op: i32,
        flags: i32,
        datalen: i32,
        data: *mut Partition,
    }
    let mut part = Partition { start, length, pno: number, devname: [0; 64], volname: [0; 64] };
    let mut arg = Arg { op: BLKPG_RESIZE_PARTITION, flags: 0, datalen: i32::try_from(std::mem::size_of::<Partition>()).unwrap_or(0), data: &mut part };
    // SAFETY: BLKPG reads one struct blkpg_ioctl_arg from `arg`, and through
    // its pointer one struct blkpg_partition from `part`; both are live and
    // repr(C), laid out as the kernel's (x86_64).
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(disk), BLKPG, &mut arg as *mut Arg as usize, 0, 0) }).map(drop)
}
