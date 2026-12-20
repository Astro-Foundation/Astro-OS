//! Bochs / QEMU "Standard VGA" (PCI 1234:1111) display driver for AstroOS.
//!
//! Loadable kernel module (`.amod`, ABI v1 plus the `display_register` entry
//! that was appended to the API table). It talks to the adapter through the
//! Bochs VBE "dispi" registers (index port 0x1CE, data port 0x1CF) and offers
//! the kernel a `set_mode` callback, which the kernel uses for runtime
//! resolution changes (`GRAPHICS_SET_MODE`, SIGWINCH, console resize).
//!
//! The module only registers when the bootloader framebuffer lives in this
//! adapter's video memory; with a VirtIO GPU or another primary display the
//! kernel refuses the registration and nothing changes.
#![no_std]
#![no_main]

use core::arch::asm;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PciAddress {
    bus: u8,
    device: u8,
    function: u8,
    _reserved: u8,
}

#[repr(C)]
pub struct ModeInfo {
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
}

type SetModeFn = extern "C" fn(u32, u32, *mut ModeInfo) -> bool;

/// Must match `kernel_modules::Api` field for field.
#[repr(C)]
pub struct Api {
    abi_version: u32,
    struct_size: u32,
    log: extern "C" fn(u8, *const u8, usize),
    pci_find: extern "C" fn(u16, u16, *mut PciAddress) -> bool,
    pci_read32: extern "C" fn(PciAddress, u8) -> u32,
    pci_write32: extern "C" fn(PciAddress, u8, u32),
    pci_enable: extern "C" fn(PciAddress, bool, bool, bool),
    pci_register: extern "C" fn(u16, u16, extern "C" fn(PciAddress) -> bool) -> usize,
    pci_register_class: extern "C" fn(u8, u8, extern "C" fn(PciAddress) -> bool) -> usize,
    map_mmio: extern "C" fn(u64, u64) -> *mut u8,
    dma_alloc: extern "C" fn(usize, *mut u64) -> *mut u8,
    dma_free: extern "C" fn(u64, usize),
    display_register:
        extern "C" fn(*const u8, usize, u64, u64, u32, u32, SetModeFn) -> bool,
}

const LOG_OK: u8 = 1;
const LOG_FAIL: u8 = 2;

const VENDOR_QEMU: u16 = 0x1234;
const DEVICE_STDVGA: u16 = 0x1111;

const INDEX_PORT: u16 = 0x01ce;
const DATA_PORT: u16 = 0x01cf;

const DISPI_ID: u16 = 0x0;
const DISPI_XRES: u16 = 0x1;
const DISPI_YRES: u16 = 0x2;
const DISPI_BPP: u16 = 0x3;
const DISPI_ENABLE: u16 = 0x4;
const DISPI_BANK: u16 = 0x5;
const DISPI_VIRT_WIDTH: u16 = 0x6;
const DISPI_X_OFFSET: u16 = 0x8;
const DISPI_Y_OFFSET: u16 = 0x9;
const DISPI_VIDEO_MEMORY_64K: u16 = 0xa;

const DISPI_ENABLED: u16 = 0x01;
const DISPI_LFB_ENABLED: u16 = 0x40;

/// First dispi version with a linear framebuffer (0xB0C2).
const DISPI_ID_MIN: u16 = 0xb0c2;
const DISPI_ID_MAX: u16 = 0xb0cf;

const MAX_WIDTH: u32 = 4096;
const MAX_HEIGHT: u32 = 4096;

static NAME: &[u8] = b"bochs-vga";
static VRAM_BYTES: AtomicU64 = AtomicU64::new(0);

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

unsafe fn outw(port: u16, value: u16) {
    asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags));
}

unsafe fn inw(port: u16) -> u16 {
    let value: u16;
    asm!("in ax, dx", in("dx") port, out("ax") value, options(nomem, nostack, preserves_flags));
    value
}

fn dispi_write(index: u16, value: u16) {
    unsafe {
        outw(INDEX_PORT, index);
        outw(DATA_PORT, value);
    }
}

fn dispi_read(index: u16) -> u16 {
    unsafe {
        outw(INDEX_PORT, index);
        inw(DATA_PORT)
    }
}

/// Log message buffer. It lives in `.bss` and is filled byte by byte on purpose:
/// a stack array (`[0u8; N]`) or a by-value builder makes the compiler emit
/// calls to `memset`/`memcpy`, and a module has no libc to resolve them (the
/// loader only accepts local, position-independent relocations).
static mut LOG_BUF: [u8; 160] = [0; 160];
static mut LOG_LEN: usize = 0;

/// Zero-sized handle over the global buffer; no `core::fmt`, no library calls.
struct Msg;

impl Msg {
    fn start() -> Msg {
        unsafe {
            LOG_LEN = 0;
        }
        Msg
    }

    fn byte(&self, b: u8) {
        unsafe {
            let len = LOG_LEN;
            if len < 160 {
                *(core::ptr::addr_of_mut!(LOG_BUF) as *mut u8).add(len) = b;
                LOG_LEN = len + 1;
            }
        }
    }

    fn s(&self, text: &str) -> &Self {
        for b in text.bytes() {
            self.byte(b);
        }
        self
    }

    fn n(&self, value: u64) -> &Self {
        // Largest power of ten <= value, then emit digits from the top.
        let mut div = 1u64;
        while let Some(next) = div.checked_mul(10) {
            // checked_div: a plain `/` by a variable pulls in a panic symbol
            // (div-by-zero) that a module cannot resolve.
            if value.checked_div(next).unwrap_or(0) == 0 {
                break;
            }
            div = next;
        }
        let mut rest = value;
        loop {
            self.byte(b'0' + rest.checked_div(div).unwrap_or(0) as u8);
            rest = rest.checked_rem(div).unwrap_or(0);
            if div == 1 {
                break;
            }
            div /= 10;
        }
        self
    }

    fn hex(&self, value: u64) -> &Self {
        self.s("0x");
        let mut started = false;
        let mut shift = 64u32;
        while shift > 0 {
            shift -= 4;
            let nibble = ((value >> shift) & 0xf) as u8;
            if nibble != 0 || started || shift == 0 {
                started = true;
                self.byte(if nibble < 10 { b'0' + nibble } else { b'a' + nibble - 10 });
            }
        }
        self
    }

    fn send(&self, api: &Api, level: u8) {
        unsafe {
            (api.log)(level, core::ptr::addr_of!(LOG_BUF) as *const u8, LOG_LEN);
        }
    }
}

/// Programs `width` x `height` at 32 bpp with a linear framebuffer starting at
/// offset 0 and reports what the hardware actually accepted. Called by the
/// kernel with no locks held; it must not log.
extern "C" fn set_mode(width: u32, height: u32, out: *mut ModeInfo) -> bool {
    if out.is_null()
        || width < 640
        || height < 480
        || width > MAX_WIDTH
        || height > MAX_HEIGHT
        || width % 8 != 0
    {
        return false;
    }
    let pitch = width as u64 * 4;
    if pitch * height as u64 > VRAM_BYTES.load(Ordering::Relaxed) {
        return false;
    }

    dispi_write(DISPI_ENABLE, 0);
    dispi_write(DISPI_BPP, 32);
    dispi_write(DISPI_XRES, width as u16);
    dispi_write(DISPI_YRES, height as u16);
    dispi_write(DISPI_BANK, 0);
    dispi_write(DISPI_VIRT_WIDTH, width as u16);
    dispi_write(DISPI_X_OFFSET, 0);
    dispi_write(DISPI_Y_OFFSET, 0);
    dispi_write(DISPI_ENABLE, DISPI_ENABLED | DISPI_LFB_ENABLED);

    let x = dispi_read(DISPI_XRES);
    let y = dispi_read(DISPI_YRES);
    let bpp = dispi_read(DISPI_BPP);
    let virt_width = dispi_read(DISPI_VIRT_WIDTH);
    if x as u32 != width || y as u32 != height || bpp != 32 || (virt_width as u32) < width {
        return false;
    }
    unsafe {
        *out = ModeInfo {
            width: x as u32,
            height: y as u32,
            pitch: virt_width as u32 * 4,
            bpp: 32,
        };
    }
    true
}

/// Module entry point (called once by the loader with the API table).
#[no_mangle]
pub extern "C" fn astro_module_init(api: *const Api) -> i32 {
    let Some(api) = (unsafe { api.as_ref() }) else {
        return -1;
    };
    if (api.struct_size as usize) < core::mem::size_of::<Api>() {
        Msg::start()
            .s("bochs_vga: kernel module API has no display_register; module not started")
            .send(api, LOG_FAIL);
        return -1;
    }

    let mut address = PciAddress {
        bus: 0,
        device: 0,
        function: 0,
        _reserved: 0,
    };
    if !(api.pci_find)(VENDOR_QEMU, DEVICE_STDVGA, &mut address) {
        Msg::start()
            .s("bochs_vga: no Bochs/QEMU standard VGA adapter found")
            .send(api, LOG_OK);
        return 0;
    }
    (api.pci_enable)(address, true, true, false);

    let id = dispi_read(DISPI_ID);
    if id < DISPI_ID_MIN || id > DISPI_ID_MAX {
        Msg::start()
            .s("bochs_vga: VBE dispi interface not usable (id ")
            .hex(id as u64)
            .s("), keeping the boot framebuffer")
            .send(api, LOG_FAIL);
        return 0;
    }

    let bar0 = (api.pci_read32)(address, 0x10);
    if bar0 & 1 != 0 {
        Msg::start()
            .s("bochs_vga: BAR0 is not a memory BAR")
            .send(api, LOG_FAIL);
        return 0;
    }
    let mut base = (bar0 & !0xf) as u64;
    if (bar0 >> 1) & 3 == 2 {
        base |= ((api.pci_read32)(address, 0x14) as u64) << 32;
    }
    let vram = dispi_read(DISPI_VIDEO_MEMORY_64K) as u64 * 65536;
    if base == 0 || vram == 0 {
        Msg::start()
            .s("bochs_vga: adapter reports no video memory")
            .send(api, LOG_FAIL);
        return 0;
    }
    VRAM_BYTES.store(vram, Ordering::Relaxed);

    let registered = (api.display_register)(
        NAME.as_ptr(),
        NAME.len(),
        base,
        vram,
        MAX_WIDTH,
        MAX_HEIGHT,
        set_mode,
    );
    let message = Msg::start();
    if registered {
        message
            .s("bochs_vga: dispi ")
            .hex(id as u64)
            .s(", ")
            .n(vram / (1024 * 1024))
            .s(" MiB VRAM at ")
            .hex(base)
            .s(", runtime mode setting enabled")
            .send(api, LOG_OK);
    } else {
        message
            .s("bochs_vga: adapter found but it is not the boot display; mode setting not enabled")
            .send(api, LOG_OK);
    }
    0
}
