//! Playing sound through ALSA's kernel interface directly (/dev/snd/pcmC*D*p),
//! with no sound library: set the hardware parameters (16-bit little-endian
//! samples, interleaved, a rate and channel count, a short buffer), then
//! write frames. Playback only: Asta never opens capture devices.

use crate::{check, fd_arg, syscall5, Errno, EINTR};
use std::fs::{File, OpenOptions};
use std::os::fd::AsFd;

const SYS_IOCTL: usize = 16;
const EPIPE: Errno = Errno(32);
const EAGAIN: Errno = Errno(11);
const ESTRPIPE: Errno = Errno(86);

// _IOWR('A', 0x11, struct snd_pcm_hw_params) (608 bytes), _IO('A', 0x40),
// _IO('A', 0x44), _IOW('A', 0x50, struct snd_xferi) (24 bytes).
const HW_PARAMS: usize = 0xC260_4111;
const PREPARE: usize = 0x4140;
const DRAIN: usize = 0x4144;
const WRITEI_FRAMES: usize = 0x4018_4150;

const ACCESS_RW_INTERLEAVED: usize = 3;
const FORMAT_S16_LE: usize = 2;
const SUBFORMAT_STD: usize = 0;
// Interval parameters, counted from SNDRV_PCM_HW_PARAM_SAMPLE_BITS (8).
const CHANNELS: usize = 10 - 8;
const RATE: usize = 11 - 8;
const PERIOD_SIZE: usize = 13 - 8;
const PERIODS: usize = 15 - 8;
const BUFFER_SIZE: usize = 17 - 8;

#[repr(C)]
#[derive(Clone, Copy)]
struct Mask {
    bits: [u32; 8],
}

/// struct snd_interval: min, max, then the bit fields openmin, openmax,
/// integer, empty in one unsigned int.
#[repr(C)]
#[derive(Clone, Copy)]
struct Interval {
    min: u32,
    max: u32,
    flags: u32,
}

const INTEGER: u32 = 1 << 2;

/// struct snd_pcm_hw_params (x86_64: 608 bytes).
#[repr(C)]
struct HwParams {
    flags: u32,
    masks: [Mask; 3],
    mres: [Mask; 5],
    intervals: [Interval; 12],
    ires: [Interval; 9],
    rmask: u32,
    cmask: u32,
    info: u32,
    msbits: u32,
    rate_num: u32,
    rate_den: u32,
    fifo_size: u64,
    sync: [u8; 16],
    reserved: [u8; 48],
}

/// struct snd_xferi.
#[repr(C)]
struct XferI {
    result: i64,
    buf: *const i16,
    frames: u64,
}

impl HwParams {
    /// Anything goes (alsa-lib's snd_pcm_hw_params_any).
    fn any() -> HwParams {
        HwParams {
            flags: 0,
            masks: [Mask { bits: [u32::MAX; 8] }; 3],
            mres: [Mask { bits: [0; 8] }; 5],
            intervals: [Interval { min: 0, max: u32::MAX, flags: 0 }; 12],
            ires: [Interval { min: 0, max: 0, flags: 0 }; 9],
            rmask: u32::MAX,
            cmask: 0,
            info: u32::MAX,
            msbits: 0,
            rate_num: 0,
            rate_den: 0,
            fifo_size: 0,
            sync: [0; 16],
            reserved: [0; 48],
        }
    }

    fn only(&mut self, mask: usize, bit: usize) {
        if let Some(m) = self.masks.get_mut(mask) {
            m.bits = [0; 8];
            if let Some(word) = m.bits.get_mut(bit / 32) {
                *word = 1 << (bit % 32);
            }
        }
    }

    fn range(&mut self, interval: usize, min: u32, max: u32) {
        if let Some(i) = self.intervals.get_mut(interval) {
            *i = Interval { min, max, flags: INTEGER };
        }
    }
}

/// An open playback device.
pub struct Pcm {
    file: File,
    pub rate: u32,
    pub channels: u32,
}

fn ioctl(file: &File, request: usize, arg: usize) -> Result<usize, Errno> {
    // SAFETY: every caller passes a request whose argument is either nothing
    // (PREPARE, DRAIN) or a pointer to a live repr(C) struct of the size the
    // request number encodes, laid out as the kernel's on x86_64 (sizes
    // checked by the tests); ELEM_LIST's pids points to `space` live IDs.
    check(unsafe { syscall5(SYS_IOCTL, fd_arg(file.as_fd()), request, arg, 0, 0) })
}

/// Playback devices (/dev/snd/pcmC<card>D<device>p), lowest card and device first.
pub fn playback_devices() -> Vec<String> {
    let mut found: Vec<(u32, u32, String)> = std::fs::read_dir("/dev/snd")
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let rest = name.strip_prefix("pcmC")?.strip_suffix('p')?;
                    let (card, device) = rest.split_once('D')?;
                    Some((card.parse().ok()?, device.parse().ok()?, format!("/dev/snd/{}", name)))
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found.into_iter().map(|(_, _, p)| p).collect()
}

impl Pcm {
    /// Open `path` for 16-bit interleaved playback at `rate` with
    /// `channels`, buffering about `buffer_ms` milliseconds.
    pub fn open(path: &str, rate: u32, channels: u32, buffer_ms: u32) -> Result<Pcm, Errno> {
        let file = OpenOptions::new().write(true).open(path).map_err(|e| Errno(e.raw_os_error().unwrap_or(5)))?;
        let mut p = HwParams::any();
        p.only(0, ACCESS_RW_INTERLEAVED);
        p.only(1, FORMAT_S16_LE);
        p.only(2, SUBFORMAT_STD);
        p.range(CHANNELS, channels, channels);
        p.range(RATE, rate, rate);
        // A buffer of about buffer_ms in 2 to 8 periods. Left open, the
        // kernel picks its smallest period: thousands of interrupts a second.
        let frames = u32::try_from(u64::from(rate).saturating_mul(u64::from(buffer_ms.max(20))) / 1000).unwrap_or(u32::MAX);
        p.range(BUFFER_SIZE, frames / 2, frames);
        p.range(PERIOD_SIZE, frames / 8, frames / 2);
        p.range(PERIODS, 2, 8);
        ioctl(&file, HW_PARAMS, &mut p as *mut HwParams as usize)?;
        ioctl(&file, PREPARE, 0)?;
        Ok(Pcm { file, rate, channels })
    }

    /// Write interleaved samples (a whole number of frames); waits while the
    /// buffer is full. After an underrun the device is prepared again.
    pub fn write(&self, samples: &[i16]) -> Result<(), Errno> {
        let per_frame = usize::try_from(self.channels).unwrap_or(1).max(1);
        let whole = samples.len().checked_div(per_frame).unwrap_or(0).saturating_mul(per_frame);
        let mut rest = samples.get(..whole).unwrap_or(&[]);
        while !rest.is_empty() {
            let mut x = XferI { result: 0, buf: rest.as_ptr(), frames: u64::try_from(rest.len().checked_div(per_frame).unwrap_or(0)).unwrap_or(0) };
            match ioctl(&self.file, WRITEI_FRAMES, &mut x as *mut XferI as usize) {
                Ok(_) => {
                    let done = usize::try_from(x.result).unwrap_or(0).saturating_mul(per_frame);
                    rest = rest.get(done..).unwrap_or(&[]);
                }
                Err(EINTR) | Err(EAGAIN) => {}
                Err(EPIPE) | Err(ESTRPIPE) => {
                    ioctl(&self.file, PREPARE, 0)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Play out what's buffered, then stop.
    pub fn drain(&self) -> Result<(), Errno> {
        match ioctl(&self.file, DRAIN, 0) {
            Ok(_) | Err(EPIPE) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Open the first playback device that takes `rate` and `channels`.
pub fn open_default(rate: u32, channels: u32, buffer_ms: u32) -> Result<Pcm, Errno> {
    let mut last = Errno(19); // ENODEV: no sound card
    for dev in playback_devices() {
        match Pcm::open(&dev, rate, channels, buffer_ms) {
            Ok(p) => return Ok(p),
            Err(e) => last = e,
        }
    }
    Err(last)
}

// ------------------------------------------------------------------ mixer levels

// _IOWR('U', 0x10/0x11/0x13, struct snd_ctl_elem_list (80) / _info (272) / _value (1224)).
const ELEM_LIST: usize = 0xC050_5510;
const ELEM_INFO: usize = 0xC110_5511;
const ELEM_WRITE: usize = 0xC4C8_5513;
const IFACE_MIXER: i32 = 2;
const TYPE_BOOLEAN: i32 = 1;
const TYPE_INTEGER: i32 = 2;
const ACCESS_WRITE: u32 = 1 << 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct ElemId {
    numid: u32,
    iface: i32,
    device: u32,
    subdevice: u32,
    name: [u8; 44],
    index: u32,
}

#[repr(C)]
struct ElemList {
    offset: u32,
    space: u32,
    used: u32,
    count: u32,
    pids: *mut ElemId,
    reserved: [u8; 50],
}

#[repr(C)]
struct ElemInfo {
    id: ElemId,
    kind: i32,
    access: u32,
    count: u32,
    owner: i32,
    /// The union: for integers, min, max, step.
    value: [i64; 16],
    reserved: [u8; 64],
}

#[repr(C)]
struct ElemValue {
    id: ElemId,
    indirect: u32,
    value: [i64; 128],
    reserved: [u8; 128],
}

const NO_ID: ElemId = ElemId { numid: 0, iface: 0, device: 0, subdevice: 0, name: [0; 44], index: 0 };

/// Outputs on (playback switches), and their volumes at 80%: ALSA starts
/// every card muted, for a mixer program to set. Never microphones, line
/// inputs or capture. Returns how many controls were set.
pub fn set_default_levels(control: &str) -> Result<usize, Errno> {
    let file = OpenOptions::new().read(true).write(true).open(control).map_err(|e| Errno(e.raw_os_error().unwrap_or(5)))?;
    let mut list = ElemList { offset: 0, space: 0, used: 0, count: 0, pids: std::ptr::null_mut(), reserved: [0; 50] };
    ioctl(&file, ELEM_LIST, &mut list as *mut ElemList as usize)?;
    let mut ids = vec![NO_ID; usize::try_from(list.count.min(1024)).unwrap_or(0)];
    list.space = u32::try_from(ids.len()).unwrap_or(0);
    list.pids = ids.as_mut_ptr();
    ioctl(&file, ELEM_LIST, &mut list as *mut ElemList as usize)?;
    let mut set: usize = 0;
    for id in ids.iter().take(usize::try_from(list.used).unwrap_or(0)) {
        let name = String::from_utf8_lossy(id.name.split(|b| *b == 0).next().unwrap_or(&[])).into_owned();
        let output = name.ends_with("Playback Switch") || name.ends_with("Playback Volume");
        let input = ["Mic", "Line", "Capture", "Beep", "Loopback", "Boost", "CD", "Aux"].iter().any(|w| name.contains(w));
        if id.iface != IFACE_MIXER || !output || input {
            continue;
        }
        let mut info = ElemInfo { id: *id, kind: 0, access: 0, count: 0, owner: 0, value: [0; 16], reserved: [0; 64] };
        if ioctl(&file, ELEM_INFO, &mut info as *mut ElemInfo as usize).is_err() || info.access & ACCESS_WRITE == 0 {
            continue;
        }
        let level = match info.kind {
            TYPE_BOOLEAN => 1,
            TYPE_INTEGER => {
                let (min, max) = (info.value[0], info.value[1]);
                min.saturating_add(max.saturating_sub(min).saturating_mul(4) / 5)
            }
            _ => continue,
        };
        let mut v = ElemValue { id: *id, indirect: 0, value: [0; 128], reserved: [0; 128] };
        for slot in v.value.iter_mut().take(usize::try_from(info.count).unwrap_or(0)) {
            *slot = level;
        }
        if ioctl(&file, ELEM_WRITE, &mut v as *mut ElemValue as usize).is_ok() {
            set = set.saturating_add(1);
        }
    }
    Ok(set)
}

/// The cards' control devices (/dev/snd/controlC<N>).
pub fn controls() -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir("/dev/snd")
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("controlC")).map(|n| format!("/dev/snd/{}", n)).collect())
        .unwrap_or_default();
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    #[test]
    fn structs_match_the_kernels_sizes() {
        assert_eq!(std::mem::size_of::<super::HwParams>(), 608);
        assert_eq!(std::mem::size_of::<super::XferI>(), 24);
        assert_eq!(std::mem::size_of::<super::Interval>(), 12);
        assert_eq!(std::mem::size_of::<super::ElemId>(), 64);
        assert_eq!(std::mem::size_of::<super::ElemList>(), 80);
        assert_eq!(std::mem::size_of::<super::ElemInfo>(), 272);
        assert_eq!(std::mem::size_of::<super::ElemValue>(), 1224);
    }
}
