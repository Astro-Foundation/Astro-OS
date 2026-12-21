//! Minimal modern VirtIO input keyboard driver with a polled event queue.
use crate::drivers::pci::{self, PciAddress};
use alloc::collections::VecDeque;
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;
const V: u16 = 0x1af4;
const IDS: &[u16] = &[0x1052, 0x1012];
const PAGE: usize = 4096;
#[derive(Clone, Copy, Default)]
struct R {
    base: u64,
    off: u32,
    len: u32,
}
#[derive(Clone, Copy, Default)]
struct C {
    common: R,
    notify: R,
    mult: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct D {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct E {
    kind: u16,
    code: u16,
    value: u32,
}
struct Mem {
    phys: u64,
    virt: *mut u8,
}
unsafe impl Send for Mem {}
struct Dev {
    q: Mem,
    events: Mem,
    notify: *mut u8,
    no: u16,
    mult: u32,
    size: u16,
    avail: u16,
    used: u16,
    shift: bool,
}
unsafe impl Send for Dev {}
static DEV: Mutex<Option<Dev>> = Mutex::new(None);
static BYTES: Mutex<VecDeque<u8>> = Mutex::new(VecDeque::new());
fn dma(p: usize) -> Option<Mem> {
    let x = crate::pmm::alloc_contiguous(p)?;
    let v = crate::pmm::phys_to_virt(x);
    unsafe { ptr::write_bytes(v, 0, p * PAGE) }
    Some(Mem { phys: x, virt: v })
}
fn map(r: R) -> Option<*mut u8> {
    if r.base == 0 || r.len == 0 {
        return None;
    }
    Some(crate::vmm::map_mmio(
        r.base.checked_add(r.off as u64)?,
        r.len as u64,
    ))
}
fn caps(a: PciAddress) -> Option<C> {
    if pci::read32(a, 4) & (1 << 20) == 0 {
        return None;
    }
    let mut p = (pci::read32(a, 0x34) & 0xfc) as u8;
    let mut c = C::default();
    for _ in 0..48 {
        if p < 0x40 {
            break;
        }
        let h = pci::read32(a, p);
        let next = (h >> 8) as u8;
        let len = (h >> 16) as u8;
        if h as u8 == 9 && len >= 16 {
            let kind = (h >> 24) as u8;
            let r = R {
                base: pci::bar_memory_base(a, pci::read32(a, p + 4) as u8)?,
                off: pci::read32(a, p + 8),
                len: pci::read32(a, p + 12),
            };
            if kind == 1 {
                c.common = r
            } else if kind == 2 && len >= 20 {
                c.notify = r;
                c.mult = pci::read32(a, p + 16)
            }
        }
        if next == 0 {
            break;
        }
        p = next & 0xfc
    }
    if c.common.len >= 56 && c.notify.len > 0 && c.mult > 0 {
        Some(c)
    } else {
        None
    }
}
unsafe fn setup(a: PciAddress, c: C) -> Option<Dev> {
    pci::enable_device(a, false, true, true);
    let cm = map(c.common)?;
    let no = map(c.notify)?;
    ptr::write_volatile(cm.add(20), 0);
    ptr::write_volatile(cm.add(20), 3);
    ptr::write_volatile(cm.cast::<u32>(), 0);
    let lo = ptr::read_volatile(cm.add(4).cast::<u32>()) as u64;
    ptr::write_volatile(cm.cast::<u32>(), 1);
    let hi = ptr::read_volatile(cm.add(4).cast::<u32>()) as u64;
    if (lo | (hi << 32)) & (1 << 32) == 0 {
        return None;
    }
    ptr::write_volatile(cm.add(8).cast::<u32>(), 0);
    ptr::write_volatile(cm.add(12).cast::<u32>(), 0);
    ptr::write_volatile(cm.add(8).cast::<u32>(), 1);
    ptr::write_volatile(cm.add(12).cast::<u32>(), 1);
    fence(Ordering::SeqCst);
    ptr::write_volatile(cm.add(20), 11);
    if ptr::read_volatile(cm.add(20)) & 8 == 0 {
        return None;
    }
    ptr::write_volatile(cm.add(22).cast::<u16>(), 0);
    let size = ptr::read_volatile(cm.add(24).cast::<u16>()).min(16);
    if size < 2 || !size.is_power_of_two() {
        return None;
    }
    let q = dma(2)?;
    let events = dma(1)?;
    let avail = align((size as usize) * 16, 2);
    let used = align(avail + 6 + size as usize * 2, PAGE);
    let n = ptr::read_volatile(cm.add(30).cast::<u16>());
    let noff = (n as u64).checked_mul(c.mult as u64)?;
    if noff + 2 > c.notify.len as u64 {
        return None;
    }
    ptr::write_volatile(cm.add(24).cast::<u16>(), size);
    for id in 0..size as usize {
        ptr::write_volatile(
            q.virt.add(id * 16).cast::<D>(),
            D {
                addr: events.phys + (id * 8) as u64,
                len: 8,
                flags: 2,
                next: 0,
            },
        );
        ptr::write_volatile(q.virt.add(avail + 4 + id * 2).cast::<u16>(), id as u16)
    }
    ptr::write_volatile(cm.add(32).cast::<u64>(), q.phys);
    ptr::write_volatile(cm.add(40).cast::<u64>(), q.phys + avail as u64);
    ptr::write_volatile(cm.add(48).cast::<u64>(), q.phys + used as u64);
    fence(Ordering::SeqCst);
    ptr::write_volatile(cm.add(28).cast::<u16>(), 1);
    if ptr::read_volatile(cm.add(28).cast::<u16>()) != 1 {
        return None;
    }
    ptr::write_volatile(q.virt.add(avail + 2).cast::<u16>(), size);
    ptr::write_volatile(cm.add(20), 15);
    ptr::write_volatile(no.add(noff as usize).cast::<u16>(), 0);
    Some(Dev {
        q,
        events,
        notify: no,
        no: n,
        mult: c.mult,
        size,
        avail: size,
        used: 0,
        shift: false,
    })
}
fn align(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}
pub fn init() {
    for d in pci::find_all(V, IDS) {
        if let Some(c) = caps(d.address) {
            if let Some(dev) = unsafe { setup(d.address, c) } {
                *DEV.lock() = Some(dev);
                crate::drivers::registry::claim(d.address, "virtio-input");
                crate::log_ok!("VirtIO Input", "Init", "keyboard event queue active");
                return;
            }
        }
    }
    crate::log_ok!("VirtIO Input", "Init", "No VirtIO keyboard found")
}
pub fn poll() {
    let mut g = DEV.lock();
    let Some(d) = g.as_mut() else { return };
    let used_off = align(16 * d.size as usize, 2);
    let used_off = align(used_off + 6 + d.size as usize * 2, PAGE);
    loop {
        let idx = unsafe { ptr::read_volatile(d.q.virt.add(used_off + 2).cast::<u16>()) };
        if idx == d.used {
            break;
        }
        fence(Ordering::Acquire);
        let elem = unsafe {
            ptr::read_volatile(
                d.q.virt
                    .add(used_off + 4 + (d.used as usize % d.size as usize) * 8)
                    .cast::<u32>(),
            )
        } as usize;
        d.used = d.used.wrapping_add(1);
        if elem >= d.size as usize {
            continue;
        }
        let ev = unsafe { ptr::read_volatile(d.events.virt.add(elem * 8).cast::<E>()) };
        if ev.kind == 1 {
            let key = ev.code as u8;
            if key == 42 || key == 54 {
                d.shift = ev.value != 0
            } else if ev.value == 1 {
                if let Some(ch) = key_ascii(key, d.shift) {
                    BYTES.lock().push_back(ch)
                }
            }
        }
        unsafe {
            ptr::write_volatile(
                d.q.virt
                    .add(16 * d.size as usize + 4 + (d.avail as usize % d.size as usize) * 2)
                    .cast::<u16>(),
                elem as u16,
            )
        }
        d.avail = d.avail.wrapping_add(1);
        unsafe {
            ptr::write_volatile(
                d.q.virt.add(16 * d.size as usize + 2).cast::<u16>(),
                d.avail,
            );
            fence(Ordering::SeqCst);
            ptr::write_volatile(
                d.notify.add(d.no as usize * d.mult as usize).cast::<u16>(),
                0,
            )
        }
    }
}
pub fn try_read_byte() -> Option<u8> {
    poll();
    BYTES.lock().pop_front()
}
fn key_ascii(k: u8, s: bool) -> Option<u8> {
    Some(match k {
        1 => return None,
        2..=10 => {
            if s {
                b"!@#$%^&*("[(k - 2) as usize]
            } else {
                b"1234567890"[(k - 2) as usize]
            }
        }
        11 => {
            if s {
                b')'
            } else {
                b'0'
            }
        }
        12 => {
            if s {
                b'_'
            } else {
                b'-'
            }
        }
        13 => {
            if s {
                b'+'
            } else {
                b'='
            }
        }
        14 => 8,
        15 => b'\t',
        16..=25 => {
            let b = b"qwertyuiop"[(k - 16) as usize];
            if s {
                b.to_ascii_uppercase()
            } else {
                b
            }
        }
        26 => {
            if s {
                b'{'
            } else {
                b'['
            }
        }
        27 => {
            if s {
                b'}'
            } else {
                b']'
            }
        }
        28 => b'\n',
        30..=38 => {
            let b = b"asdfghjkl"[(k - 30) as usize];
            if s {
                b.to_ascii_uppercase()
            } else {
                b
            }
        }
        39 => {
            if s {
                b':'
            } else {
                b';'
            }
        }
        40 => {
            if s {
                b'"'
            } else {
                b'\''
            }
        }
        41 => {
            if s {
                b'~'
            } else {
                b'`'
            }
        }
        43 => {
            if s {
                b'|'
            } else {
                b'\\'
            }
        }
        44..=50 => {
            let b = b"zxcvbnm"[(k - 44) as usize];
            if s {
                b.to_ascii_uppercase()
            } else {
                b
            }
        }
        51 => {
            if s {
                b'<'
            } else {
                b','
            }
        }
        52 => {
            if s {
                b'>'
            } else {
                b'.'
            }
        }
        53 => {
            if s {
                b'?'
            } else {
                b'/'
            }
        }
        57 => b' ',
        _ => return None,
    })
}
