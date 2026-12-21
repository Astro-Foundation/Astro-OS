//! Modern PCI VirtIO network device with polled split RX/TX queues.
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{fence, Ordering};
use spin::Mutex;

use crate::drivers::{
    e1000::{Error, NetworkInfo},
    pci::{self, PciAddress},
};

const VIRTIO: u16 = 0x1af4;
const NET_MODERN: u16 = 0x1041;
const NET_TRANSITIONAL: u16 = 0x1000;
const PCI_CAP_VENDOR: u8 = 0x09;
const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_DEVICE: u8 = 4;
const STATUS_ACK: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_DRIVER_OK: u8 = 4;
const F_MAC: u64 = 1 << 5;
const F_STATUS: u64 = 1 << 16;
const F_VERSION_1: u64 = 1 << 32;
const QUEUE_SIZE: u16 = 16;
const PAGE: usize = 4096;
const HEADER: usize = 10;
const FRAME_MAX: usize = 1518;
const DESC_F_WRITE: u16 = 2;

#[derive(Clone, Copy, Default)]
struct Region {
    base: u64,
    offset: u32,
    length: u32,
}
#[derive(Clone, Copy, Default)]
struct Caps {
    common: Region,
    notify: Region,
    notify_mult: u32,
    device: Region,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Desc {
    address: u64,
    length: u32,
    flags: u16,
    next: u16,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UsedElem {
    id: u32,
    length: u32,
}

struct Dma {
    phys: u64,
    virt: *mut u8,
}
unsafe impl Send for Dma {}
fn dma(pages: usize) -> Option<Dma> {
    let phys = crate::pmm::alloc_contiguous(pages)?;
    let virt = crate::pmm::phys_to_virt(phys);
    unsafe { ptr::write_bytes(virt, 0, pages * PAGE) };
    Some(Dma { phys, virt })
}
fn align_up(value: usize, alignment: usize) -> usize {
    (value + alignment - 1) & !(alignment - 1)
}

struct Queue {
    dma: Dma,
    size: u16,
    avail: usize,
    used: usize,
    avail_index: u16,
    used_index: u16,
    notify: *mut u8,
    notify_offset: u16,
    notify_mult: u32,
}
unsafe impl Send for Queue {}

impl Queue {
    unsafe fn init(
        common: *mut u8,
        notify: *mut u8,
        mult: u32,
        notify_len: u32,
        queue: u16,
    ) -> Option<Self> {
        ptr::write_volatile(common.add(22).cast::<u16>(), queue);
        let max_size = ptr::read_volatile(common.add(24).cast::<u16>());
        if max_size < 2 {
            return None;
        }
        let size = max_size.min(QUEUE_SIZE);
        if !size.is_power_of_two() {
            return None;
        }
        let desc_bytes = size as usize * core::mem::size_of::<Desc>();
        let avail = align_up(desc_bytes, 2);
        let used = align_up(avail + 6 + size as usize * 2, 4096);
        let pages = align_up(used + 6 + size as usize * 8, PAGE) / PAGE;
        let dma = dma(pages)?;
        let notify_offset = ptr::read_volatile(common.add(30).cast::<u16>());
        if (notify_offset as u64)
            .checked_mul(mult as u64)?
            .checked_add(2)?
            > notify_len as u64
        {
            return None;
        }
        ptr::write_volatile(common.add(24).cast::<u16>(), size);
        ptr::write_volatile(common.add(32).cast::<u64>(), dma.phys);
        ptr::write_volatile(common.add(40).cast::<u64>(), dma.phys + avail as u64);
        ptr::write_volatile(common.add(48).cast::<u64>(), dma.phys + used as u64);
        fence(Ordering::SeqCst);
        ptr::write_volatile(common.add(28).cast::<u16>(), 1);
        if ptr::read_volatile(common.add(28).cast::<u16>()) != 1 {
            return None;
        }
        Some(Self {
            dma,
            size,
            avail,
            used,
            avail_index: 0,
            used_index: 0,
            notify,
            notify_offset,
            notify_mult: mult,
        })
    }
    fn desc(&self, id: usize) -> *mut Desc {
        unsafe { self.dma.virt.add(id * core::mem::size_of::<Desc>()).cast() }
    }
    unsafe fn add_available(&mut self, id: u16) {
        let slot = self.avail_index as usize % self.size as usize;
        ptr::write_volatile(
            self.dma.virt.add(self.avail + 4 + slot * 2).cast::<u16>(),
            id,
        );
        self.avail_index = self.avail_index.wrapping_add(1);
        fence(Ordering::Release);
        ptr::write_volatile(
            self.dma.virt.add(self.avail + 2).cast::<u16>(),
            self.avail_index,
        );
    }
    unsafe fn kick(&self, index: u16) {
        fence(Ordering::SeqCst);
        ptr::write_volatile(
            self.notify
                .add(self.notify_offset as usize * self.notify_mult as usize)
                .cast::<u16>(),
            index,
        );
    }
    unsafe fn used_len(&self) -> u16 {
        ptr::read_volatile(self.dma.virt.add(self.used + 2).cast::<u16>())
    }
    unsafe fn used_elem(&self, index: u16) -> UsedElem {
        ptr::read_volatile(
            self.dma
                .virt
                .add(
                    self.used
                        + 4
                        + (index as usize % self.size as usize) * core::mem::size_of::<UsedElem>(),
                )
                .cast(),
        )
    }
}

struct VirtioNet {
    device: *mut u8,
    rx: Queue,
    tx: Queue,
    rx_buffers: Vec<Dma>,
    tx_buffers: Vec<Dma>,
    mac: [u8; 6],
    has_status: bool,
    received: u64,
    transmitted: u64,
}
unsafe impl Send for VirtioNet {}
static DEVICE: Mutex<Option<VirtioNet>> = Mutex::new(None);

fn parse_caps(address: PciAddress) -> Option<Caps> {
    if pci::read32(address, 4) & (1 << 20) == 0 {
        return None;
    }
    let mut at = (pci::read32(address, 0x34) & 0xfc) as u8;
    let mut caps = Caps::default();
    let mut seen = 0;
    while at >= 0x40 && seen < 48 {
        seen += 1;
        let header = pci::read32(address, at);
        let next = (header >> 8) as u8;
        let len = (header >> 16) as u8;
        if header as u8 == PCI_CAP_VENDOR && len >= 16 {
            let kind = (header >> 24) as u8;
            let bar = pci::read32(address, at + 4) as u8;
            let offset = pci::read32(address, at + 8);
            let length = pci::read32(address, at + 12);
            if let Some(base) = pci::bar_memory_base(address, bar) {
                let region = Region {
                    base,
                    offset,
                    length,
                };
                match kind {
                    CAP_COMMON => caps.common = region,
                    CAP_DEVICE => caps.device = region,
                    CAP_NOTIFY if len >= 20 => {
                        caps.notify = region;
                        caps.notify_mult = pci::read32(address, at + 16);
                    }
                    _ => {}
                }
            }
        }
        if next == 0 {
            break;
        }
        at = next & 0xfc;
    }
    if caps.common.base == 0
        || caps.common.length < 56
        || caps.notify.base == 0
        || caps.device.base == 0
        || caps.device.length < 6
        || caps.notify_mult == 0
    {
        None
    } else {
        Some(caps)
    }
}

fn map(region: Region) -> Option<*mut u8> {
    if region.base == 0 || region.length == 0 {
        return None;
    }
    region.base.checked_add(region.offset as u64)?;
    Some(crate::vmm::map_mmio(
        region.base + region.offset as u64,
        region.length as u64,
    ))
}

unsafe fn initialize(address: PciAddress, caps: Caps) -> Option<VirtioNet> {
    pci::enable_device(address, false, true, true);
    let common = map(caps.common)?;
    let notify = map(caps.notify)?;
    let device = map(caps.device)?;
    ptr::write_volatile(common.add(20), 0);
    ptr::write_volatile(common.add(20), STATUS_ACK);
    ptr::write_volatile(common.add(20), STATUS_ACK | STATUS_DRIVER);
    ptr::write_volatile(common.cast::<u32>(), 0);
    let low = ptr::read_volatile(common.add(4).cast::<u32>()) as u64;
    ptr::write_volatile(common.cast::<u32>(), 1);
    let high = ptr::read_volatile(common.add(4).cast::<u32>()) as u64;
    let offered = low | high << 32;
    if offered & F_VERSION_1 == 0 || offered & F_MAC == 0 {
        return None;
    }
    let wanted = F_VERSION_1 | F_MAC | (offered & F_STATUS);
    ptr::write_volatile(common.add(8).cast::<u32>(), 0);
    ptr::write_volatile(common.add(12).cast::<u32>(), wanted as u32);
    ptr::write_volatile(common.add(8).cast::<u32>(), 1);
    ptr::write_volatile(common.add(12).cast::<u32>(), (wanted >> 32) as u32);
    fence(Ordering::SeqCst);
    ptr::write_volatile(
        common.add(20),
        STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    if ptr::read_volatile(common.add(20)) & STATUS_FEATURES_OK == 0 {
        return None;
    }

    let mut rx = Queue::init(common, notify, caps.notify_mult, caps.notify.length, 0)?;
    let tx = Queue::init(common, notify, caps.notify_mult, caps.notify.length, 1)?;
    let mut rx_buffers = Vec::new();
    let mut tx_buffers = Vec::new();
    for id in 0..rx.size {
        let buffer = dma(1)?;
        ptr::write_volatile(
            rx.desc(id as usize),
            Desc {
                address: buffer.phys,
                length: PAGE as u32,
                flags: DESC_F_WRITE,
                next: 0,
            },
        );
        rx_buffers.push(buffer);
        rx.add_available(id);
    }
    for _ in 0..tx.size {
        tx_buffers.push(dma(1)?);
    }
    let mac = [
        ptr::read_volatile(device),
        ptr::read_volatile(device.add(1)),
        ptr::read_volatile(device.add(2)),
        ptr::read_volatile(device.add(3)),
        ptr::read_volatile(device.add(4)),
        ptr::read_volatile(device.add(5)),
    ];
    if mac == [0; 6] || mac == [0xff; 6] {
        return None;
    }
    fence(Ordering::SeqCst);
    ptr::write_volatile(
        common.add(20),
        STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    // Queue addresses become visible only after DRIVER_OK; replenish RX now.
    rx.kick(0);
    Some(VirtioNet {
        device,
        rx,
        tx,
        rx_buffers,
        tx_buffers,
        mac,
        has_status: wanted & F_STATUS != 0,
        received: 0,
        transmitted: 0,
    })
}

pub fn present() -> bool {
    DEVICE.lock().is_some()
}

pub fn info() -> Result<NetworkInfo, Error> {
    let device = DEVICE.lock();
    let net = device.as_ref().ok_or(Error::NoDevice)?;
    let link =
        !net.has_status || unsafe { ptr::read_volatile(net.device.add(6).cast::<u16>()) & 1 != 0 };
    Ok(NetworkInfo {
        mac: net.mac,
        link_up: link as u8,
        _reserved: 0,
        received: net.received,
        transmitted: net.transmitted,
    })
}

pub fn transmit(frame: &[u8]) -> Result<(), Error> {
    if !(14..=FRAME_MAX).contains(&frame.len()) {
        return Err(Error::InvalidFrame);
    }
    let mut lock = DEVICE.lock();
    let net = lock.as_mut().ok_or(Error::NoDevice)?;
    if info_link(net) == false {
        return Err(Error::LinkDown);
    }
    let id = net.tx.avail_index as usize % net.tx.size as usize;
    let deadline = crate::clock::Deadline::after_ms(3000);
    while unsafe { net.tx.used_len() } != net.tx.used_index {
        if deadline.expired() {
            return Err(Error::TxBusy);
        }
        core::hint::spin_loop();
    }
    let buffer = &mut net.tx_buffers[id];
    unsafe {
        ptr::write_bytes(buffer.virt, 0, HEADER);
        ptr::copy_nonoverlapping(frame.as_ptr(), buffer.virt.add(HEADER), frame.len());
        ptr::write_volatile(
            net.tx.desc(id),
            Desc {
                address: buffer.phys,
                length: (HEADER + frame.len()) as u32,
                flags: 0,
                next: 0,
            },
        );
        net.tx.add_available(id as u16);
        net.tx.kick(1);
    }
    while unsafe { net.tx.used_len() } == net.tx.used_index {
        if deadline.expired() {
            return Err(Error::Timeout);
        }
        core::hint::spin_loop();
    }
    fence(Ordering::Acquire);
    let done = unsafe { net.tx.used_elem(net.tx.used_index) };
    net.tx.used_index = net.tx.used_index.wrapping_add(1);
    if done.id != id as u32 {
        return Err(Error::InvalidFrame);
    }
    net.transmitted += 1;
    Ok(())
}

fn info_link(net: &VirtioNet) -> bool {
    !net.has_status || unsafe { ptr::read_volatile(net.device.add(6).cast::<u16>()) & 1 != 0 }
}

pub fn receive(output: &mut [u8]) -> Result<Option<usize>, Error> {
    let mut lock = DEVICE.lock();
    let net = lock.as_mut().ok_or(Error::NoDevice)?;
    if unsafe { net.rx.used_len() } == net.rx.used_index {
        return Ok(None);
    }
    fence(Ordering::Acquire);
    let used = unsafe { net.rx.used_elem(net.rx.used_index) };
    net.rx.used_index = net.rx.used_index.wrapping_add(1);
    let id = used.id as usize;
    if id >= net.rx_buffers.len()
        || (used.length as usize) < HEADER
        || used.length as usize - HEADER > output.len()
        || used.length as usize - HEADER > FRAME_MAX
    {
        return Err(Error::InvalidFrame);
    }
    let length = used.length as usize - HEADER;
    unsafe {
        ptr::copy_nonoverlapping(
            net.rx_buffers[id].virt.add(HEADER),
            output.as_mut_ptr(),
            length,
        );
        net.rx.add_available(id as u16);
        net.rx.kick(0);
    }
    net.received += 1;
    Ok(Some(length))
}

pub fn init() {
    let mut devices = pci::find_all(VIRTIO, &[NET_MODERN]);
    devices.extend(pci::find_all(VIRTIO, &[NET_TRANSITIONAL]));
    if devices.is_empty() {
        crate::log_ok!("VirtIO Net", "Init", "No VirtIO network device found");
        return;
    }
    for dev in devices {
        let address = dev.address;
        let Some(caps) = parse_caps(address) else {
            crate::log_fail!(
                "VirtIO Net",
                "Init",
                "{:02x}:{:02x}.{} has incomplete PCI capabilities",
                address.bus,
                address.device,
                address.function
            );
            continue;
        };
        let Some(driver) = (unsafe { initialize(address, caps) }) else {
            crate::log_fail!(
                "VirtIO Net",
                "Init",
                "{:02x}:{:02x}.{} failed queue or feature initialization",
                address.bus,
                address.device,
                address.function
            );
            continue;
        };
        let mac = driver.mac;
        *DEVICE.lock() = Some(driver);
        crate::drivers::registry::claim(address, "virtio-net");
        crate::log_ok!(
            "VirtIO Net",
            "Init",
            "MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, split RX/TX queues active",
            mac[0],
            mac[1],
            mac[2],
            mac[3],
            mac[4],
            mac[5]
        );
        break;
    }
}
