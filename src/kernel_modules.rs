//! Boot-installed third-party kernel modules (`.amod`, ABI version 1).
use crate::drivers::pci::{self, PciAddress};
use alloc::{string::String, vec::Vec};
use core::{
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};
use spin::Mutex;

const MAGIC: &[u8; 8] = b"ASTMOD\0\0";
const HEADER: usize = 96;
const ABI: u32 = 1;
const SLOT_BASE: u64 = 0xffff_c000_0000_0000;
const SLOT_STRIDE: u64 = 0x0200_0000;
const MAX_IMAGE: u64 = 0x0100_0000;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PF_X: u32 = 1;
const R_X86_64_RELATIVE: u32 = 8;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PciAddressC {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub _reserved: u8,
}
#[repr(C)]
pub struct Api {
    pub abi_version: u32,
    pub struct_size: u32,
    pub log: extern "C" fn(u8, *const u8, usize),
    pub pci_find: extern "C" fn(u16, u16, *mut PciAddressC) -> bool,
    pub pci_read32: extern "C" fn(PciAddressC, u8) -> u32,
    pub pci_write32: extern "C" fn(PciAddressC, u8, u32),
    pub pci_enable: extern "C" fn(PciAddressC, bool, bool, bool),
    pub pci_register: extern "C" fn(u16, u16, extern "C" fn(PciAddressC) -> bool) -> usize,
    pub pci_register_class: extern "C" fn(u8, u8, extern "C" fn(PciAddressC) -> bool) -> usize,
    pub map_mmio: extern "C" fn(u64, u64) -> *mut u8,
    pub dma_alloc: extern "C" fn(usize, *mut u64) -> *mut u8,
    pub dma_free: extern "C" fn(u64, usize),
    // --- appended after the original ABI v1 table (older modules never read
    // past their own, shorter `struct_size`) ---
    /// Registers the display driver for the boot framebuffer: (name, name_len,
    /// vram_phys, vram_size, max_width, max_height, set_mode).
    pub display_register: extern "C" fn(
        *const u8,
        usize,
        u64,
        u64,
        u32,
        u32,
        extern "C" fn(u32, u32, *mut crate::framebuffer::ModeInfo) -> bool,
    ) -> bool,
    /// Like `pci_register`, but `probe` also receives `ctx`, so a driver does
    /// not need globals to find its own state.
    pub pci_register_ctx: extern "C" fn(
        u16,
        u16,
        extern "C" fn(PciAddressC, *mut c_void) -> bool,
        *mut c_void,
    ) -> usize,
    /// Like `pci_register_class`, with a context pointer.
    pub pci_register_class_ctx: extern "C" fn(
        u8,
        u8,
        extern "C" fn(PciAddressC, *mut c_void) -> bool,
        *mut c_void,
    ) -> usize,
    /// Reports an unrecoverable module error (message, length) and stops the
    /// kernel with a panic screen. Module code cannot be unwound, so this is
    /// what a module's `#[panic_handler]` should call.
    pub panic: extern "C" fn(*const u8, usize) -> !,
    /// Records that the calling module now drives this PCI device, so no other
    /// driver (built-in or module) binds it. Returns false if the device is
    /// unknown or already owned. Modules that find their hardware with `pci_find`
    /// should call this once they commit to it; `pci_register*` claims for you.
    pub pci_claim: extern "C" fn(PciAddressC) -> bool,
}
struct Loaded {
    name: String,
    base: u64,
    size: u64,
}
static LOADED: Mutex<Vec<Loaded>> = Mutex::new(Vec::new());
static NEXT_SLOT: AtomicU64 = AtomicU64::new(0);
/// Display driver registered by the module that is being initialised right now,
/// so a failed `init` can withdraw it before the module's code is unmapped.
static PENDING_DISPLAY: Mutex<Option<String>> = Mutex::new(None);
/// Registry name of the module whose `init` is running ("module:<name>"); PCI
/// devices a module claims are recorded under it.
static CURRENT_OWNER: Mutex<Option<String>> = Mutex::new(None);

fn current_owner() -> String {
    CURRENT_OWNER
        .lock()
        .clone()
        .unwrap_or_else(|| String::from("module:unknown"))
}
static API: Api = Api {
    abi_version: ABI,
    struct_size: size_of::<Api>() as u32,
    log: api_log,
    pci_find: api_pci_find,
    pci_read32: api_pci_read,
    pci_write32: api_pci_write,
    pci_enable: api_pci_enable,
    pci_register: api_pci_register,
    pci_register_class: api_pci_register_class,
    map_mmio: api_map_mmio,
    dma_alloc: api_dma_alloc,
    dma_free: api_dma_free,
    display_register: api_display_register,
    pci_register_ctx: api_pci_register_ctx,
    pci_register_class_ctx: api_pci_register_class_ctx,
    panic: api_panic,
    pci_claim: api_pci_claim,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Ehdr {
    ident: [u8; 16],
    kind: u16,
    machine: u16,
    version: u32,
    entry: u64,
    phoff: u64,
    shoff: u64,
    flags: u32,
    ehsize: u16,
    phentsize: u16,
    phnum: u16,
    shentsize: u16,
    shnum: u16,
    shstrndx: u16,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Phdr {
    kind: u32,
    flags: u32,
    offset: u64,
    vaddr: u64,
    paddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Dyn {
    tag: i64,
    value: u64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Rela {
    offset: u64,
    info: u64,
    addend: i64,
}
fn u16at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}
fn as_struct<T: Copy>(b: &[u8], o: usize) -> Option<T> {
    let end = o.checked_add(size_of::<T>())?;
    let s = b.get(o..end)?;
    Some(unsafe { ptr::read_unaligned(s.as_ptr().cast()) })
}

extern "C" fn api_log(level: u8, msg: *const u8, len: usize) {
    if msg.is_null() || len > 1024 {
        return;
    }
    let s = unsafe { core::slice::from_raw_parts(msg, len) };
    let Ok(s) = core::str::from_utf8(s) else {
        return;
    };
    match level {
        0 => crate::log_debug!("Module", "Log", "{}", s),
        1 => crate::log_ok!("Module", "Log", "{}", s),
        _ => crate::log_fail!("Module", "Log", "{}", s),
    }
}
extern "C" fn api_pci_find(v: u16, d: u16, out: *mut PciAddressC) -> bool {
    if out.is_null() {
        return false;
    }
    let Some(dev) = pci::find(v, d) else {
        return false;
    };
    unsafe {
        *out = PciAddressC {
            bus: dev.address.bus,
            device: dev.address.device,
            function: dev.address.function,
            _reserved: 0,
        }
    }
    true
}
fn pci_addr(a: PciAddressC) -> PciAddress {
    PciAddress {
        bus: a.bus,
        device: a.device,
        function: a.function,
    }
}
extern "C" fn api_pci_read(a: PciAddressC, o: u8) -> u32 {
    pci::read32(pci_addr(a), o)
}
extern "C" fn api_pci_write(a: PciAddressC, o: u8, v: u32) {
    pci::write32(pci_addr(a), o, v)
}
extern "C" fn api_pci_enable(a: PciAddressC, io: bool, mem: bool, bm: bool) {
    pci::enable_device(pci_addr(a), io, mem, bm)
}
fn to_c(d: &pci::PciDevice) -> PciAddressC {
    PciAddressC {
        bus: d.address.bus,
        device: d.address.device,
        function: d.address.function,
        _reserved: 0,
    }
}
/// Offers each unowned device to `probe` and counts the ones it claims. Devices
/// another driver already owns are not offered; a device the probe accepts is
/// recorded in the registry under the calling module. The device list is an owned
/// snapshot, so no PCI or registry lock is held while module code runs.
fn offer(devices: Vec<pci::PciDevice>, mut probe: impl FnMut(PciAddressC) -> bool) -> usize {
    let owner = current_owner();
    let mut claimed = 0;
    for d in &devices {
        if crate::drivers::registry::owner(d.address).is_some() {
            continue;
        }
        if probe(to_c(d)) && crate::drivers::registry::claim(d.address, &owner) {
            claimed += 1;
        }
    }
    claimed
}
extern "C" fn api_pci_register(
    vendor: u16,
    device: u16,
    probe: extern "C" fn(PciAddressC) -> bool,
) -> usize {
    offer(pci::find_all(vendor, &[device]), |a| probe(a))
}
extern "C" fn api_pci_register_class(
    class: u8,
    subclass: u8,
    probe: extern "C" fn(PciAddressC) -> bool,
) -> usize {
    offer(pci::find_class(class, subclass), |a| probe(a))
}
extern "C" fn api_pci_register_ctx(
    vendor: u16,
    device: u16,
    probe: extern "C" fn(PciAddressC, *mut c_void) -> bool,
    ctx: *mut c_void,
) -> usize {
    offer(pci::find_all(vendor, &[device]), |a| probe(a, ctx))
}
extern "C" fn api_pci_register_class_ctx(
    class: u8,
    subclass: u8,
    probe: extern "C" fn(PciAddressC, *mut c_void) -> bool,
    ctx: *mut c_void,
) -> usize {
    offer(pci::find_class(class, subclass), |a| probe(a, ctx))
}
extern "C" fn api_panic(msg: *const u8, len: usize) -> ! {
    let text = if msg.is_null() || len > 512 {
        "<no message>"
    } else {
        core::str::from_utf8(unsafe { core::slice::from_raw_parts(msg, len) })
            .unwrap_or("<message is not valid UTF-8>")
    };
    panic!("kernel module panicked: {}", text)
}
extern "C" fn api_pci_claim(a: PciAddressC) -> bool {
    let address = pci::PciAddress {
        bus: a.bus,
        device: a.device,
        function: a.function,
    };
    crate::drivers::registry::claim(address, &current_owner())
}
extern "C" fn api_map_mmio(p: u64, n: u64) -> *mut u8 {
    crate::vmm::map_mmio(p, n)
}
extern "C" fn api_dma_alloc(pages: usize, phys: *mut u64) -> *mut u8 {
    if phys.is_null() || pages == 0 || pages > 256 {
        return ptr::null_mut();
    }
    let Some(p) = crate::pmm::alloc_contiguous(pages) else {
        return ptr::null_mut();
    };
    unsafe { *phys = p }
    crate::pmm::phys_to_virt(p)
}
extern "C" fn api_dma_free(p: u64, pages: usize) {
    if pages > 0 && pages <= 256 {
        crate::pmm::free_frames(p, pages)
    }
}

extern "C" fn api_display_register(
    name: *const u8,
    name_len: usize,
    fb_phys: u64,
    fb_size: u64,
    max_width: u32,
    max_height: u32,
    set_mode: extern "C" fn(u32, u32, *mut crate::framebuffer::ModeInfo) -> bool,
) -> bool {
    if name.is_null() || name_len == 0 || name_len > 31 {
        return false;
    }
    let bytes = unsafe { core::slice::from_raw_parts(name, name_len) };
    let Ok(name) = core::str::from_utf8(bytes) else {
        return false;
    };
    let registered =
        crate::framebuffer::register_display(name, fb_phys, fb_size, max_width, max_height, set_mode);
    if registered {
        *PENDING_DISPLAY.lock() = Some(String::from(name));
    }
    registered
}

/// Owns the physical frames and virtual mappings of a module image while it is
/// being loaded. Unless `commit` is called, dropping it unmaps the pages and
/// returns the frames to the allocator, so every early `?` return in
/// `map_image` cleans up after itself.
struct ImageGuard {
    slot: u64,
    /// (virtual address, physical frame, final protection)
    pages: Vec<(u64, u64, u64)>,
    armed: bool,
}
impl ImageGuard {
    fn commit(&mut self) {
        self.armed = false;
    }
}
impl Drop for ImageGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        for &(va, phys, _) in &self.pages {
            // The frame is freed from our own record, not from what the page
            // table says: a page that was allocated but never mapped must be
            // returned too.
            let _ = crate::vmm::unmap_page(va);
            crate::pmm::free_frame(phys);
        }
        // Loads are sequential, so the slot can be reused if nothing else took one.
        let _ = NEXT_SLOT.compare_exchange(self.slot + 1, self.slot, Ordering::Relaxed, Ordering::Relaxed);
    }
}

fn map_image(elf: &[u8], entry: u64, name: &str) -> Result<Loaded, &'static str> {
    if elf.len() < size_of::<Ehdr>() {
        return Err("truncated ELF header");
    }
    let h: Ehdr = as_struct(elf, 0).ok_or("bad ELF header")?;
    if &h.ident[..4] != b"\x7fELF"
        || h.ident[4] != 2
        || h.ident[5] != 1
        || h.kind != 3
        || h.machine != 62
    {
        return Err("expected x86-64 ET_DYN ELF");
    }
    if h.phentsize as usize != size_of::<Phdr>() || h.phnum == 0 || h.phnum > 64 {
        return Err("invalid program header table");
    }
    let phbytes = (h.phnum as usize)
        .checked_mul(size_of::<Phdr>())
        .ok_or("program header overflow")?;
    let phend = (h.phoff as usize)
        .checked_add(phbytes)
        .ok_or("program header overflow")?;
    if phend > elf.len() {
        return Err("truncated program headers");
    }
    let mut phdrs = Vec::new();
    let (mut min, mut max) = (u64::MAX, 0u64);
    let mut entry_exec = false;
    for i in 0..h.phnum as usize {
        let p: Phdr = as_struct(elf, h.phoff as usize + i * size_of::<Phdr>()).ok_or("bad phdr")?;
        if p.kind != PT_LOAD {
            continue;
        }
        let end = p.vaddr.checked_add(p.memsz).ok_or("segment overflow")?;
        if p.filesz > p.memsz
            || p.offset.checked_add(p.filesz).ok_or("segment overflow")? > elf.len() as u64
        {
            return Err("invalid load segment");
        };
        min = min.min(p.vaddr & !4095);
        max = max.max(end.checked_add(4095).ok_or("segment overflow")? & !4095);
        if p.flags & PF_X != 0 && entry >= p.vaddr && entry < end {
            entry_exec = true
        }
        phdrs.push(p)
    }
    if phdrs.is_empty() || max <= min || max - min > MAX_IMAGE || !entry_exec {
        return Err("invalid module image layout or entry point");
    }
    *PENDING_DISPLAY.lock() = None;
    let slot = NEXT_SLOT.fetch_add(1, Ordering::Relaxed);
    let mut image = ImageGuard {
        slot,
        pages: Vec::new(),
        armed: true,
    };
    let base = SLOT_BASE
        .checked_add(
            slot.checked_mul(SLOT_STRIDE)
                .ok_or("module address overflow")?,
        )
        .ok_or("module address overflow")?;
    for p in &phdrs {
        let start = p.vaddr & !4095;
        let end = p
            .vaddr
            .checked_add(p.memsz)
            .and_then(|v| v.checked_add(4095))
            .ok_or("segment overflow")?
            & !4095;
        let flags = if p.flags & PF_X != 0 {
            crate::vmm::KERNEL_RX
        } else if p.flags & 2 != 0 {
            crate::vmm::KERNEL_RW
        } else {
            crate::vmm::KERNEL_RO
        };
        let mut va = base + (start - min);
        while va < base + (end - min) {
            let phys = crate::pmm::alloc_frame_zeroed().ok_or("out of physical memory")?;
            // Record the frame before mapping it so the guard always owns it.
            image.pages.push((va, phys, flags));
            // Populate and relocate with writable NX mappings first.
            crate::vmm::map_page(va, phys, crate::vmm::KERNEL_RW);
            va += 4096
        }
    }
    for p in &phdrs {
        let dst = (base + (p.vaddr - min)) as *mut u8;
        unsafe {
            ptr::copy_nonoverlapping(elf.as_ptr().add(p.offset as usize), dst, p.filesz as usize);
            ptr::write_bytes(dst.add(p.filesz as usize), 0, (p.memsz - p.filesz) as usize)
        }
    }
    // Apply the only supported dynamic relocation: local position-independent
    // addresses. Modules must not import arbitrary kernel symbols.
    for i in 0..h.phnum as usize {
        let p: Phdr = as_struct(elf, h.phoff as usize + i * size_of::<Phdr>()).unwrap();
        if p.kind != PT_DYNAMIC {
            continue;
        }
        if p.vaddr < min || p.vaddr.checked_add(p.memsz).is_none_or(|end| end > max) {
            return Err("dynamic table outside load segments");
        }
        let dynptr = (base + (p.vaddr - min)) as *const Dyn;
        let count = (p.memsz as usize) / size_of::<Dyn>();
        let (mut rela, mut relasz, mut relaent) = (0u64, 0usize, size_of::<Rela>());
        for j in 0..count {
            let d = unsafe { ptr::read_unaligned(dynptr.add(j)) };
            match d.tag {
                7 => rela = d.value,
                8 => relasz = d.value as usize,
                9 => relaent = d.value as usize,
                0 => break,
                _ => {}
            }
        }
        if rela != 0 {
            if relaent != size_of::<Rela>() || relasz % relaent != 0 || relasz > 1024 * 1024 {
                return Err("invalid dynamic relocation table");
            }
            let rela_offset = rela
                .checked_sub(min)
                .ok_or("relocation table outside image")?;
            if rela_offset
                .checked_add(relasz as u64)
                .is_none_or(|end| end > max - min)
            {
                return Err("relocation table outside image");
            }
            let rptr = (base + rela_offset) as *const Rela;
            for j in 0..relasz / relaent {
                let r = unsafe { ptr::read_unaligned(rptr.add(j)) };
                if r.info as u32 == 0 {
                    continue;
                }
                if r.info as u32 != R_X86_64_RELATIVE {
                    return Err("unsupported external relocation; use the module API table");
                }
                let target = base
                    .checked_add(
                        r.offset
                            .checked_sub(min)
                            .ok_or("relocation target outside image")?,
                    )
                    .ok_or("relocation target overflow")?;
                if target < base || target + 8 > base + (max - min) {
                    return Err("relocation target outside image");
                }
                unsafe {
                    ptr::write_unaligned(
                        target as *mut u64,
                        (base as i128 + r.addend as i128) as u64,
                    )
                }
            }
        }
    }
    for &(va, phys, flags) in &image.pages {
        crate::vmm::map_page(va, phys, flags);
    }
    let entry_addr = base + (entry - min);
    let init: extern "C" fn(*const Api) -> i32 =
        unsafe { core::mem::transmute(entry_addr as usize) };
    *CURRENT_OWNER.lock() = Some(alloc::format!("module:{}", name.replace('/', "_")));
    let status = init(&API);
    if status != 0 {
        // The module's code is about to be unmapped: withdraw everything it
        // registered or claimed that would keep pointing into it.
        crate::drivers::registry::release_all(&current_owner());
        *CURRENT_OWNER.lock() = None;
        if let Some(name) = PENDING_DISPLAY.lock().take() {
            crate::framebuffer::unregister_display(&name);
        }
        return Err("module init returned an error");
    }
    *PENDING_DISPLAY.lock() = None;
    *CURRENT_OWNER.lock() = None;
    image.commit();
    Ok(Loaded {
        name: String::from(name),
        base,
        size: max - min,
    })
}
fn load_amod(bytes: &[u8]) -> Result<Loaded, &'static str> {
    if bytes.len() < HEADER || bytes.get(..8) != Some(MAGIC.as_slice()) {
        return Err("bad AMOD magic/header");
    }
    let version = u16at(bytes, 8).ok_or("bad AMOD")?;
    let hs = u16at(bytes, 10).ok_or("bad AMOD")? as usize;
    let abi = u32at(bytes, 12).ok_or("bad AMOD")?;
    let size = u64at(bytes, 16).ok_or("bad AMOD")? as usize;
    let entry = u64at(bytes, 24).ok_or("bad AMOD")?;
    let n = u16at(bytes, 32).ok_or("bad AMOD")? as usize;
    if version != 1
        || hs != HEADER
        || abi != ABI
        || n == 0
        || n > 60
        || size > bytes.len().saturating_sub(HEADER)
    {
        return Err("unsupported AMOD version, ABI, or size");
    }
    let name = core::str::from_utf8(bytes.get(36..36 + n).ok_or("bad module name")?)
        .map_err(|_| "invalid module name")?;
    map_image(&bytes[HEADER..HEADER + size], entry, name)
}
pub fn init() {
    let mut count = 0;
    for file in crate::initramfs::entries() {
        if !file.name.starts_with("lib/modules/") || !file.name.ends_with(".amod") {
            continue;
        }
        match load_amod(file.data) {
            Ok(m) => {
                crate::log_ok!(
                    "Module",
                    "Load",
                    "{} loaded at {:#x} ({} bytes)",
                    m.name,
                    m.base,
                    m.size
                );
                LOADED.lock().push(m);
                count += 1
            }
            Err(e) => crate::log_fail!("Module", "Load", "{} rejected: {}", file.name, e),
        }
    }
    crate::log_ok!("Module", "Init", "{} installed module(s) loaded", count)
}