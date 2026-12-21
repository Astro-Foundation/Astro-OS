//! Modern VirtIO entropy device using a small polled receive queue.
use crate::drivers::pci::{self, PciAddress};
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;

const VENDOR: u16 = 0x1af4;
const IDS: &[u16] = &[0x1044, 0x1005];
const CAP: u8 = 9;
const COMMON: u8 = 1;
const NOTIFY: u8 = 2;
const VERSION: u64 = 1 << 32;
const PAGE: usize = 4096;
#[derive(Clone, Copy, Default)]
struct Region {
    base: u64,
    off: u32,
    len: u32,
}
#[derive(Clone, Copy, Default)]
struct Caps {
    common: Region,
    notify: Region,
    mult: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}
struct Dma {
    phys: u64,
    virt: *mut u8,
}
unsafe impl Send for Dma {}
struct Driver {
    queue: Dma,
    buf: Dma,
    notify: *mut u8,
    notify_off: u16,
    mult: u32,
    avail: u16,
    used: u16,
}
unsafe impl Send for Driver {}
static DRIVER: Mutex<Option<Driver>> = Mutex::new(None);
fn map(r: Region) -> Option<*mut u8> {
    if r.base == 0 || r.len == 0 {
        return None;
    }
    Some(crate::vmm::map_mmio(
        r.base.checked_add(r.off as u64)?,
        r.len as u64,
    ))
}
fn caps(a: PciAddress) -> Option<Caps> {
    if pci::read32(a, 4) & (1 << 20) == 0 {
        return None;
    }
    let mut p = (pci::read32(a, 0x34) & 0xfc) as u8;
    let mut c = Caps::default();
    for _ in 0..48 {
        if p < 0x40 {
            break;
        }
        let h = pci::read32(a, p);
        let n = (h >> 8) as u8;
        let len = (h >> 16) as u8;
        if h as u8 == CAP && len >= 16 {
            let kind = (h >> 24) as u8;
            let bar = pci::read32(a, p + 4) as u8;
            let r = Region {
                base: pci::bar_memory_base(a, bar)?,
                off: pci::read32(a, p + 8),
                len: pci::read32(a, p + 12),
            };
            if kind == COMMON {
                c.common = r
            } else if kind == NOTIFY && len >= 20 {
                c.notify = r;
                c.mult = pci::read32(a, p + 16)
            }
        }
        if n == 0 {
            break;
        }
        p = n & 0xfc
    }
    if c.common.len >= 56 && c.notify.len > 0 && c.mult > 0 {
        Some(c)
    } else {
        None
    }
}
fn dma(pages: usize) -> Option<Dma> {
    let phys = crate::pmm::alloc_contiguous(pages)?;
    let virt = crate::pmm::phys_to_virt(phys);
    unsafe { ptr::write_bytes(virt, 0, pages * PAGE) }
    Some(Dma { phys, virt })
}
unsafe fn init_one(a: PciAddress, c: Caps) -> Option<Driver> {
    pci::enable_device(a, false, true, true);
    let common = map(c.common)?;
    let notify = map(c.notify)?;
    ptr::write_volatile(common.add(20), 0);
    ptr::write_volatile(common.add(20), 3);
    ptr::write_volatile(common.cast::<u32>(), 0);
    let lo = ptr::read_volatile(common.add(4).cast::<u32>()) as u64;
    ptr::write_volatile(common.cast::<u32>(), 1);
    let hi = ptr::read_volatile(common.add(4).cast::<u32>()) as u64;
    if (lo | (hi << 32)) & VERSION == 0 {
        return None;
    }
    ptr::write_volatile(common.add(8).cast::<u32>(), 0);
    ptr::write_volatile(common.add(12).cast::<u32>(), 0);
    ptr::write_volatile(common.add(8).cast::<u32>(), 1);
    ptr::write_volatile(common.add(12).cast::<u32>(), 1);
    fence(Ordering::SeqCst);
    ptr::write_volatile(common.add(20), 11);
    if ptr::read_volatile(common.add(20)) & 8 == 0 {
        return None;
    }
    ptr::write_volatile(common.add(22).cast::<u16>(), 0);
    let size = ptr::read_volatile(common.add(24).cast::<u16>()).min(8);
    if size < 1 {
        return None;
    }
    let q = dma(2)?;
    let b = dma(1)?;
    let avail = 16;
    let used = 4096;
    let off = ptr::read_volatile(common.add(30).cast::<u16>());
    let no = (off as u64).checked_mul(c.mult as u64)?;
    if no + 2 > c.notify.len as u64 {
        return None;
    }
    ptr::write_volatile(common.add(24).cast::<u16>(), size);
    ptr::write_volatile(
        q.virt.cast::<Desc>(),
        Desc {
            addr: b.phys,
            len: PAGE as u32,
            flags: 2,
            next: 0,
        },
    );
    ptr::write_volatile(common.add(32).cast::<u64>(), q.phys);
    ptr::write_volatile(common.add(40).cast::<u64>(), q.phys + avail as u64);
    ptr::write_volatile(common.add(48).cast::<u64>(), q.phys + used as u64);
    fence(Ordering::SeqCst);
    ptr::write_volatile(common.add(28).cast::<u16>(), 1);
    if ptr::read_volatile(common.add(28).cast::<u16>()) != 1 {
        return None;
    }
    ptr::write_volatile(q.virt.add(avail + 4).cast::<u16>(), 0);
    ptr::write_volatile(q.virt.add(avail + 2).cast::<u16>(), 1);
    ptr::write_volatile(common.add(20), 15);
    ptr::write_volatile(notify.add(no as usize).cast::<u16>(), 0);
    Some(Driver {
        queue: q,
        buf: b,
        notify,
        notify_off: off,
        mult: c.mult,
        avail: 1,
        used: 0,
    })
}
pub fn init() {
    let devices = pci::find_all(VENDOR, IDS);
    for d in devices.iter().copied() {
        if let Some(c) = caps(d.address) {
            if let Some(driver) = unsafe { init_one(d.address, c) } {
                *DRIVER.lock() = Some(driver);
                crate::drivers::registry::claim(d.address, "virtio-rng");
                crate::log_ok!("VirtIO RNG", "Init", "entropy queue active");
                let deadline = crate::clock::Deadline::after_ms(250);
                let mut sample = [0u8; 32];
                while fill(&mut sample) != sample.len() {
                    if deadline.expired() {
                        crate::log_fail!("VirtIO RNG", "SelfTest", "device did not return entropy");
                        return;
                    }
                    core::hint::spin_loop();
                }
                crate::log_ok!(
                    "VirtIO RNG",
                    "SelfTest",
                    "received 32 entropy bytes and replenished the DMA queue"
                );
                return;
            }
            crate::log_fail!(
                "VirtIO RNG",
                "Init",
                "{:02x}:{:02x}.{} rejected device features or queue setup",
                d.address.bus,
                d.address.device,
                d.address.function
            );
        } else {
            crate::log_fail!(
                "VirtIO RNG",
                "Init",
                "{:02x}:{:02x}.{} has no modern PCI capabilities",
                d.address.bus,
                d.address.device,
                d.address.function
            );
        }
    }
    if devices.is_empty() {
        crate::log_ok!("VirtIO RNG", "Init", "No VirtIO random device found");
    }
}
pub fn fill(out: &mut [u8]) -> usize {
    let mut lock = DRIVER.lock();
    let Some(d) = lock.as_mut() else { return 0 };
    let used = unsafe { ptr::read_volatile(d.queue.virt.add(4098).cast::<u16>()) };
    if used == d.used {
        return 0;
    }
    fence(Ordering::Acquire);
    let len = unsafe { ptr::read_volatile(d.queue.virt.add(4100 + 4).cast::<u32>()) } as usize;
    let n = len.min(out.len()).min(PAGE);
    unsafe { ptr::copy_nonoverlapping(d.buf.virt, out.as_mut_ptr(), n) }
    d.used = d.used.wrapping_add(1);
    unsafe {
        ptr::write_volatile(d.queue.virt.add(20).cast::<u16>(), 0);
        d.avail = d.avail.wrapping_add(1);
        ptr::write_volatile(d.queue.virt.add(18).cast::<u16>(), d.avail);
        fence(Ordering::SeqCst);
        ptr::write_volatile(
            d.notify
                .add(d.notify_off as usize * d.mult as usize)
                .cast::<u16>(),
            0,
        )
    }
    n
}
