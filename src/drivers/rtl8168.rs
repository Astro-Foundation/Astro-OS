//! Realtek RTL8111/8168/8101 PCIe Ethernet, the NIC on many desktop boards and
//! laptops, and the 2.5 GbE RTL8125 (polled RX/TX). The 8125 moves the
//! interrupt and TX doorbell registers.
use crate::drivers::e1000::{Error, NetworkInfo};
use crate::drivers::pci::{self, PciDevice};
use crate::drivers::registry::{Driver, PciMatch, ProbeError};
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;

const COUNT: usize = 32;
const BUF: usize = 2048;
const MAX_FRAME: usize = 1518;
const OWN: u32 = 1 << 31;
const EOR: u32 = 1 << 30;
const FIRST: u32 = 1 << 29;
const LAST: u32 = 1 << 28;
const RX_ERROR: u32 = 1 << 21;

#[repr(C)]
struct Desc {
    opts1: u32,
    opts2: u32,
    addr: u64,
}

struct Nic {
    regs: *mut u8,
    mac: [u8; 6],
    is_8125: bool,
    rx: *mut Desc,
    tx: *mut Desc,
    rx_buf: [u64; COUNT],
    tx_buf: [u64; COUNT],
    rx_next: usize,
    tx_next: usize,
    received: u64,
    transmitted: u64,
}
unsafe impl Send for Nic {}
static NIC: Mutex<Option<Nic>> = Mutex::new(None);

unsafe fn r8(b: *mut u8, o: usize) -> u8 {
    ptr::read_volatile(b.add(o))
}
unsafe fn r32(b: *mut u8, o: usize) -> u32 {
    ptr::read_volatile(b.add(o).cast::<u32>())
}
unsafe fn w8(b: *mut u8, o: usize, v: u8) {
    ptr::write_volatile(b.add(o), v)
}
unsafe fn w16(b: *mut u8, o: usize, v: u16) {
    ptr::write_volatile(b.add(o).cast::<u16>(), v)
}
unsafe fn w32(b: *mut u8, o: usize, v: u32) {
    ptr::write_volatile(b.add(o).cast::<u32>(), v)
}

fn page() -> Result<u64, &'static str> {
    crate::pmm::alloc_frame_zeroed().ok_or("out of DMA memory")
}

unsafe fn give_rx(rx: *mut Desc, i: usize, phys: u64) {
    let end = if i == COUNT - 1 { EOR } else { 0 };
    ptr::write_volatile(ptr::addr_of_mut!((*rx.add(i)).opts2), 0);
    ptr::write_volatile(ptr::addr_of_mut!((*rx.add(i)).addr), phys);
    fence(Ordering::Release);
    ptr::write_volatile(ptr::addr_of_mut!((*rx.add(i)).opts1), OWN | end | BUF as u32);
}

unsafe fn bring_up(dev: &PciDevice) -> Result<Nic, &'static str> {
    // PCIe parts expose registers in BAR2; BAR1 is used by older variants.
    let base = pci::bar_memory_base(dev.address, 2)
        .filter(|&b| b != 0)
        .or_else(|| pci::bar_memory_base(dev.address, 1).filter(|&b| b != 0))
        .ok_or("no memory BAR")?;
    pci::enable_device(dev.address, false, true, true);
    let regs = crate::vmm::map_mmio(base, 256);

    let is_8125 = dev.device_id == 0x8125;
    // Interrupts off.
    if is_8125 {
        w32(regs, 0x38, 0);
    } else {
        w16(regs, 0x3c, 0);
    }
    w8(regs, 0x37, 0x10); // reset
    if !crate::clock::spin_until(100, || r8(regs, 0x37) & 0x10 == 0) {
        return Err("reset timed out");
    }
    let mut mac = [0u8; 6];
    for (i, byte) in mac.iter_mut().enumerate() {
        *byte = r8(regs, i);
    }
    if mac == [0; 6] || mac == [0xff; 6] {
        return Err("invalid MAC address");
    }

    // One page per ring, two 2 KiB buffers per page.
    let rx_phys = page()?;
    let tx_phys = page()?;
    let rx = crate::pmm::phys_to_virt(rx_phys).cast::<Desc>();
    let tx = crate::pmm::phys_to_virt(tx_phys).cast::<Desc>();
    let mut rx_buf = [0u64; COUNT];
    let mut tx_buf = [0u64; COUNT];
    for i in (0..COUNT).step_by(2) {
        let (a, b) = (page()?, page()?);
        rx_buf[i] = a;
        rx_buf[i + 1] = a + BUF as u64;
        tx_buf[i] = b;
        tx_buf[i + 1] = b + BUF as u64;
    }
    for (i, &phys) in rx_buf.iter().enumerate() {
        give_rx(rx, i, phys);
    }

    w8(regs, 0x50, 0xc0); // unlock config registers
    w16(regs, 0xda, 1536); // largest RX packet
    w8(regs, 0xec, 0x3b); // largest TX packet
    w32(regs, 0x24, (tx_phys >> 32) as u32);
    w32(regs, 0x20, tx_phys as u32);
    w32(regs, 0xe8, (rx_phys >> 32) as u32);
    w32(regs, 0xe4, rx_phys as u32);
    // 8168G and later hold back received frames until this gate is opened.
    if (r32(regs, 0x40) >> 20) & 0x7cf >= 0x4c0 {
        w32(regs, 0xf0, r32(regs, 0xf0) & !(1 << 19));
    }
    w8(regs, 0x37, 0x0c); // RX and TX enable
    w32(regs, 0x40, 0x0300_0700);
    // Accept unicast to us, multicast and broadcast.
    w32(regs, 0x44, if is_8125 { 0x4000_070e } else { 0x0000_e70e });
    w32(regs, 0x08, 0xffff_ffff);
    w32(regs, 0x0c, 0xffff_ffff);
    w8(regs, 0x50, 0);
    // Clear pending interrupt status.
    if is_8125 {
        w32(regs, 0x3c, 0xffff_ffff);
    } else {
        w16(regs, 0x3e, 0xffff);
    }

    Ok(Nic {
        regs,
        mac,
        is_8125,
        rx,
        tx,
        rx_buf,
        tx_buf,
        rx_next: 0,
        tx_next: 0,
        received: 0,
        transmitted: 0,
    })
}

fn link_up(nic: &Nic) -> bool {
    unsafe { r8(nic.regs, 0x6c) & 2 != 0 }
}

pub struct Rtl8168;
pub static DRIVER: Rtl8168 = Rtl8168;
static IDS: [PciMatch; 4] = [
    PciMatch::id(0x10ec, 0x8125),
    PciMatch::id(0x10ec, 0x8168),
    PciMatch::id(0x10ec, 0x8161),
    PciMatch::id(0x10ec, 0x8136),
];

impl Driver for Rtl8168 {
    fn name(&self) -> &'static str {
        "rtl8168"
    }
    fn pci_ids(&self) -> &'static [PciMatch] {
        &IDS
    }
    fn probe(&self, dev: &PciDevice) -> Result<(), ProbeError> {
        let mut slot = NIC.lock();
        if slot.is_some() {
            return Err(ProbeError::NotSupported);
        }
        let nic = unsafe { bring_up(dev) }.map_err(ProbeError::Failed)?;
        // Autonegotiation can take a few seconds; DHCP runs soon after this.
        let up = crate::clock::spin_until(4000, || link_up(&nic));
        let m = nic.mac;
        crate::log_ok!("RTL8168", "Init", "MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, link {}",
            m[0], m[1], m[2], m[3], m[4], m[5], if up { "up" } else { "down" });
        *slot = Some(nic);
        Ok(())
    }
}

pub fn present() -> bool {
    NIC.lock().is_some()
}

pub fn info() -> Result<NetworkInfo, Error> {
    let guard = NIC.lock();
    let n = guard.as_ref().ok_or(Error::NoDevice)?;
    Ok(NetworkInfo {
        mac: n.mac,
        link_up: link_up(n) as u8,
        _reserved: 0,
        received: n.received,
        transmitted: n.transmitted,
    })
}

pub fn transmit(frame: &[u8]) -> Result<(), Error> {
    if !(14..=MAX_FRAME).contains(&frame.len()) {
        return Err(Error::InvalidFrame);
    }
    let mut guard = NIC.lock();
    let n = guard.as_mut().ok_or(Error::NoDevice)?;
    if !link_up(n) {
        return Err(Error::LinkDown);
    }
    let i = n.tx_next;
    unsafe {
        let d = n.tx.add(i);
        if ptr::read_volatile(ptr::addr_of!((*d).opts1)) & OWN != 0 {
            return Err(Error::TxBusy);
        }
        let buf = crate::pmm::phys_to_virt(n.tx_buf[i]);
        let len = frame.len().max(60);
        ptr::write_bytes(buf, 0, len);
        ptr::copy_nonoverlapping(frame.as_ptr(), buf, frame.len());
        ptr::write_volatile(ptr::addr_of_mut!((*d).opts2), 0);
        ptr::write_volatile(ptr::addr_of_mut!((*d).addr), n.tx_buf[i]);
        fence(Ordering::Release);
        let end = if i == COUNT - 1 { EOR } else { 0 };
        ptr::write_volatile(ptr::addr_of_mut!((*d).opts1), OWN | end | FIRST | LAST | len as u32);
        fence(Ordering::SeqCst);
        // Tell the chip there is a frame to send.
        if n.is_8125 {
            w16(n.regs, 0x90, 1);
        } else {
            w8(n.regs, 0x38, 0x40);
        }
    }
    n.tx_next = (i + 1) % COUNT;
    n.transmitted += 1;
    Ok(())
}

pub fn receive(out: &mut [u8]) -> Result<Option<usize>, Error> {
    let mut guard = NIC.lock();
    let n = guard.as_mut().ok_or(Error::NoDevice)?;
    let i = n.rx_next;
    let status = unsafe { ptr::read_volatile(ptr::addr_of!((*n.rx.add(i)).opts1)) };
    if status & OWN != 0 {
        return Ok(None);
    }
    fence(Ordering::Acquire);
    let length = ((status & 0x3fff) as usize).saturating_sub(4); // drop the CRC
    let good = status & RX_ERROR == 0
        && status & (FIRST | LAST) == FIRST | LAST
        && length <= MAX_FRAME
        && length <= out.len();
    unsafe {
        if good {
            ptr::copy_nonoverlapping(crate::pmm::phys_to_virt(n.rx_buf[i]), out.as_mut_ptr(), length);
        }
        give_rx(n.rx, i, n.rx_buf[i]);
    }
    n.rx_next = (i + 1) % COUNT;
    if !good {
        return Err(Error::InvalidFrame);
    }
    n.received += 1;
    Ok(Some(length))
}
