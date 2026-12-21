//! Modern VirtIO serial console: port 0, polled RX/TX and control handshake.
use crate::drivers::pci::{self, PciAddress};
use alloc::collections::VecDeque;
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;
const V: u16 = 0x1af4;
const IDS: &[u16] = &[0x1043, 0x1003];
const PAGE: usize = 4096;
const N: u16 = 8;
const WRITE: u16 = 2;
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
struct Used {
    id: u32,
    len: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Msg {
    id: u32,
    event: u16,
    value: u16,
}
struct Mem {
    phys: u64,
    virt: *mut u8,
}
unsafe impl Send for Mem {}
struct Q {
    mem: Mem,
    buf: Mem,
    notify: *mut u8,
    off: u16,
    mult: u32,
    index: u16,
    avail: u16,
    used: u16,
    ao: usize,
    uo: usize,
}
unsafe impl Send for Q {}
impl Q {
    unsafe fn new(cm: *mut u8, no: *mut u8, mult: u32, nlen: u32, index: u16) -> Option<Self> {
        ptr::write_volatile(cm.add(22).cast::<u16>(), index);
        let max = ptr::read_volatile(cm.add(24).cast::<u16>());
        if max < N {
            return None;
        }
        let size = N;
        let ao = size as usize * 16;
        let uo = align(ao + 6 + size as usize * 2, PAGE);
        let mem = dma(2)?;
        let buf = dma(1)?;
        let off = ptr::read_volatile(cm.add(30).cast::<u16>());
        if (off as u64).checked_mul(mult as u64)?.checked_add(2)? > nlen as u64 {
            return None;
        }
        ptr::write_volatile(cm.add(24).cast::<u16>(), size);
        ptr::write_volatile(cm.add(32).cast::<u64>(), mem.phys);
        ptr::write_volatile(cm.add(40).cast::<u64>(), mem.phys + ao as u64);
        ptr::write_volatile(cm.add(48).cast::<u64>(), mem.phys + uo as u64);
        fence(Ordering::SeqCst);
        ptr::write_volatile(cm.add(28).cast::<u16>(), 1);
        if ptr::read_volatile(cm.add(28).cast::<u16>()) != 1 {
            return None;
        }
        Some(Self {
            mem,
            buf,
            notify: no,
            off,
            mult,
            index,
            avail: 0,
            used: 0,
            ao,
            uo,
        })
    }
    unsafe fn post(&mut self, id: u16, len: u32, device_writes: bool) {
        ptr::write_volatile(
            self.mem.virt.add(id as usize * 16).cast::<D>(),
            D {
                addr: self.buf.phys + (id as u64) * 512,
                len,
                flags: if device_writes { WRITE } else { 0 },
                next: 0,
            },
        );
        let slot = self.avail as usize % N as usize;
        ptr::write_volatile(self.mem.virt.add(self.ao + 4 + slot * 2).cast::<u16>(), id);
        self.avail = self.avail.wrapping_add(1);
        fence(Ordering::Release);
        ptr::write_volatile(self.mem.virt.add(self.ao + 2).cast::<u16>(), self.avail)
    }
    unsafe fn kick(&self) {
        fence(Ordering::SeqCst);
        ptr::write_volatile(
            self.notify
                .add(self.off as usize * self.mult as usize)
                .cast::<u16>(),
            self.index,
        )
    }
    unsafe fn pop(&mut self) -> Option<Used> {
        if ptr::read_volatile(self.mem.virt.add(self.uo + 2).cast::<u16>()) == self.used {
            return None;
        }
        fence(Ordering::Acquire);
        let e = ptr::read_volatile(
            self.mem
                .virt
                .add(self.uo + 4 + (self.used as usize % N as usize) * 8)
                .cast::<Used>(),
        );
        self.used = self.used.wrapping_add(1);
        Some(e)
    }
}
struct Dev {
    rx: Q,
    tx: Q,
    crx: Q,
    ctx: Q,
    bytes: VecDeque<u8>,
    port_open: bool,
    tx_busy: bool,
}
unsafe impl Send for Dev {}
static DEV: Mutex<Option<Dev>> = Mutex::new(None);
fn align(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}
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
        let n = (h >> 8) as u8;
        let len = (h >> 16) as u8;
        if h as u8 == 9 && len >= 16 {
            let k = (h >> 24) as u8;
            let r = R {
                base: pci::bar_memory_base(a, pci::read32(a, p + 4) as u8)?,
                off: pci::read32(a, p + 8),
                len: pci::read32(a, p + 12),
            };
            if k == 1 {
                c.common = r
            } else if k == 2 && len >= 20 {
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
unsafe fn send(q: &mut Q, msg: Msg) -> bool {
    ptr::write_volatile(q.buf.virt.cast::<Msg>(), msg);
    q.post(0, 8, false);
    q.kick();
    let deadline = crate::clock::Deadline::after_ms(100);
    while q.pop().is_none() {
        if deadline.expired() {
            return false;
        }
        core::hint::spin_loop()
    }
    true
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
    ptr::write_volatile(cm.add(20), 11);
    if ptr::read_volatile(cm.add(20)) & 8 == 0 {
        return None;
    }
    let mut rx = Q::new(cm, no, c.mult, c.notify.len, 0)?;
    let tx = Q::new(cm, no, c.mult, c.notify.len, 1)?;
    let mut crx = Q::new(cm, no, c.mult, c.notify.len, 2)?;
    let ctx = Q::new(cm, no, c.mult, c.notify.len, 3)?;
    for id in 0..N {
        rx.post(id, 512, true);
        crx.post(id, 8, true)
    }
    rx.kick();
    crx.kick();
    fence(Ordering::SeqCst);
    ptr::write_volatile(cm.add(20), 15);
    let mut d = Dev {
        rx,
        tx,
        crx,
        ctx,
        bytes: VecDeque::new(),
        port_open: false,
        tx_busy: false,
    };
    if !send(
        &mut d.ctx,
        Msg {
            id: 0,
            event: 0,
            value: 1,
        },
    ) {
        return None;
    }
    let deadline = crate::clock::Deadline::after_ms(250);
    let mut port = false;
    while !deadline.expired() {
        if let Some(e) = d.crx.pop() {
            if e.id < N as u32 {
                let m = ptr::read_volatile(d.crx.buf.virt.add(e.id as usize * 512).cast::<Msg>());
                if m.event == 1 && m.id == 0 {
                    port = true;
                    d.crx.post(e.id as u16, 8, true);
                    d.crx.kick();
                    break;
                }
                d.crx.post(e.id as u16, 8, true);
                d.crx.kick()
            }
        }
        core::hint::spin_loop()
    }
    if port {
        let _ = send(
            &mut d.ctx,
            Msg {
                id: 0,
                event: 3,
                value: 1,
            },
        );
        let open_deadline = crate::clock::Deadline::after_ms(100);
        while !open_deadline.expired() {
            if let Some(e) = unsafe { d.crx.pop() } {
                if e.id < N as u32 {
                    let m = unsafe {
                        ptr::read_volatile(d.crx.buf.virt.add(e.id as usize * 512).cast::<Msg>())
                    };
                    if m.id == 0 && m.event == 6 {
                        d.port_open = m.value != 0;
                    }
                    unsafe {
                        d.crx.post(e.id as u16, 8, true);
                        d.crx.kick();
                    }
                }
            }
            if d.port_open {
                break;
            }
            core::hint::spin_loop();
        }
    }
    Some(d)
}
pub fn init() {
    for d in pci::find_all(V, IDS) {
        if let Some(c) = caps(d.address) {
            if let Some(dev) = unsafe { setup(d.address, c) } {
                *DEV.lock() = Some(dev);
                crate::drivers::registry::claim(d.address, "virtio-console");
                crate::log_ok!(
                    "VirtIO Console",
                    "Init",
                    "modern port 0 RX/TX and control queues active"
                );
                return;
            }
        }
    }
    crate::log_ok!("VirtIO Console", "Init", "No VirtIO serial device found")
}
pub fn try_read_byte() -> Option<u8> {
    let mut g = DEV.lock();
    let d = g.as_mut()?;
    if d.bytes.is_empty() {
        while let Some(e) = unsafe { d.rx.pop() } {
            if e.id < N as u32 {
                let n = (e.len as usize).min(512);
                for b in unsafe {
                    core::slice::from_raw_parts(d.rx.buf.virt.add(e.id as usize * 512), n)
                } {
                    d.bytes.push_back(*b)
                }
                unsafe {
                    d.rx.post(e.id as u16, 512, true);
                    d.rx.kick()
                }
            }
            if !d.bytes.is_empty() {
                break;
            }
        }
    }
    d.bytes.pop_front()
}
/// Submit one byte without waiting. The serial logger uses this as a mirror
/// while retaining its normal UART output path.
pub fn try_write_byte(b: u8) -> bool {
    let mut g = DEV.lock();
    let Some(d) = g.as_mut() else { return false };
    if !d.port_open {
        return false;
    }
    if d.tx_busy {
        if unsafe { d.tx.pop() }.is_none() {
            return false;
        }
        d.tx_busy = false;
    }
    unsafe {
        ptr::write_volatile(d.tx.buf.virt, b);
        d.tx.post(0, 1, false);
        d.tx.kick();
    }
    d.tx_busy = true;
    true
}
pub fn write_byte(b: u8) -> bool {
    let mut g = DEV.lock();
    let Some(d) = g.as_mut() else { return false };
    if !d.port_open {
        return false;
    }
    if d.tx_busy {
        let deadline = crate::clock::Deadline::after_ms(100);
        while unsafe { d.tx.pop() }.is_none() {
            if deadline.expired() {
                return false;
            }
            core::hint::spin_loop();
        }
        d.tx_busy = false;
    }
    unsafe {
        ptr::write_volatile(d.tx.buf.virt, b);
        d.tx.post(0, 1, false);
        d.tx.kick();
    }
    d.tx_busy = true;
    let deadline = crate::clock::Deadline::after_ms(100);
    while unsafe { d.tx.pop() }.is_none() {
        if deadline.expired() {
            return false;
        }
        core::hint::spin_loop()
    }
    d.tx_busy = false;
    true
}
