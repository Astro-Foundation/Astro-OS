use alloc::string::String;
use limine::request::FramebufferRequest;
use spin::Mutex;

use crate::{log_fail, log_ok};

#[used]
#[link_section = ".requests"]
static FRAMEBUFFER_REQUEST: FramebufferRequest = FramebufferRequest::new();

pub struct FbInfo {
    pub addr: *mut u8,
    pub width: u64,
    pub height: u64,
    pub pitch: u64,
    pub bpp: u16,
}

unsafe impl Send for FbInfo {}

pub static FRAMEBUFFER: Mutex<Option<FbInfo>> = Mutex::new(None);

// ---------------------------------------------------------------------------
// Runtime display mode setting.
//
// A display driver (today: the `bochs_vga` kernel module) registers itself
// through the module API. It must drive the *boot* framebuffer, i.e. the
// bootloader's framebuffer must live inside the VRAM range it registers, so a
// VirtIO GPU or a different adapter never gets confused with it.
// ---------------------------------------------------------------------------

/// Geometry reported by a driver after it programmed a mode.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModeInfo {
    pub width: u32,
    pub height: u32,
    /// Bytes per scanline.
    pub pitch: u32,
    pub bpp: u32,
}

/// Driver entry point: program `width` x `height` at 32 bpp, fill in the
/// resulting geometry and return true on success. Called with no kernel locks
/// held, but it must not log (the logger takes the console lock).
pub type SetModeFn = extern "C" fn(u32, u32, *mut ModeInfo) -> bool;

struct Display {
    name: String,
    fb_phys: u64,
    fb_size: u64,
    max_width: u32,
    max_height: u32,
    set_mode: SetModeFn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeError {
    /// No display driver registered (or no framebuffer / console).
    NoDriver,
    /// Size outside the supported range.
    Invalid,
    /// A program owns the screen through the graphics syscalls.
    Busy,
    /// The driver or the hardware refused the mode.
    Rejected,
    /// Not enough memory for the new console buffer.
    NoMemory,
}

pub const MIN_WIDTH: u32 = 640;
pub const MIN_HEIGHT: u32 = 480;

static DISPLAY: Mutex<Option<Display>> = Mutex::new(None);
/// Serialises whole mode switches; never taken anywhere else.
static MODE_LOCK: Mutex<()> = Mutex::new(());

fn boot_framebuffer_phys() -> Option<u64> {
    let guard = FRAMEBUFFER.lock();
    let fb = guard.as_ref()?;
    (fb.addr as u64).checked_sub(crate::pmm::hhdm_offset())
}

/// Registers the display driver for the boot framebuffer. Returns false when a
/// driver is already registered or the boot framebuffer is not inside
/// `fb_phys .. fb_phys + fb_size`.
pub fn register_display(
    name: &str,
    fb_phys: u64,
    fb_size: u64,
    max_width: u32,
    max_height: u32,
    set_mode: SetModeFn,
) -> bool {
    if name.is_empty() || fb_size == 0 || max_width < MIN_WIDTH || max_height < MIN_HEIGHT {
        return false;
    }
    let Some(boot_phys) = boot_framebuffer_phys() else {
        return false;
    };
    let Some(fb_end) = fb_phys.checked_add(fb_size) else {
        return false;
    };
    if boot_phys < fb_phys || boot_phys >= fb_end {
        return false;
    }
    let mut slot = DISPLAY.lock();
    if slot.is_some() {
        return false;
    }
    *slot = Some(Display {
        name: String::from(name),
        fb_phys,
        fb_size,
        max_width,
        max_height,
        set_mode,
    });
    true
}

/// Withdraws the display driver registered under `name`. Used by the module
/// loader to undo a registration when the module that made it fails to
/// initialise and its code is about to be unmapped. Returns true if a driver
/// of that name was registered.
pub fn unregister_display(name: &str) -> bool {
    let mut slot = DISPLAY.lock();
    if slot.as_ref().is_some_and(|d| d.name == name) {
        *slot = None;
        true
    } else {
        false
    }
}

/// Name of the registered display driver, if any.
pub fn display_name() -> Option<String> {
    DISPLAY.lock().as_ref().map(|d| d.name.clone())
}

/// Largest mode the registered driver accepts (width, height).
pub fn max_mode() -> Option<(u32, u32)> {
    DISPLAY.lock().as_ref().map(|d| (d.max_width, d.max_height))
}

/// Geometry of the framebuffer as the kernel currently uses it.
pub fn current_mode() -> Option<ModeInfo> {
    let guard = FRAMEBUFFER.lock();
    let fb = guard.as_ref()?;
    Some(ModeInfo {
        width: fb.width as u32,
        height: fb.height as u32,
        pitch: fb.pitch as u32,
        bpp: fb.bpp as u32,
    })
}

fn revert_mode(driver: SetModeFn, width: u32, height: u32) {
    let mut ignored = ModeInfo::default();
    let _ = driver(width, height, &mut ignored);
    // Programming a mode clears video memory; repaint from the shadow buffer.
    if let Some(console) = crate::console::CONSOLE.lock().as_mut() {
        console.refresh();
    }
}

/// Switches the display to `width` x `height` (32 bpp) at runtime: programs the
/// hardware through the driver, widens the write-combining mapping, resizes the
/// console and tells the foreground process group (SIGWINCH).
pub fn set_mode(width: u32, height: u32) -> Result<ModeInfo, ModeError> {
    let _serial = MODE_LOCK.lock();

    let (driver, fb_phys, fb_size, max_width, max_height) = {
        let guard = DISPLAY.lock();
        let d = guard.as_ref().ok_or(ModeError::NoDriver)?;
        (d.set_mode, d.fb_phys, d.fb_size, d.max_width, d.max_height)
    };
    if width < MIN_WIDTH
        || height < MIN_HEIGHT
        || width > max_width
        || height > max_height
        || width % 8 != 0
    {
        return Err(ModeError::Invalid);
    }
    let (addr, old_width, old_height, old_pitch) = {
        let guard = FRAMEBUFFER.lock();
        let fb = guard.as_ref().ok_or(ModeError::NoDriver)?;
        (fb.addr, fb.width as u32, fb.height as u32, fb.pitch as u32)
    };
    {
        let guard = crate::console::CONSOLE.lock();
        match guard.as_ref() {
            Some(console) if console.graphics_active() => return Err(ModeError::Busy),
            Some(_) => {}
            None => return Err(ModeError::NoDriver),
        }
    }
    if width == old_width && height == old_height {
        return Ok(ModeInfo {
            width,
            height,
            pitch: old_pitch,
            bpp: 32,
        });
    }

    let fb_start = (addr as u64)
        .checked_sub(crate::pmm::hhdm_offset())
        .ok_or(ModeError::Invalid)?;
    let available = fb_size.saturating_sub(fb_start.saturating_sub(fb_phys));

    let mut info = ModeInfo::default();
    if !driver(width, height, &mut info) {
        revert_mode(driver, old_width, old_height);
        return Err(ModeError::Rejected);
    }
    let bytes = (info.pitch as u64).saturating_mul(info.height as u64);
    if info.width != width
        || info.height != height
        || info.bpp != 32
        || (info.pitch as u64) < width as u64 * 4
        || bytes > available
    {
        revert_mode(driver, old_width, old_height);
        return Err(ModeError::Rejected);
    }

    // The boot mapping only covers the old, smaller mode.
    crate::vmm::map_wc(fb_start, bytes);

    let resized = {
        let mut guard = crate::console::CONSOLE.lock();
        match guard.as_mut() {
            Some(console) => console.resize(
                addr,
                width as usize,
                height as usize,
                info.pitch as usize,
            ),
            None => Err(crate::console::GraphicsError::Busy),
        }
    };
    if let Err(error) = resized {
        revert_mode(driver, old_width, old_height);
        return Err(match error {
            crate::console::GraphicsError::Busy => ModeError::Busy,
            crate::console::GraphicsError::OutOfMemory => ModeError::NoMemory,
        });
    }

    if let Some(fb) = FRAMEBUFFER.lock().as_mut() {
        fb.width = width as u64;
        fb.height = height as u64;
        fb.pitch = info.pitch as u64;
    }
    crate::tty::display_resized();

    crate::log_ok!(
        "Display",
        "Mode",
        "{}x{} -> {}x{} (pitch {} bytes)",
        old_width,
        old_height,
        width,
        height,
        info.pitch
    );
    Ok(info)
}

/// Boot-time check of runtime mode setting: switch to another mode, verify the
/// kernel's view and that the extra video memory is mapped and writable, then
/// switch back and put the console contents back.
pub fn display_self_test() {
    let Some(name) = display_name() else {
        crate::log_ok!(
            "Display",
            "SelfTest",
            "No display driver registered; runtime mode setting unavailable"
        );
        return;
    };
    let Some(original) = current_mode() else {
        crate::log_fail!("Display", "SelfTest", "{}: no framebuffer", name);
        return;
    };
    let (target_width, target_height) = if original.width == 1024 {
        (800, 600)
    } else {
        (1024, 768)
    };
    let snapshot = {
        let guard = crate::console::CONSOLE.lock();
        guard.as_ref().and_then(|console| console.snapshot())
    };
    let Some(snapshot) = snapshot else {
        crate::log_fail!("Display", "SelfTest", "{}: could not snapshot the console", name);
        return;
    };

    let switched = set_mode(target_width, target_height);
    let mut geometry_ok = false;
    let mut pixel_ok = false;
    let mut console_ok = false;
    let mut console_cells = (0usize, 0usize);
    if let Ok(info) = switched {
        {
            let guard = FRAMEBUFFER.lock();
            if let Some(fb) = guard.as_ref() {
                geometry_ok = fb.width == target_width as u64
                    && fb.height == target_height as u64
                    && fb.pitch == info.pitch as u64;
                // Last pixel of the last row: proves the whole new mode is
                // mapped and that video memory decodes it.
                let offset = (fb.height as usize - 1) * fb.pitch as usize + (fb.width as usize - 1) * 4;
                unsafe {
                    let pixel = fb.addr.add(offset) as *mut u32;
                    let saved = pixel.read_volatile();
                    pixel.write_volatile(0x00a5_5a3c);
                    pixel_ok = pixel.read_volatile() == 0x00a5_5a3c;
                    pixel.write_volatile(saved);
                }
            }
        }
        if let Some(console) = crate::console::CONSOLE.lock().as_ref() {
            console_cells = (console.cols(), console.rows());
            console_ok = console.pixel_size() == (target_width as usize, target_height as usize)
                && console.cols() > 0
                && console.rows() > 0;
        }
    }

    let restored = set_mode(original.width, original.height);
    if restored.is_ok() {
        if let Some(console) = crate::console::CONSOLE.lock().as_mut() {
            console.restore(&snapshot);
        }
    }

    if switched.is_ok() && geometry_ok && pixel_ok && console_ok && restored.is_ok() {
        crate::log_ok!(
            "Display",
            "SelfTest",
            "{}: {}x{} -> {}x{} ({}x{} chars, VRAM readback ok) -> {}x{} restored",
            name,
            original.width,
            original.height,
            target_width,
            target_height,
            console_cells.0,
            console_cells.1,
            original.width,
            original.height
        );
    } else {
        crate::log_fail!(
            "Display",
            "SelfTest",
            "{}: switch={:?} geometry={} pixel={} console={} restore={:?}",
            name,
            switched.map(|_| ()),
            geometry_ok,
            pixel_ok,
            console_ok,
            restored.map(|_| ())
        );
    }
}

pub fn use_gpu_backing(addr: *mut u8, width: u64, height: u64, pitch: u64) {
    *FRAMEBUFFER.lock() = Some(FbInfo {
        addr,
        width,
        height,
        pitch,
        bpp: 32,
    });
}

pub fn init() {
    let Some(response) = FRAMEBUFFER_REQUEST.get_response() else {
        log_fail!("Framebuffer", "Init", "No response from bootloader");
        return;
    };

    let Some(fb) = response.framebuffers().next() else {
        log_fail!("Framebuffer", "Init", "No framebuffers reported");
        return;
    };

    let info = FbInfo {
        addr: fb.addr(),
        width: fb.width(),
        height: fb.height(),
        pitch: fb.pitch(),
        bpp: fb.bpp(),
    };

    log_ok!(
        "Framebuffer",
        "Init",
        "Framebuffer Initialized ({}x{} @ {}bpp)",
        info.width,
        info.height,
        info.bpp
    );

    *FRAMEBUFFER.lock() = Some(info);
}

pub fn self_test() {
    let guard = FRAMEBUFFER.lock();
    let Some(fb) = guard.as_ref() else {
        log_fail!("Framebuffer", "SelfTest", "Framebuffer not initialized");
        return;
    };

    if fb.width < 8 || fb.height < 8 || (fb.bpp != 24 && fb.bpp != 32) {
        log_fail!(
            "Framebuffer",
            "SelfTest",
            "Framebuffer is too small or has unsupported pixel format"
        );
        return;
    }

    let bytes_per_pixel = (fb.bpp as usize) / 8;
    let mut original = [0u32; 64];

    unsafe {
        let mut row = fb.addr;
        for y in 0..8 {
            let mut ptr = row;
            for x in 0..8 {
                let i = y * 8 + x;
                original[i] = ptr.read_volatile() as u32
                    | ((ptr.add(1).read_volatile() as u32) << 8)
                    | ((ptr.add(2).read_volatile() as u32) << 16);
                ptr.write_volatile(0xFF);
                ptr.add(1).write_volatile(0xFF);
                ptr.add(2).write_volatile(0xFF);
                ptr = ptr.add(bytes_per_pixel);
            }
            row = row.add(fb.pitch as usize);
        }

        row = fb.addr;
        for y in 0..8 {
            let mut ptr = row;
            for x in 0..8 {
                let rgb = original[y * 8 + x];
                ptr.write_volatile(rgb as u8);
                ptr.add(1).write_volatile((rgb >> 8) as u8);
                ptr.add(2).write_volatile((rgb >> 16) as u8);
                ptr = ptr.add(bytes_per_pixel);
            }
            row = row.add(fb.pitch as usize);
        }
    }

    crate::log_ok!(
        "Framebuffer",
        "SelfTest",
        "Self-test block drawn successfully"
    );
}

unsafe fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
    ((hi as u64) << 32) | lo as u64
}

pub fn bench(label: &str) {
    let guard = FRAMEBUFFER.lock();
    let Some(fb) = guard.as_ref() else {
        log_fail!("Framebuffer", "Bench", "Framebuffer not initialized");
        return;
    };

    let bytes_per_pixel = (fb.bpp as usize) / 8;
    let width = fb.width as usize;
    let height = fb.height as usize;
    if (fb.bpp != 24 && fb.bpp != 32) || width == 0 || height == 0 {
        log_fail!(
            "Framebuffer",
            "Bench",
            "Unsupported framebuffer format or dimensions"
        );
        return;
    }
    let row_bytes = width.saturating_mul(bytes_per_pixel);
    if (fb.pitch as usize) < row_bytes {
        log_fail!(
            "Framebuffer",
            "Bench",
            "Framebuffer pitch is smaller than a pixel row"
        );
        return;
    }
    const N: usize = 4096;

    let y0 = 16.min(height.saturating_sub(1));
    let writes = N.min(height.saturating_sub(y0).saturating_mul(width));
    let mut original = [0u32; N];

    unsafe {

        let mut offset = y0 * fb.pitch as usize;
        let mut x = 0usize;
        for i in 0..writes {
            let ptr = fb.addr.add(offset);
            original[i] = ptr.read_volatile() as u32
                | ((ptr.add(1).read_volatile() as u32) << 8)
                | ((ptr.add(2).read_volatile() as u32) << 16);
            offset += bytes_per_pixel;
            x += 1;
            if x == width {
                x = 0;
                offset += fb.pitch as usize - row_bytes;
            }
        }

        let start = rdtsc();
        offset = y0 * fb.pitch as usize;
        x = 0;
        for _ in 0..writes {
            let ptr = fb.addr.add(offset);
            ptr.write_volatile(0x55);
            ptr.add(1).write_volatile(0x55);
            ptr.add(2).write_volatile(0x55);
            offset += bytes_per_pixel;
            x += 1;
            if x == width {
                x = 0;
                offset += fb.pitch as usize - row_bytes;
            }
        }
        let end = rdtsc();
        let cycles = end - start;

        offset = y0 * fb.pitch as usize;
        x = 0;
        for i in 0..writes {
            let ptr = fb.addr.add(offset);
            let rgb = original[i];
            ptr.write_volatile(rgb as u8);
            ptr.add(1).write_volatile((rgb >> 8) as u8);
            ptr.add(2).write_volatile((rgb >> 16) as u8);
            offset += bytes_per_pixel;
            x += 1;
            if x == width {
                x = 0;
                offset += fb.pitch as usize - row_bytes;
            }
        }

        crate::log_ok!(
            "Framebuffer",
            "Bench",
            "{}: {} pixel writes in {} cycles ({} cycles/pixel)",
            label,
            writes,
            cycles,
            cycles / writes.max(1) as u64
        );

        if bytes_per_pixel == 4 {
            core::arch::asm!("sfence", options(nostack, preserves_flags));
            let start = rdtsc();
            let source = original.as_ptr().cast::<u8>();
            let mut copied = 0usize;
            while copied < writes {
                let x = copied % width;
                let y = y0 + copied / width;
                let count = (width - x).min(writes - copied);
                let destination = fb.addr.add(y * fb.pitch as usize + x * 4);
                core::ptr::copy_nonoverlapping(source.add(copied * 4), destination, count * 4);
                copied += count;
            }
            core::arch::asm!("sfence", options(nostack, preserves_flags));
            let cycles = rdtsc() - start;
            crate::log_ok!(
                "Framebuffer",
                "Bench",
                "{}: bulk row copy of {} pixels in {} cycles ({} cycles/pixel)",
                label,
                writes,
                cycles,
                cycles / writes.max(1) as u64
            );
        }
    }
}