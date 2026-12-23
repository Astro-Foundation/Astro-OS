//! Modern VirtIO memory balloon: the host asks for RAM back (or returns it) by
//! changing `num_pages`; the guest hands over or reclaims 4 KiB frames.
use crate::drivers::pci::{self, PciAddress, PciDevice};
use crate::drivers::registry::{Driver, PciMatch, ProbeError};
use alloc::vec::Vec;
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;

const PAGE: usize = 4096;
const BATCH: usize = 256;
/// Frames the balloon never takes (64 MiB), so the guest keeps running.
const RESERVE: usize = 16 * 1024;
const AVAIL: usize = 256;
const USED: usize = PAGE;

static IDS: [PciMatch; 2] = [PciMatch::id(0x1af4, 0x1045), PciMatch::id(0x1af4, 0x1002)];

struct Queue {
    mem: *mut u8,
    notify: *mut u16,
    index: u16,
    seq: u16,
}

struct Balloon {
    common: *mut u8,
    config: *mut u32,
    inflate: Queue,
    deflate: Queue,
    /// One page holding the frame numbers of the current request.
    pfns_phys: u64,
    pfns: *mut u32,
    held: Vec<u32>,
    broken: bool,
}
unsafe impl Send for Balloon {}

static STATE: Mutex<Option<Balloon>> = Mutex::new(None);

unsafe fn w8(base: *mut u8, off: usize, v: u8) {
    ptr::write_volatile(base.add(off), v)
}
unsafe fn w16(base: *mut u8, off: usize, v: u16) {
    ptr::write_volatile(base.add(off).cast::<u16>(), v)
}
unsafe fn w32(base: *mut u8, off: usize, v: u32) {
    ptr::write_volatile(base.add(off).cast::<u32>(), v)
}
unsafe fn w64(base: *mut u8, off: usize, v: u64) {
    w32(base, off, v as u32);
    w32(base, off + 4, (v >> 32) as u32);
}
unsafe fn r8(base: *mut u8, off: usize) -> u8 {
    ptr::read_volatile(base.add(off))
}
unsafe fn r16(base: *mut u8, off: usize) -> u16 {
    ptr::read_volatile(base.add(off).cast::<u16>())
}
unsafe fn r32(base: *mut u8, off: usize) -> u32 {
    ptr::read_volatile(base.add(off).cast::<u32>())
}

/// The common, notify and device-config regions, plus the notify multiplier.
fn capabilities(a: PciAddress) -> Option<(*mut u8, *mut u8, *mut u8, usize)> {
    if pci::read32(a, 4) & (1 << 20) == 0 {
        return None;
    }
    let mut regions: [*mut u8; 3] = [ptr::null_mut(); 3];
    let mut multiplier = 0usize;
    let mut p = (pci::read32(a, 0x34) & 0xfc) as u8;
    for _ in 0..48 {
        if p < 0x40 {
            break;
        }
        let header = pci::read32(a, p);
        let kind = (header >> 24) as u8;
        // Vendor capability: 1 = common, 2 = notify, 4 = device config.
        let slot = match kind {
            1 => Some(0),
            2 => Some(1),
            4 => Some(2),
            _ => None,
        };
        if header as u8 == 9 {
            if let Some(slot) = slot {
                let bar = pci::read32(a, p + 4) as u8;
                // An I/O BAR copy of a region is skipped.
                if let Some(base) = pci::bar_memory_base(a, bar) {
                    let offset = pci::read32(a, p + 8) as u64;
                    let length = pci::read32(a, p + 12) as u64;
                    if regions[slot].is_null() && base != 0 && length != 0 {
                        regions[slot] = crate::vmm::map_mmio(base + offset, length);
                        if kind == 2 {
                            multiplier = pci::read32(a, p + 16) as usize;
                        }
                    }
                }
            }
        }
        p = ((header >> 8) & 0xfc) as u8;
    }
    if regions.iter().any(|r| r.is_null()) {
        return None;
    }
    Some((regions[0], regions[1], regions[2], multiplier))
}

unsafe fn setup_queue(common: *mut u8, notify: *mut u8, multiplier: usize, index: u16) -> Option<Queue> {
    w16(common, 22, index);
    let size = r16(common, 24).min(8);
    if size == 0 {
        return None;
    }
    let phys = crate::pmm::alloc_contiguous(2)?;
    let mem = crate::pmm::phys_to_virt(phys);
    ptr::write_bytes(mem, 0, 2 * PAGE);
    w16(mem, AVAIL, 1); // no interrupts: completion is polled
    w16(common, 24, size);
    w64(common, 32, phys);
    w64(common, 40, phys + AVAIL as u64);
    w64(common, 48, phys + USED as u64);
    let offset = r16(common, 30) as usize * multiplier;
    w16(common, 28, 1);
    Some(Queue {
        mem,
        notify: notify.add(offset).cast::<u16>(),
        index,
        seq: 0,
    })
}

/// Sends one read-only buffer and waits for the device to consume it. Every
/// available-ring entry stays 0, so descriptor 0 is reused each time.
unsafe fn submit(q: &mut Queue, phys: u64, len: usize) -> bool {
    w64(q.mem, 0, phys);
    w32(q.mem, 8, len as u32);
    w32(q.mem, 12, 0);
    q.seq = q.seq.wrapping_add(1);
    fence(Ordering::SeqCst);
    w16(q.mem, AVAIL + 2, q.seq);
    fence(Ordering::SeqCst);
    ptr::write_volatile(q.notify, q.index);
    let (mem, seq) = (q.mem, q.seq);
    crate::clock::spin_until(100, || r16(mem, USED + 2) == seq)
}

impl Balloon {
    fn adjust(&mut self) {
        let target = unsafe { r32(self.config.cast::<u8>(), 0) } as usize;
        let before = self.held.len();
        // Bounded work per tick: at most 64 MiB.
        for _ in 0..64 {
            let have = self.held.len();
            if self.broken || have == target {
                break;
            }
            if have < target {
                let spare = crate::pmm::free_frame_count().saturating_sub(RESERVE);
                let want = (target - have).min(BATCH).min(spare);
                let mut n = 0;
                while n < want {
                    let Some(phys) = crate::pmm::alloc_frame() else { break };
                    let pfn = (phys / PAGE as u64) as u32;
                    unsafe { ptr::write_volatile(self.pfns.add(n), pfn) }
                    self.held.push(pfn);
                    n += 1;
                }
                if n == 0 {
                    break;
                }
                // On timeout the device may still use the frames: keep them.
                self.broken = !unsafe { submit(&mut self.inflate, self.pfns_phys, n * 4) };
            } else {
                let n = (have - target).min(BATCH);
                for i in 0..n {
                    unsafe { ptr::write_volatile(self.pfns.add(i), self.held[have - n + i]) }
                }
                if unsafe { submit(&mut self.deflate, self.pfns_phys, n * 4) } {
                    for pfn in self.held.drain(have - n..) {
                        crate::pmm::free_frame(pfn as u64 * PAGE as u64);
                    }
                } else {
                    self.broken = true;
                }
            }
        }
        if self.held.len() != before {
            unsafe { w32(self.config.cast::<u8>(), 4, self.held.len() as u32) }
            crate::log_ok!(
                "VirtIO Balloon",
                "Resize",
                "{} MiB held (host asks for {} MiB)",
                self.held.len() / 256,
                target / 256
            );
        }
        if self.broken {
            crate::log_fail!("VirtIO Balloon", "Queue", "device stopped responding; balloon disabled");
        }
    }
}

unsafe fn bring_up(a: PciAddress) -> Result<Balloon, &'static str> {
    pci::enable_device(a, false, true, true);
    let (common, notify, config, multiplier) =
        capabilities(a).ok_or("no modern VirtIO capabilities")?;
    w8(common, 20, 0);
    if !crate::clock::spin_until(100, || r8(common, 20) == 0) {
        return Err("reset timed out");
    }
    w8(common, 20, 1 | 2); // acknowledge, driver
    w32(common, 0, 1);
    if r32(common, 4) & 1 == 0 {
        return Err("device is not VirtIO 1.0");
    }
    // Accept VERSION_1 only.
    w32(common, 8, 0);
    w32(common, 12, 0);
    w32(common, 8, 1);
    w32(common, 12, 1);
    w8(common, 20, 1 | 2 | 8);
    if r8(common, 20) & 8 == 0 {
        return Err("features rejected");
    }
    let inflate = setup_queue(common, notify, multiplier, 0).ok_or("inflate queue setup failed")?;
    let deflate = setup_queue(common, notify, multiplier, 1).ok_or("deflate queue setup failed")?;
    let pfns_phys = crate::pmm::alloc_frame_zeroed().ok_or("out of memory")?;
    w8(common, 20, 1 | 2 | 4 | 8); // driver OK
    Ok(Balloon {
        common,
        config: config.cast::<u32>(),
        inflate,
        deflate,
        pfns_phys,
        pfns: crate::pmm::phys_to_virt(pfns_phys).cast::<u32>(),
        held: Vec::new(),
        broken: false,
    })
}

pub struct BalloonDriver;
pub static DRIVER: BalloonDriver = BalloonDriver;

impl Driver for BalloonDriver {
    fn name(&self) -> &'static str {
        "virtio-balloon"
    }
    fn pci_ids(&self) -> &'static [PciMatch] {
        &IDS
    }
    fn probe(&self, dev: &PciDevice) -> Result<(), ProbeError> {
        let mut state = STATE.lock();
        if state.is_some() {
            return Err(ProbeError::NotSupported);
        }
        *state = Some(unsafe { bring_up(dev.address) }.map_err(ProbeError::Failed)?);
        crate::log_ok!("VirtIO Balloon", "Init", "ready");
        Ok(())
    }
    fn remove(&self, _dev: &PciDevice) {
        if let Some(mut balloon) = STATE.lock().take() {
            // After reset the device no longer refers to any guest memory.
            unsafe { w8(balloon.common, 20, 0) }
            for pfn in balloon.held.drain(..) {
                crate::pmm::free_frame(pfn as u64 * PAGE as u64);
            }
        }
    }
    fn poll(&self) {
        if let Some(balloon) = STATE.lock().as_mut() {
            if !balloon.broken {
                balloon.adjust();
            }
        }
    }
}
