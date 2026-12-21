//! RTL8139C+ compatible 10/100 PCI Ethernet driver (polled RX/TX).
use crate::drivers::{
    e1000::{Error, NetworkInfo},
    pci::{self, PciAddress},
};
use alloc::vec::Vec;
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;
const VENDOR: u16 = 0x10ec;
const DEVICE: u16 = 0x8139;
const RX_BYTES: usize = 8192 + 16 + 1536;
const MAX_FRAME: usize = 1518;
struct Dma {
    phys: u64,
    virt: *mut u8,
    _pages: usize,
}
unsafe impl Send for Dma {}
struct Nic {
    io: u16,
    mac: [u8; 6],
    rx: Dma,
    tx: Vec<Dma>,
    next: usize,
    tx_next: usize,
    received: u64,
    transmitted: u64,
}
unsafe impl Send for Nic {}
static NIC: Mutex<Option<Nic>> = Mutex::new(None);
fn dma(pages: usize) -> Option<Dma> {
    let p = crate::pmm::alloc_contiguous(pages)?;
    if p > u32::MAX as u64 {
        crate::pmm::free_frames(p, pages);
        return None;
    }
    let v = crate::pmm::phys_to_virt(p);
    unsafe { ptr::write_bytes(v, 0, pages * 4096) }
    Some(Dma {
        phys: p,
        virt: v,
        _pages: pages,
    })
}
unsafe fn outb(p: u16, v: u8) {
    core::arch::asm!("out dx, al",in("dx")p,in("al")v,options(nomem,nostack,preserves_flags))
}
unsafe fn outw(p: u16, v: u16) {
    core::arch::asm!("out dx, ax",in("dx")p,in("ax")v,options(nomem,nostack,preserves_flags))
}
unsafe fn outl(p: u16, v: u32) {
    core::arch::asm!("out dx, eax",in("dx")p,in("eax")v,options(nomem,nostack,preserves_flags))
}
unsafe fn inb(p: u16) -> u8 {
    let v: u8;
    core::arch::asm!("in al, dx",in("dx")p,out("al")v,options(nomem,nostack,preserves_flags));
    v
}
unsafe fn inl(p: u16) -> u32 {
    let v: u32;
    core::arch::asm!("in eax, dx", in("dx") p, out("eax") v, options(nomem, nostack, preserves_flags));
    v
}
fn find() -> Option<(PciAddress, u16)> {
    pci::find(VENDOR, DEVICE).and_then(|d| {
        let b = pci::read32(d.address, 0x10);
        if b & 1 == 0 {
            None
        } else {
            Some((d.address, (b as u16) & !3))
        }
    })
}
pub fn present() -> bool {
    NIC.lock().is_some()
}
pub fn init() {
    let Some((a, io)) = find() else {
        crate::log_ok!("RTL8139", "Init", "No RTL8139 NIC found");
        return;
    };
    pci::enable_device(a, true, false, true);
    let Some(rx) = dma((RX_BYTES + 4095) / 4096) else {
        crate::log_fail!("RTL8139", "Init", "RX DMA allocation failed");
        return;
    };
    let mut tx = Vec::new();
    for _ in 0..4 {
        let Some(b) = dma(1) else {
            crate::log_fail!("RTL8139", "Init", "TX DMA allocation failed");
            return;
        };
        tx.push(b)
    }
    unsafe {
        outb(io + 0x52, 0);
        outb(io + 0x37, 0x10);
        for _ in 0..100_000 {
            if inb(io + 0x37) & 0x10 == 0 {
                break;
            }
        }
        let mac = [
            inb(io),
            inb(io + 1),
            inb(io + 2),
            inb(io + 3),
            inb(io + 4),
            inb(io + 5),
        ];
        if mac == [0; 6] {
            crate::log_fail!("RTL8139", "Init", "Invalid hardware MAC");
            return;
        }
        outl(io + 0x30, rx.phys as u32);
        outl(io + 0x44, 0x0000_8f0f);
        outl(io + 0x40, 0x0300_0000);
        outb(io + 0x37, 0x0c);
        *NIC.lock() = Some(Nic {
            io,
            mac,
            rx,
            tx,
            next: 0,
            tx_next: 0,
            received: 0,
            transmitted: 0,
        });
        crate::drivers::registry::claim(a, "rtl8139");
        crate::log_ok!("RTL8139","Init","Realtek RTL8139 10/100 NIC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, polling RX/TX ready",mac[0],mac[1],mac[2],mac[3],mac[4],mac[5]);
    }
}
pub fn info() -> Result<NetworkInfo, Error> {
    let n = NIC.lock();
    let n = n.as_ref().ok_or(Error::NoDevice)?;
    Ok(NetworkInfo {
        mac: n.mac,
        link_up: 1,
        _reserved: 0,
        received: n.received,
        transmitted: n.transmitted,
    })
}
pub fn transmit(frame: &[u8]) -> Result<(), Error> {
    if !(14..=MAX_FRAME).contains(&frame.len()) {
        return Err(Error::InvalidFrame);
    }
    let mut g = NIC.lock();
    let n = g.as_mut().ok_or(Error::NoDevice)?;
    let id = n.tx_next % 4;
    let deadline = crate::clock::Deadline::after_ms(3000);
    while unsafe { inl(n.io + 0x10 + id as u16 * 4) & 0x0000_2000 == 0 } {
        if deadline.expired() {
            return Err(Error::TxBusy);
        }
        core::hint::spin_loop()
    }
    unsafe {
        ptr::copy_nonoverlapping(frame.as_ptr(), n.tx[id].virt, frame.len());
        fence(Ordering::Release);
        outl(n.io + 0x20 + id as u16 * 4, n.tx[id].phys as u32);
        outl(n.io + 0x10 + id as u16 * 4, frame.len() as u32)
    }
    n.tx_next = (id + 1) % 4;
    n.transmitted += 1;
    Ok(())
}
pub fn receive(out: &mut [u8]) -> Result<Option<usize>, Error> {
    let mut g = NIC.lock();
    let n = g.as_mut().ok_or(Error::NoDevice)?;
    if unsafe { inb(n.io + 0x37) & 1 != 0 } {
        return Ok(None);
    }
    fence(Ordering::Acquire);
    let offset = n.next;
    let status = unsafe { ptr::read_unaligned(n.rx.virt.add(offset).cast::<u16>()) };
    let raw = unsafe { ptr::read_unaligned(n.rx.virt.add(offset + 2).cast::<u16>()) } as usize;
    if status & 1 == 0 || raw < 4 || raw > MAX_FRAME + 4 {
        return Err(Error::InvalidFrame);
    }
    let len = raw - 4;
    if len > out.len() {
        return Err(Error::InvalidFrame);
    }
    for (i, b) in out[..len].iter_mut().enumerate() {
        *b = unsafe { ptr::read_volatile(n.rx.virt.add((offset + 4 + i) % 8192)) }
    }
    n.next = (offset + 4 + raw + 3) & !3;
    n.next %= 8192;
    unsafe {
        outw(n.io + 0x3a, (n.next as u16).wrapping_sub(16));
        outw(n.io + 0x3e, 0x0005)
    }
    n.received += 1;
    Ok(Some(len))
}
