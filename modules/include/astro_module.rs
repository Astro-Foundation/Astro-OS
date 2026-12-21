// AstroOS module API, Rust side. Include from a module with
//     include!("../include/astro_module.rs");
// and keep it in step with `Api` in src/kernel_modules.rs and with
// astro_module.h: the field order below IS the ABI.
//
// New entries are only ever appended. A module checks `has_*` (or compares
// `struct_size`) before using an entry that older kernels do not have.
//
// This file avoids `use` items and `core::fmt` on purpose: it is textually
// included into the module's own namespace (so it must not clash with the
// module's imports), and a module has no libc to resolve the memcpy/memset
// calls that formatting machinery can generate.

pub const ABI_VERSION: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PciAddress { pub bus: u8, pub device: u8, pub function: u8, pub reserved: u8 }

/// Geometry a display driver reports after programming a mode.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ModeInfo { pub width: u32, pub height: u32, pub pitch: u32, pub bpp: u32 }

pub type PciProbe = extern "C" fn(PciAddress) -> bool;
/// Probe that also receives the `ctx` pointer given at registration.
pub type PciProbeCtx = extern "C" fn(PciAddress, *mut core::ffi::c_void) -> bool;
/// Programs `width` x `height` at 32 bpp; must not log. See `display_register`.
pub type SetModeFn = extern "C" fn(u32, u32, *mut ModeInfo) -> bool;

#[repr(C)]
pub struct Api {
    // ---- original ABI v1 table ----
    pub abi_version: u32,
    pub struct_size: u32,
    pub log: extern "C" fn(u8, *const u8, usize),
    pub pci_find: extern "C" fn(u16, u16, *mut PciAddress) -> bool,
    pub pci_read32: extern "C" fn(PciAddress, u8) -> u32,
    pub pci_write32: extern "C" fn(PciAddress, u8, u32),
    pub pci_enable: extern "C" fn(PciAddress, bool, bool, bool),
    pub pci_register: extern "C" fn(u16, u16, PciProbe) -> usize,
    pub pci_register_class: extern "C" fn(u8, u8, PciProbe) -> usize,
    pub map_mmio: extern "C" fn(u64, u64) -> *mut u8,
    pub dma_alloc: extern "C" fn(usize, *mut u64) -> *mut u8,
    pub dma_free: extern "C" fn(u64, usize),
    // ---- appended entries ----
    /// (name, name_len, vram_phys, vram_size, max_width, max_height, set_mode)
    pub display_register: extern "C" fn(*const u8, usize, u64, u64, u32, u32, SetModeFn) -> bool,
    /// (vendor, device, probe, ctx) -> number of devices the probe claimed
    pub pci_register_ctx: extern "C" fn(u16, u16, PciProbeCtx, *mut core::ffi::c_void) -> usize,
    /// (class, subclass, probe, ctx) -> number of devices the probe claimed
    pub pci_register_class_ctx: extern "C" fn(u8, u8, PciProbeCtx, *mut core::ffi::c_void) -> usize,
    /// (message, length): stops the kernel with a panic screen; never returns.
    pub panic: extern "C" fn(*const u8, usize) -> !,
    /// (address) -> true if this module now owns the device. Fails if the device
    /// is unknown or another driver owns it; `pci_register*` claims automatically.
    pub pci_claim: extern "C" fn(PciAddress) -> bool,
}

impl Api {
    /// True if the kernel's table is large enough to contain the field ending at
    /// `end` bytes (`offset_of!(Api, field) + size_of::<field type>()`).
    fn covers(&self, end: usize) -> bool { self.struct_size as usize >= end }
    pub fn has_display_register(&self) -> bool {
        self.covers(core::mem::offset_of!(Api, display_register) + core::mem::size_of::<usize>())
    }
    pub fn has_ctx_probes(&self) -> bool {
        self.covers(core::mem::offset_of!(Api, pci_register_class_ctx) + core::mem::size_of::<usize>())
    }
    pub fn has_panic(&self) -> bool {
        self.covers(core::mem::offset_of!(Api, panic) + core::mem::size_of::<usize>())
    }
    pub fn has_pci_claim(&self) -> bool {
        self.covers(core::mem::offset_of!(Api, pci_claim) + core::mem::size_of::<usize>())
    }
}

// ---------------------------------------------------------------------------
// Panic reporting
//
// Module code cannot be unwound, so a panic can only stop the machine. Looping
// silently (the old behaviour) hides the cause; `api.panic` hands the message to
// the kernel, which prints it on the panic screen. To use it:
//
//     astro_set_api(api);          // first thing in astro_module_init
//     astro_panic_handler!();      // once, at module scope
//
// The macro is opt-in because the build tooling may already provide a handler.
// ---------------------------------------------------------------------------

static ASTRO_API: core::sync::atomic::AtomicPtr<Api> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
static mut ASTRO_PANIC_BUF: [u8; 192] = [0; 192];
static mut ASTRO_PANIC_LEN: usize = 0;

/// Remembers the kernel API table for the panic handler.
pub fn astro_set_api(api: &Api) {
    ASTRO_API.store(api as *const Api as *mut Api, core::sync::atomic::Ordering::Relaxed);
}

fn astro_panic_put(bytes: &[u8]) {
    unsafe {
        let buf = core::ptr::addr_of_mut!(ASTRO_PANIC_BUF) as *mut u8;
        for &b in bytes {
            if ASTRO_PANIC_LEN < 192 {
                *buf.add(ASTRO_PANIC_LEN) = b;
                ASTRO_PANIC_LEN += 1;
            }
        }
    }
}

fn astro_panic_put_num(mut value: u32) {
    // Same constraints as the rest of this file: no indexing, no `/` or `%` by a
    // variable, no unchecked overflow, so the compiler never emits a call to a
    // panic routine the module cannot resolve.
    let mut div: u32 = 1_000_000_000;
    let mut started = false;
    loop {
        let digit = value.checked_div(div).unwrap_or(0);
        value = value.checked_rem(div).unwrap_or(0);
        if digit != 0 || started || div == 1 {
            started = true;
            astro_panic_put(&[b'0'.wrapping_add(digit as u8)]);
        }
        if div == 1 { break; }
        div = div.checked_div(10).unwrap_or(1);
    }
}

/// Builds "<message> at <file>:<line>" in a static buffer and passes it to the
/// kernel. Falls back to spinning only if the API table was never registered
/// (or is too old to have `panic`).
pub fn astro_report_panic(info: &core::panic::PanicInfo) -> ! {
    unsafe { ASTRO_PANIC_LEN = 0; }
    astro_panic_put(b"module panic");
    if let Some(text) = info.message().as_str() {
        astro_panic_put(b": ");
        astro_panic_put(text.as_bytes());
    }
    if let Some(loc) = info.location() {
        astro_panic_put(b" at ");
        astro_panic_put(loc.file().as_bytes());
        astro_panic_put(b":");
        astro_panic_put_num(loc.line());
    }
    let api = ASTRO_API.load(core::sync::atomic::Ordering::Relaxed);
    if !api.is_null() {
        let api = unsafe { &*api };
        if api.has_panic() {
            (api.panic)(core::ptr::addr_of!(ASTRO_PANIC_BUF) as *const u8, unsafe { ASTRO_PANIC_LEN });
        }
    }
    loop { core::hint::spin_loop(); }
}

macro_rules! astro_panic_handler {
    () => {
        #[panic_handler]
        fn astro_module_panic(info: &core::panic::PanicInfo) -> ! { astro_report_panic(info) }
    };
}
