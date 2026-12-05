//! Kernel mode setting (DRM/KMS) for a software-rendered display: find a
//! connected output, make a "dumb" buffer, map it, show it, and tell the
//! device which parts changed. Also fd passing for Wayland, memfd, and the
//! evdev axis ioctl. Every structure is the kernel's x86_64 layout, checked
//! against the size encoded in its ioctl number.

use crate::{check, fd_arg, syscall5, Errno, EINVAL};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

const SYS_IOCTL: usize = 16;
const SYS_MMAP: usize = 9;
const SYS_MUNMAP: usize = 11;
const SYS_SENDMSG: usize = 46;
const SYS_RECVMSG: usize = 47;
const SYS_MEMFD_CREATE: usize = 319;

/// _IOWR('d', nr, size)
const fn drm_iowr(nr: usize, size: usize) -> usize {
    (3 << 30) | (size << 16) | (0x64 << 8) | nr
}

/// The size field of an ioctl number.
const fn ioc_size(req: usize) -> usize {
    (req >> 16) & 0x3fff
}

/// Marker for plain kernel structures: repr(C), no references, any bit
/// pattern valid, so the kernel may read and write them.
///
/// # Safety
/// Implement only for repr(C) structs of integers and integer arrays.
unsafe trait Plain: Sized {}

/// One ioctl whose argument is a single plain structure of exactly the size
/// the request number declares (so the kernel can't write past it).
fn ioctl_struct<T: Plain>(fd: BorrowedFd<'_>, req: usize, arg: &mut T) -> Result<(), Errno> {
    if ioc_size(req) != std::mem::size_of::<T>() {
        return Err(EINVAL);
    }
    // SAFETY: `arg` is a live, exclusively borrowed repr(C) value of exactly the
    // size the request declares; T: Plain means any bytes the kernel writes are valid.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(fd), req, arg as *mut T as usize, 0, 0) }).map(drop)
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct CardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for CardRes {}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct GetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for GetConnector {}

/// The kernel's `struct drm_mode_modeinfo`.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeInfo {
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub hskew: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub vscan: u16,
    pub vrefresh: u32,
    pub flags: u32,
    pub kind: u32,
    pub name: [u8; 32],
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for ModeInfo {}

pub const MODE_TYPE_PREFERRED: u32 = 1 << 3;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct GetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for GetEncoder {}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct CreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for CreateDumb {}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct MapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for MapDumb {}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FbCmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for FbCmd {}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Crtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: ModeInfo,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for Crtc {}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FbDirty {
    fb_id: u32,
    flags: u32,
    color: u32,
    num_clips: u32,
    clips_ptr: u64,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for FbDirty {}

/// A rectangle for `dirty`: x1,y1 inclusive, x2,y2 exclusive.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct ClipRect {
    pub x1: u16,
    pub y1: u16,
    pub x2: u16,
    pub y2: u16,
}

const GETRESOURCES: usize = drm_iowr(0xA0, 64);
const SETCRTC: usize = drm_iowr(0xA2, 104);
const GETENCODER: usize = drm_iowr(0xA6, 20);
const GETCONNECTOR: usize = drm_iowr(0xA7, 80);
const ADDFB: usize = drm_iowr(0xAE, 28);
const DIRTYFB: usize = drm_iowr(0xB1, 24);
const CREATE_DUMB: usize = drm_iowr(0xB2, 32);
const MAP_DUMB: usize = drm_iowr(0xB3, 16);

pub struct Resources {
    pub crtcs: Vec<u32>,
    pub connectors: Vec<u32>,
}

pub struct Connector {
    pub id: u32,
    pub connected: bool,
    pub encoder_id: u32,
    pub encoders: Vec<u32>,
    pub modes: Vec<ModeInfo>,
}

/// Fill `n` u32s from the kernel: a vector of exactly that many, as a pointer.
fn u32_buf(n: u32) -> Vec<u32> {
    vec![0u32; usize::try_from(n).unwrap_or(0).min(4096)]
}

fn ptr<T>(v: &mut [T]) -> u64 {
    v.as_mut_ptr() as u64
}

fn count<T>(v: &[T]) -> u32 {
    u32::try_from(v.len()).unwrap_or(0)
}

pub fn resources(card: BorrowedFd<'_>) -> Result<Resources, Errno> {
    for _ in 0..4 {
        let mut r = CardRes::default();
        ioctl_struct(card, GETRESOURCES, &mut r)?;
        let (mut fbs, mut crtcs, mut conns, mut encs) = (u32_buf(r.count_fbs), u32_buf(r.count_crtcs), u32_buf(r.count_connectors), u32_buf(r.count_encoders));
        let mut r2 = CardRes {
            fb_id_ptr: ptr(&mut fbs),
            crtc_id_ptr: ptr(&mut crtcs),
            connector_id_ptr: ptr(&mut conns),
            encoder_id_ptr: ptr(&mut encs),
            count_fbs: count(&fbs),
            count_crtcs: count(&crtcs),
            count_connectors: count(&conns),
            count_encoders: count(&encs),
            ..CardRes::default()
        };
        // The kernel writes at most count_* entries through each pointer;
        // every buffer above holds exactly that many.
        ioctl_struct(card, GETRESOURCES, &mut r2)?;
        // If something was added in between, the counts grew: try again.
        if r2.count_crtcs <= count(&crtcs) && r2.count_connectors <= count(&conns) {
            crtcs.truncate(usize::try_from(r2.count_crtcs).unwrap_or(0));
            conns.truncate(usize::try_from(r2.count_connectors).unwrap_or(0));
            return Ok(Resources { crtcs, connectors: conns });
        }
    }
    Err(Errno(11)) // EAGAIN
}

pub fn connector(card: BorrowedFd<'_>, id: u32) -> Result<Connector, Errno> {
    for _ in 0..4 {
        let mut c = GetConnector { connector_id: id, ..GetConnector::default() };
        ioctl_struct(card, GETCONNECTOR, &mut c)?;
        let mut modes = vec![ModeInfo::default(); usize::try_from(c.count_modes).unwrap_or(0).min(256)];
        let mut encoders = u32_buf(c.count_encoders);
        let mut props = u32_buf(c.count_props);
        let mut values = vec![0u64; props.len()];
        let mut c2 = GetConnector {
            connector_id: id,
            modes_ptr: ptr(&mut modes),
            count_modes: count(&modes),
            encoders_ptr: ptr(&mut encoders),
            count_encoders: count(&encoders),
            props_ptr: ptr(&mut props),
            prop_values_ptr: ptr(&mut values),
            count_props: count(&props),
            ..GetConnector::default()
        };
        ioctl_struct(card, GETCONNECTOR, &mut c2)?;
        if c2.count_modes <= count(&modes) && c2.count_encoders <= count(&encoders) && c2.count_props <= count(&props) {
            modes.truncate(usize::try_from(c2.count_modes).unwrap_or(0));
            encoders.truncate(usize::try_from(c2.count_encoders).unwrap_or(0));
            return Ok(Connector { id, connected: c2.connection == 1, encoder_id: c2.encoder_id, encoders, modes });
        }
    }
    Err(Errno(11))
}

/// The CRTCs an encoder can drive, as a bitmask over `resources().crtcs`.
pub fn encoder_crtcs(card: BorrowedFd<'_>, id: u32) -> Result<(u32, u32), Errno> {
    let mut e = GetEncoder { encoder_id: id, ..GetEncoder::default() };
    ioctl_struct(card, GETENCODER, &mut e)?;
    Ok((e.crtc_id, e.possible_crtcs))
}

/// A dumb (CPU-drawn) 32-bit buffer, mapped into our memory.
pub struct DumbBuffer {
    pub handle: u32,
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
    map: Mapping,
}

impl DumbBuffer {
    pub fn pixels(&mut self) -> &mut [u8] {
        self.map.bytes()
    }
}

pub fn create_dumb(card: BorrowedFd<'_>, width: u32, height: u32) -> Result<DumbBuffer, Errno> {
    let mut c = CreateDumb { width, height, bpp: 32, ..CreateDumb::default() };
    ioctl_struct(card, CREATE_DUMB, &mut c)?;
    let mut m = MapDumb { handle: c.handle, ..MapDumb::default() };
    ioctl_struct(card, MAP_DUMB, &mut m)?;
    let len = usize::try_from(c.size).map_err(|_too_big| EINVAL)?;
    let map = Mapping::new(card, len, m.offset)?;
    Ok(DumbBuffer { handle: c.handle, pitch: c.pitch, width, height, map })
}

/// Register a buffer as a framebuffer (XRGB8888); returns its id.
pub fn add_framebuffer(card: BorrowedFd<'_>, buf: &DumbBuffer) -> Result<u32, Errno> {
    let mut f = FbCmd { width: buf.width, height: buf.height, pitch: buf.pitch, bpp: 32, depth: 24, handle: buf.handle, ..FbCmd::default() };
    ioctl_struct(card, ADDFB, &mut f)?;
    Ok(f.fb_id)
}

pub fn set_crtc(card: BorrowedFd<'_>, crtc: u32, fb: u32, connector: u32, mode: ModeInfo) -> Result<(), Errno> {
    let mut connectors = [connector];
    let mut c = Crtc { set_connectors_ptr: ptr(&mut connectors), count_connectors: 1, crtc_id: crtc, fb_id: fb, mode_valid: 1, mode, ..Crtc::default() };
    // The kernel reads one u32 through set_connectors_ptr; `connectors` holds one.
    ioctl_struct(card, SETCRTC, &mut c)
}

/// Tell the device which parts of the framebuffer changed (virtio-gpu only
/// copies those to the host's window).
pub fn dirty(card: BorrowedFd<'_>, fb: u32, clips: &[ClipRect]) -> Result<(), Errno> {
    let mut clips: Vec<ClipRect> = clips.iter().copied().take(256).collect();
    let mut d = FbDirty { fb_id: fb, num_clips: count(&clips), clips_ptr: ptr(&mut clips), ..FbDirty::default() };
    // The kernel reads num_clips rectangles; `clips` holds exactly that many.
    match ioctl_struct(card, DIRTYFB, &mut d) {
        Err(Errno(38)) => Ok(()), // ENOSYS: this device doesn't need it
        other => other,
    }
}

/// A shared mapping of a device's memory, unmapped on drop.
pub struct Mapping {
    addr: usize,
    len: usize,
}

impl Mapping {
    fn new(fd: BorrowedFd<'_>, len: usize, offset: u64) -> Result<Mapping, Errno> {
        const PROT_READ_WRITE: usize = 0x3;
        const MAP_SHARED: usize = 0x1;
        if len == 0 {
            return Err(EINVAL);
        }
        let off = usize::try_from(offset).map_err(|_too_big| EINVAL)?;
        let ret: isize;
        // SAFETY: mmap with a null hint, so the kernel picks fresh address space
        // that aliases nothing of ours; six arguments, r9 holds the offset.
        unsafe {
            core::arch::asm!(
                "syscall",
                inlateout("rax") SYS_MMAP => ret,
                in("rdi") 0usize, in("rsi") len, in("rdx") PROT_READ_WRITE, in("r10") MAP_SHARED, in("r8") fd_arg(fd), in("r9") off,
                lateout("rcx") _, lateout("r11") _,
                options(nostack)
            )
        };
        let addr = check(ret)?;
        Ok(Mapping { addr, len })
    }

    pub fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: [addr, addr+len) is a live mapping owned by self until drop,
        // and `&mut self` makes this the only borrow of it.
        unsafe { std::slice::from_raw_parts_mut(self.addr as *mut u8, self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly the region mmap gave us, once.
        unsafe {
            syscall5(SYS_MUNMAP, self.addr, self.len, 0, 0, 0);
        }
    }
}

// ------------------------------------------------------------------ fd passing (Wayland)

#[repr(C)]
struct IoVec {
    base: usize,
    len: usize,
}

#[repr(C)]
struct MsgHdr {
    name: usize,
    namelen: u32,
    iov: usize,
    iovlen: usize,
    control: usize,
    controllen: usize,
    flags: i32,
}

const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const MAX_FDS: usize = 28;
/// cmsghdr (16 bytes) + up to MAX_FDS ints, 8-byte aligned.
const CMSG_SPACE: usize = 16 + MAX_FDS * 4;

/// Send bytes and file descriptors over a Unix socket.
pub fn send_with_fds(sock: BorrowedFd<'_>, data: &[u8], fds: &[BorrowedFd<'_>]) -> Result<usize, Errno> {
    if fds.len() > MAX_FDS {
        return Err(EINVAL);
    }
    let mut iov = IoVec { base: data.as_ptr() as usize, len: data.len() };
    let mut control = [0u64; CMSG_SPACE / 8];
    let fd_bytes = fds.len().saturating_mul(4);
    let cmsg_len = 16usize.saturating_add(fd_bytes);
    if !fds.is_empty() {
        let bytes: Vec<u8> = (cmsg_len as u64)
            .to_ne_bytes()
            .into_iter()
            .chain(SOL_SOCKET.to_ne_bytes())
            .chain(SCM_RIGHTS.to_ne_bytes())
            .chain(fds.iter().flat_map(|f| f.as_raw_fd().to_ne_bytes()))
            .collect();
        for (i, chunk) in bytes.chunks(8).enumerate() {
            let mut word = [0u8; 8];
            word.iter_mut().zip(chunk).for_each(|(w, b)| *w = *b);
            if let Some(slot) = control.get_mut(i) {
                *slot = u64::from_ne_bytes(word);
            }
        }
    }
    let controllen = if fds.is_empty() { 0 } else { cmsg_len.next_multiple_of(8) };
    let msg = MsgHdr {
        name: 0,
        namelen: 0,
        iov: &mut iov as *mut IoVec as usize,
        iovlen: 1,
        control: if fds.is_empty() { 0 } else { control.as_mut_ptr() as usize },
        controllen,
        flags: 0,
    };
    const MSG_NOSIGNAL: usize = 0x4000;
    // SAFETY: msg points at a live iovec describing `data`, and a control
    // buffer of `controllen` initialised bytes; the kernel only reads them.
    check(unsafe { syscall5(SYS_SENDMSG, fd_arg(sock), &msg as *const MsgHdr as usize, MSG_NOSIGNAL, 0, 0) })
}

/// Receive bytes, and any file descriptors sent with them (close-on-exec).
pub fn recv_with_fds(sock: BorrowedFd<'_>, buf: &mut [u8]) -> Result<(usize, Vec<OwnedFd>), Errno> {
    let mut iov = IoVec { base: buf.as_mut_ptr() as usize, len: buf.len() };
    let mut control = [0u64; CMSG_SPACE / 8];
    let mut msg = MsgHdr {
        name: 0,
        namelen: 0,
        iov: &mut iov as *mut IoVec as usize,
        iovlen: 1,
        control: control.as_mut_ptr() as usize,
        controllen: CMSG_SPACE,
        flags: 0,
    };
    const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;
    // SAFETY: the kernel writes at most buf.len() bytes through the iovec and
    // at most CMSG_SPACE bytes into `control`; both are live and exclusive.
    let n = check(unsafe { syscall5(SYS_RECVMSG, fd_arg(sock), &mut msg as *mut MsgHdr as usize, MSG_CMSG_CLOEXEC, 0, 0) })?;
    let mut fds = Vec::new();
    let bytes: Vec<u8> = control.iter().flat_map(|w| w.to_ne_bytes()).collect();
    let used = msg.controllen.min(bytes.len());
    let mut off = 0usize;
    while off.saturating_add(16) <= used {
        let Some(len_bytes) = bytes.get(off..off.saturating_add(8)) else { break };
        let len = usize::try_from(u64::from_ne_bytes(len_bytes.try_into().unwrap_or([0; 8]))).unwrap_or(0);
        let level = bytes.get(off.saturating_add(8)..off.saturating_add(12)).map(|b| i32::from_ne_bytes(b.try_into().unwrap_or([0; 4])));
        let kind = bytes.get(off.saturating_add(12)..off.saturating_add(16)).map(|b| i32::from_ne_bytes(b.try_into().unwrap_or([0; 4])));
        if len < 16 || off.saturating_add(len) > used {
            break;
        }
        if level == Some(SOL_SOCKET) && kind == Some(SCM_RIGHTS) {
            let data = bytes.get(off.saturating_add(16)..off.saturating_add(len)).unwrap_or(&[]);
            for c in data.chunks_exact(4) {
                let raw = i32::from_ne_bytes(c.try_into().unwrap_or([0xff; 4]));
                if raw >= 0 {
                    // SAFETY: SCM_RIGHTS just installed this descriptor in our
                    // table for us; nothing else owns it.
                    fds.push(unsafe { OwnedFd::from_raw_fd(raw) });
                }
            }
        }
        off = off.saturating_add(len.next_multiple_of(8));
    }
    Ok((n, fds))
}

/// An anonymous memory file (for a Wayland client's shared buffers).
pub fn memfd(name: &str) -> Result<OwnedFd, Errno> {
    const MFD_CLOEXEC: usize = 1;
    const MFD_ALLOW_SEALING: usize = 2;
    let c = std::ffi::CString::new(name).map_err(|_nul| EINVAL)?;
    // SAFETY: a valid NUL-terminated name that outlives the call.
    let fd = check(unsafe { syscall5(SYS_MEMFD_CREATE, c.as_ptr() as usize, MFD_CLOEXEC | MFD_ALLOW_SEALING, 0, 0, 0) })?;
    let fd = i32::try_from(fd).map_err(|_too_big| EINVAL)?;
    // SAFETY: the kernel just returned this descriptor to us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

// ------------------------------------------------------------------ evdev

/// The kernel's `struct input_absinfo`.
#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct AbsInfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}
// SAFETY: repr(C), integers only.
unsafe impl Plain for AbsInfo {}

/// The range of an absolute axis (ABS_X = 0, ABS_Y = 1) of an input device.
pub fn abs_info(dev: BorrowedFd<'_>, axis: u8) -> Result<AbsInfo, Errno> {
    // EVIOCGABS(axis) = _IOR('E', 0x40 + axis, struct input_absinfo)
    let req = (2usize << 30) | (24usize << 16) | (0x45usize << 8) | (0x40usize + usize::from(axis));
    let mut a = AbsInfo::default();
    ioctl_struct(dev, req, &mut a)?;
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_match_the_ioctl_numbers() {
        assert_eq!(std::mem::size_of::<CardRes>(), ioc_size(GETRESOURCES));
        assert_eq!(std::mem::size_of::<GetConnector>(), ioc_size(GETCONNECTOR));
        assert_eq!(std::mem::size_of::<ModeInfo>(), 68);
        assert_eq!(std::mem::size_of::<GetEncoder>(), ioc_size(GETENCODER));
        assert_eq!(std::mem::size_of::<CreateDumb>(), ioc_size(CREATE_DUMB));
        assert_eq!(std::mem::size_of::<MapDumb>(), ioc_size(MAP_DUMB));
        assert_eq!(std::mem::size_of::<FbCmd>(), ioc_size(ADDFB));
        assert_eq!(std::mem::size_of::<Crtc>(), ioc_size(SETCRTC));
        assert_eq!(std::mem::size_of::<FbDirty>(), ioc_size(DIRTYFB));
        assert_eq!(std::mem::size_of::<MsgHdr>(), 56);
        assert_eq!(std::mem::size_of::<AbsInfo>(), 24);
        // The ioctl numbers the kernel headers give.
        assert_eq!(GETRESOURCES, 0xC040_64A0);
        assert_eq!(CREATE_DUMB, 0xC020_64B2);
    }

    #[test]
    fn fds_survive_a_socket_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read, Seek, Write};
        use std::os::fd::AsFd;
        let (a, b) = std::os::unix::net::UnixStream::pair()?;
        let mut f = std::fs::File::from(memfd("test")?);
        f.write_all(b"shared")?;
        send_with_fds(a.as_fd(), b"hello", &[f.as_fd()])?;
        let mut buf = [0u8; 16];
        let (n, fds) = recv_with_fds(b.as_fd(), &mut buf)?;
        assert_eq!(buf.get(..n), Some(&b"hello"[..]));
        assert_eq!(fds.len(), 1);
        let mut got = std::fs::File::from(fds.into_iter().next().ok_or("no fd")?);
        got.seek(std::io::SeekFrom::Start(0))?;
        let mut s = String::new();
        got.read_to_string(&mut s)?;
        assert_eq!(s, "shared");
        Ok(())
    }
}
