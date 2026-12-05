//! The UEFI interface AstaBoot needs, written from the UEFI specification:
//! the system table, boot services, console text in/out, the loaded image,
//! the simple file system, to read and start the kernel, and graphics output,
//! for the boot picture. All of AstaBoot's
//! `unsafe` is here, in small wrappers that check every status.

#![allow(clippy::upper_case_acronyms, reason = "UEFI's own names")]

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::ffi::c_void;

pub type Status = usize;
pub type Handle = *mut c_void;
pub type Event = *mut c_void;
pub const SUCCESS: Status = 0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Guid(pub u32, pub u16, pub u16, pub [u8; 8]);

const LOADED_IMAGE: Guid = Guid(0x5B1B_31A1, 0x9562, 0x11d2, [0x8E, 0x3F, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B]);
const SIMPLE_FS: Guid = Guid(0x964E_5B22, 0x6459, 0x11d2, [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B]);
const GRAPHICS_OUTPUT: Guid = Guid(0x9042_A9DE, 0x23DC, 0x4A38, [0x96, 0xFB, 0x7A, 0xDE, 0xD0, 0x80, 0x51, 0x6A]);

#[repr(C)]
struct TableHeader {
    signature: u64,
    revision: u32,
    size: u32,
    crc32: u32,
    reserved: u32,
}

#[repr(C)]
pub struct SystemTable {
    hdr: TableHeader,
    vendor: *const u16,
    revision: u32,
    con_in_handle: Handle,
    con_in: *mut TextInput,
    con_out_handle: Handle,
    con_out: *mut TextOutput,
    stderr_handle: Handle,
    stderr: *mut TextOutput,
    runtime: *mut c_void,
    boot: *mut BootServices,
    n_tables: usize,
    tables: *mut c_void,
}

#[repr(C)]
struct InputKey {
    scan: u16,
    unicode: u16,
}

#[repr(C)]
struct TextInput {
    reset: unsafe extern "efiapi" fn(*mut TextInput, bool) -> Status,
    read_key: unsafe extern "efiapi" fn(*mut TextInput, *mut InputKey) -> Status,
    wait_for_key: Event,
}

#[repr(C)]
struct TextOutput {
    reset: unsafe extern "efiapi" fn(*mut TextOutput, bool) -> Status,
    output_string: unsafe extern "efiapi" fn(*mut TextOutput, *const u16) -> Status,
}

#[repr(C)]
struct BootServices {
    hdr: TableHeader,
    raise_tpl: usize,
    restore_tpl: usize,
    allocate_pages: usize,
    free_pages: usize,
    get_memory_map: usize,
    allocate_pool: unsafe extern "efiapi" fn(u32, usize, *mut *mut u8) -> Status,
    free_pool: unsafe extern "efiapi" fn(*mut u8) -> Status,
    create_event: unsafe extern "efiapi" fn(u32, usize, *mut c_void, *mut c_void, *mut Event) -> Status,
    set_timer: unsafe extern "efiapi" fn(Event, u32, u64) -> Status,
    wait_for_event: unsafe extern "efiapi" fn(usize, *const Event, *mut usize) -> Status,
    signal_event: usize,
    close_event: unsafe extern "efiapi" fn(Event) -> Status,
    check_event: unsafe extern "efiapi" fn(Event) -> Status,
    install_protocol_interface: usize,
    reinstall_protocol_interface: usize,
    uninstall_protocol_interface: usize,
    handle_protocol: unsafe extern "efiapi" fn(Handle, *const Guid, *mut *mut c_void) -> Status,
    reserved: usize,
    register_protocol_notify: usize,
    locate_handle: usize,
    locate_device_path: usize,
    install_configuration_table: usize,
    load_image: unsafe extern "efiapi" fn(bool, Handle, *mut c_void, *const u8, usize, *mut Handle) -> Status,
    start_image: unsafe extern "efiapi" fn(Handle, *mut usize, *mut *mut u16) -> Status,
    exit: usize,
    unload_image: usize,
    exit_boot_services: usize,
    get_next_monotonic_count: usize,
    stall: unsafe extern "efiapi" fn(usize) -> Status,
    set_watchdog_timer: unsafe extern "efiapi" fn(usize, u64, usize, *const u16) -> Status,
    connect_controller: unsafe extern "efiapi" fn(Handle, *mut Handle, *mut c_void, bool) -> Status,
    disconnect_controller: usize,
    open_protocol: usize,
    close_protocol: usize,
    open_protocol_information: usize,
    protocols_per_handle: usize,
    locate_handle_buffer: unsafe extern "efiapi" fn(u32, *const Guid, *mut c_void, *mut usize, *mut *mut Handle) -> Status,
}

/// The Graphics Output Protocol: the screen as pixels.
#[repr(C)]
struct GraphicsOutput {
    query_mode: usize,
    set_mode: usize,
    blt: unsafe extern "efiapi" fn(*mut GraphicsOutput, *mut u32, u32, usize, usize, usize, usize, usize, usize, usize) -> Status,
    mode: *mut GraphicsMode,
}

#[repr(C)]
struct GraphicsMode {
    max_mode: u32,
    mode: u32,
    info: *mut GraphicsInfo,
}

#[repr(C)]
struct GraphicsInfo {
    version: u32,
    width: u32,
    height: u32,
}

/// The screen, when the firmware has one: its size, and a way to paint it.
/// Pixels are 0x00RRGGBB (the protocol's blue, green, red, reserved bytes).
pub struct Screen {
    gop: *mut GraphicsOutput,
    pub width: usize,
    pub height: usize,
}

impl Screen {
    /// One colour over a rectangle (clipped to the screen).
    pub fn fill(&self, x: usize, y: usize, w: usize, h: usize, colour: u32) {
        let w = w.min(self.width.saturating_sub(x));
        let h = h.min(self.height.saturating_sub(y));
        if w == 0 || h == 0 {
            return;
        }
        let mut pixel = colour;
        // SAFETY: Blt(EfiBltVideoFill = 0) reads one pixel from `pixel` and
        // writes only inside the screen: the rectangle was clipped above.
        unsafe { ((*self.gop).blt)(self.gop, &mut pixel, 0, 0, 0, x, y, w, h, 0) };
    }

    /// `pixels` (w wide, row after row) onto the screen at (x, y). Nothing is
    /// drawn unless the whole picture fits and the slice holds every pixel.
    pub fn draw(&self, pixels: &mut [u32], x: usize, y: usize, w: usize, h: usize) {
        let fits = x.checked_add(w).is_some_and(|r| r <= self.width) && y.checked_add(h).is_some_and(|b| b <= self.height);
        if !fits || w == 0 || h == 0 || w.checked_mul(h) != Some(pixels.len()) {
            return;
        }
        // SAFETY: Blt(EfiBltBufferToVideo = 2) reads w*h pixels from the
        // slice (its length was checked) with rows w*4 bytes apart, and
        // writes inside the screen (checked above).
        unsafe { ((*self.gop).blt)(self.gop, pixels.as_mut_ptr(), 2, 0, 0, x, y, w, h, w.saturating_mul(4)) };
    }
}

#[repr(C)]
struct LoadedImage {
    revision: u32,
    parent: Handle,
    system_table: *mut SystemTable,
    device: Handle,
    file_path: *mut c_void,
    reserved: *mut c_void,
    load_options_size: u32,
    load_options: *mut c_void,
}

#[repr(C)]
struct SimpleFs {
    revision: u64,
    open_volume: unsafe extern "efiapi" fn(*mut SimpleFs, *mut *mut FileProtocol) -> Status,
}

#[repr(C)]
struct FileProtocol {
    revision: u64,
    open: unsafe extern "efiapi" fn(*mut FileProtocol, *mut *mut FileProtocol, *const u16, u64, u64) -> Status,
    close: unsafe extern "efiapi" fn(*mut FileProtocol) -> Status,
    delete: usize,
    read: unsafe extern "efiapi" fn(*mut FileProtocol, *mut usize, *mut u8) -> Status,
    write: unsafe extern "efiapi" fn(*mut FileProtocol, *mut usize, *const u8) -> Status,
    get_position: usize,
    set_position: unsafe extern "efiapi" fn(*mut FileProtocol, u64) -> Status,
    get_info: usize,
    set_info: usize,
    flush: unsafe extern "efiapi" fn(*mut FileProtocol) -> Status,
}

/// The firmware, as AstaBoot uses it. Valid until ExitBootServices, which
/// AstaBoot never calls (the kernel's EFI stub does, after StartImage).
pub struct Firmware {
    st: *mut SystemTable,
    image: Handle,
}

/// UTF-16, NUL-terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

fn check(status: Status, what: &str) -> Result<(), String> {
    if status == SUCCESS {
        Ok(())
    } else {
        Err(alloc::format!("{} failed (status {:#x})", what, status))
    }
}

impl Firmware {
    /// # Safety
    /// `st` and `image` must be the values the firmware passed to efi_main.
    pub unsafe fn new(image: Handle, st: *mut SystemTable) -> Firmware {
        Firmware { st, image }
    }

    fn bs(&self) -> &BootServices {
        // SAFETY: the system table and boot services stay valid while boot
        // services run (we never exit them); the firmware owns the memory.
        unsafe { &*(*self.st).boot }
    }

    pub fn print(&self, s: &str) {
        // Serial-style consoles want CRLF.
        let text = wide(&s.replace('\n', "\r\n"));
        // SAFETY: con_out is valid while boot services run; `text` is a
        // NUL-terminated UTF-16 string that outlives the call.
        unsafe {
            let out = (*self.st).con_out;
            ((*out).output_string)(out, text.as_ptr());
        }
    }

    /// The firmware's screen, if it has one (a serial-only machine doesn't).
    pub fn screen(&self) -> Option<Screen> {
        let bs = self.bs();
        let (mut n, mut handles): (usize, *mut Handle) = (0, core::ptr::null_mut());
        // SAFETY: LocateHandleBuffer(ByProtocol = 2) writes a count and a
        // pool-allocated array of that many handles.
        if unsafe { (bs.locate_handle_buffer)(2, &GRAPHICS_OUTPUT, core::ptr::null_mut(), &mut n, &mut handles) } != SUCCESS || handles.is_null() {
            return None;
        }
        // SAFETY: the array holds n handles; the first is read only when n > 0.
        let first = if n > 0 { Some(unsafe { *handles }) } else { None };
        // SAFETY: freeing the array LocateHandleBuffer allocated.
        unsafe { (bs.free_pool)(handles.cast()) };
        let gop: *mut GraphicsOutput = self.handle_protocol(first?, &GRAPHICS_OUTPUT).ok()?.cast();
        // SAFETY: the protocol's mode and its info are the firmware's own
        // structures, valid while boot services are; both pointers are checked.
        let (width, height) = unsafe {
            let mode = (*gop).mode;
            if mode.is_null() || (*mode).info.is_null() {
                return None;
            }
            ((*(*mode).info).width, (*(*mode).info).height)
        };
        Some(Screen { gop, width: usize::try_from(width).ok()?, height: usize::try_from(height).ok()? })
    }

    /// A key press within `timeout_ms` (None: timed out). Returns the character.
    pub fn read_key(&self, timeout_ms: u64) -> Option<char> {
        self.read_key_with(timeout_ms, &mut |_ms| {})
    }

    /// The same, calling `tick` with the milliseconds waited so far, about
    /// every 10 ms (for something to move on the screen meanwhile).
    pub fn read_key_with(&self, timeout_ms: u64, tick: &mut dyn FnMut(u64)) -> Option<char> {
        let bs = self.bs();
        let mut timer: Event = core::ptr::null_mut();
        // SAFETY: CreateEvent(EVT_TIMER) writes one Event handle into `timer`.
        if unsafe { (bs.create_event)(0x8000_0000, 0, core::ptr::null_mut(), core::ptr::null_mut(), &mut timer) } != SUCCESS {
            return None;
        }
        // SAFETY: a relative timer (TimerRelative = 2) in 100 ns units on the event we just made.
        unsafe { (bs.set_timer)(timer, 2, timeout_ms.saturating_mul(10_000)) };
        let mut waited: u64 = 0;
        let result = loop {
            let mut key = InputKey { scan: 0, unicode: 0 };
            // SAFETY: con_in is valid; ReadKeyStroke writes one InputKey.
            let st = unsafe {
                let inp = (*self.st).con_in;
                ((*inp).read_key)(inp, &mut key)
            };
            if st == SUCCESS {
                break Some(match (key.unicode, key.scan) {
                    (0, 0x17) => '\u{1b}',
                    (0, _) => '\0',
                    (u, _) => char::from_u32(u32::from(u)).unwrap_or('?'),
                });
            }
            // SAFETY: CheckEvent on our own timer event.
            if unsafe { (bs.check_event)(timer) } == SUCCESS {
                break None;
            }
            // SAFETY: Stall busy-waits; plain integer argument.
            unsafe { (bs.stall)(10_000) };
            waited = waited.saturating_add(10);
            tick(waited);
        };
        // SAFETY: closing the event we created.
        unsafe { (bs.close_event)(timer) };
        result
    }

    /// No firmware watchdog while someone is chatting at boot.
    pub fn disable_watchdog(&self) {
        // SAFETY: SetWatchdogTimer(0, ...) disables it; no pointers passed.
        unsafe { (self.bs().set_watchdog_timer)(0, 0, 0, core::ptr::null()) };
    }

    pub fn stall_ms(&self, ms: usize) {
        // SAFETY: Stall busy-waits; plain integer argument.
        unsafe { (self.bs().stall)(ms.saturating_mul(1000)) };
    }

    fn handle_protocol(&self, handle: Handle, guid: &Guid) -> Result<*mut c_void, String> {
        let mut out: *mut c_void = core::ptr::null_mut();
        // SAFETY: HandleProtocol writes one interface pointer into `out`.
        check(unsafe { (self.bs().handle_protocol)(handle, guid, &mut out) }, "HandleProtocol")?;
        if out.is_null() {
            return Err("no such protocol".into());
        }
        Ok(out)
    }

    /// Read a whole file from the partition AstaBoot was loaded from (at most `limit` bytes).
    pub fn read_file(&self, path: &str, limit: usize) -> Result<Vec<u8>, String> {
        let li = self.handle_protocol(self.image, &LOADED_IMAGE)?.cast::<LoadedImage>();
        // SAFETY: a LoadedImage protocol the firmware returned for our image.
        let device = unsafe { (*li).device };
        let fs = self.handle_protocol(device, &SIMPLE_FS)?.cast::<SimpleFs>();
        let mut root: *mut FileProtocol = core::ptr::null_mut();
        // SAFETY: OpenVolume writes one File protocol pointer.
        check(unsafe { ((*fs).open_volume)(fs, &mut root) }, "OpenVolume")?;
        let name = wide(&path.replace('/', "\\"));
        let mut file: *mut FileProtocol = core::ptr::null_mut();
        // SAFETY: Open (read mode = 1) writes one File pointer; `name` is NUL-terminated.
        let opened = unsafe { ((*root).open)(root, &mut file, name.as_ptr(), 1, 0) };
        // SAFETY: closing the root we opened.
        unsafe { ((*root).close)(root) };
        check(opened, path)?;
        let mut data = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let result = loop {
            let mut n = buf.len();
            // SAFETY: Read writes at most `n` bytes into `buf` and updates `n`.
            let st = unsafe { ((*file).read)(file, &mut n, buf.as_mut_ptr()) };
            if st != SUCCESS {
                break Err(alloc::format!("reading {} failed", path));
            }
            if n == 0 {
                break Ok(());
            }
            data.extend_from_slice(buf.get(..n).unwrap_or(&[]));
            if data.len() > limit {
                break Err(alloc::format!("{} is larger than {} bytes", path, limit));
            }
        };
        // SAFETY: closing the file we opened.
        unsafe { ((*file).close)(file) };
        result.map(|()| data)
    }

    /// Overwrite bytes in place in an existing file on AstaBoot's partition
    /// (no growing, no truncating: the file keeps its length), and flush.
    pub fn write_at(&self, path: &str, offset: u64, bytes: &[u8]) -> Result<(), String> {
        let li = self.handle_protocol(self.image, &LOADED_IMAGE)?.cast::<LoadedImage>();
        // SAFETY: a LoadedImage protocol the firmware returned for our image.
        let device = unsafe { (*li).device };
        let fs = self.handle_protocol(device, &SIMPLE_FS)?.cast::<SimpleFs>();
        let mut root: *mut FileProtocol = core::ptr::null_mut();
        // SAFETY: OpenVolume writes one File protocol pointer.
        check(unsafe { ((*fs).open_volume)(fs, &mut root) }, "OpenVolume")?;
        let name = wide(&path.replace('/', "\\"));
        let mut file: *mut FileProtocol = core::ptr::null_mut();
        // SAFETY: Open (read | write = 3, never create) writes one File pointer.
        let opened = unsafe { ((*root).open)(root, &mut file, name.as_ptr(), 3, 0) };
        // SAFETY: closing the root we opened.
        unsafe { ((*root).close)(root) };
        check(opened, path)?;
        // SAFETY: SetPosition takes a plain offset; Write reads `n` bytes from
        // `bytes` and updates `n`; Flush and Close take the file we opened.
        let result = unsafe {
            let mut n = bytes.len();
            let r = check(((*file).set_position)(file, offset), "SetPosition").and_then(|()| check(((*file).write)(file, &mut n, bytes.as_ptr()), "Write"));
            let r = r.and_then(|()| if n == bytes.len() { Ok(()) } else { Err(alloc::format!("short write to {}", path)) });
            let r = r.and_then(|()| check(((*file).flush)(file), "Flush"));
            ((*file).close)(file);
            r
        };
        result
    }

    /// Load an EFI program (the kernel) from memory and start it with a
    /// command line. Only returns if starting failed.
    pub fn chain_load(&self, image: &[u8], cmdline: &str) -> String {
        let mut child: Handle = core::ptr::null_mut();
        // SAFETY: LoadImage reads `image.len()` bytes from `image` and writes a handle.
        let st = unsafe { (self.bs().load_image)(false, self.image, core::ptr::null_mut(), image.as_ptr(), image.len(), &mut child) };
        if st != SUCCESS {
            return alloc::format!("LoadImage failed ({:#x})", st);
        }
        let options = wide(cmdline);
        match self.handle_protocol(child, &LOADED_IMAGE) {
            Ok(li) => {
                let li = li.cast::<LoadedImage>();
                // SAFETY: the child's LoadedImage protocol; `options` lives
                // until StartImage returns (which, for a kernel, it doesn't).
                unsafe {
                    (*li).load_options = options.as_ptr() as *mut c_void;
                    (*li).load_options_size = u32::try_from(options.len().saturating_mul(2)).unwrap_or(0);
                }
            }
            Err(e) => return e,
        }
        // SAFETY: starting the image we loaded; no exit data requested.
        let st = unsafe { (self.bs().start_image)(child, core::ptr::null_mut(), core::ptr::null_mut()) };
        alloc::format!("the kernel returned ({:#x})", st)
    }
}

// ------------------------------------------------------------------ last resort

#[repr(C)]
struct RuntimeServices {
    hdr: TableHeader,
    get_time: usize,
    set_time: usize,
    get_wakeup_time: usize,
    set_wakeup_time: usize,
    set_virtual_address_map: usize,
    convert_pointer: usize,
    get_variable: usize,
    get_next_variable_name: usize,
    set_variable: usize,
    get_next_high_monotonic_count: usize,
    reset_system: unsafe extern "efiapi" fn(u32, Status, usize, *const c_void) -> !,
}

/// Say what happened on the console and restart the machine (a cold
/// reset): better than hanging before the menu or the kernel.
pub fn emergency_reset(why: &str) -> ! {
    let st = SYSTEM_TABLE.load(core::sync::atomic::Ordering::Acquire);
    if !st.is_null() {
        let mut msg = [0u16; 200];
        for (dst, src) in msg.iter_mut().zip(why.encode_utf16().take(199)) {
            *dst = src;
        }
        // SAFETY: the system table, console and boot services are valid while
        // AstaBoot runs; `msg` is NUL-terminated (its last element stays 0).
        unsafe {
            let out = (*st).con_out;
            ((*out).output_string)(out, msg.as_ptr());
            ((*(*st).boot).stall)(10_000_000);
            let rt = (*st).runtime.cast::<RuntimeServices>();
            ((*rt).reset_system)(0, 0, 0, core::ptr::null());
        }
    }
    loop {
        core::hint::spin_loop();
    }
}

// ------------------------------------------------------------------ memory

/// The system table, for the allocator (set once, first thing in efi_main).
pub static SYSTEM_TABLE: core::sync::atomic::AtomicPtr<SystemTable> = core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The heap: the firmware's pool allocator (boot services data).
pub struct PoolAllocator;

// SAFETY: allocations come from AllocatePool (8-byte aligned); larger
// alignments are served by over-allocating and storing the pool's pointer in
// the 8 bytes just before the aligned block, which dealloc reads back.
unsafe impl core::alloc::GlobalAlloc for PoolAllocator {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        let st = SYSTEM_TABLE.load(core::sync::atomic::Ordering::Acquire);
        if st.is_null() {
            return core::ptr::null_mut();
        }
        let align = layout.align().max(8);
        let Some(size) = layout.size().checked_add(align).and_then(|s| s.checked_add(8)) else { return core::ptr::null_mut() };
        let mut p: *mut u8 = core::ptr::null_mut();
        // SAFETY: boot services are valid while AstaBoot runs;
        // AllocatePool(LoaderData = 2) writes one pointer into `p`.
        if unsafe { ((*(*st).boot).allocate_pool)(2, size, &mut p) } != SUCCESS || p.is_null() {
            return core::ptr::null_mut();
        }
        // The first address past an 8-byte header that has the alignment asked for.
        let header = 8usize;
        let misalign = (p as usize).wrapping_add(header).checked_rem(align).unwrap_or(0);
        let pad = if misalign == 0 { 0 } else { align.wrapping_sub(misalign) };
        // SAFETY: header + pad < 8 + align, so the block (size bytes) holds the
        // header, the padding and layout.size() bytes after them.
        let aligned = unsafe { p.add(header.wrapping_add(pad)) };
        // SAFETY: the 8 bytes before `aligned` are inside the block (header).
        unsafe { aligned.cast::<usize>().sub(1).write_unaligned(p as usize) };
        aligned
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: core::alloc::Layout) {
        let st = SYSTEM_TABLE.load(core::sync::atomic::Ordering::Acquire);
        // SAFETY: `ptr` came from `alloc`, which stored the pool pointer in the
        // 8 bytes before it; FreePool takes exactly that pointer.
        unsafe {
            let orig = ptr.cast::<usize>().sub(1).read_unaligned() as *mut u8;
            ((*(*st).boot).free_pool)(orig);
        }
    }
}
