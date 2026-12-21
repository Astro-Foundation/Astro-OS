#![allow(dead_code)]

//! VirtIO block device (modern PCI transport, split virtqueue, polled).

use alloc::boxed::Box;
use core::ptr;
use core::sync::atomic::{fence, Ordering};
use spin::Mutex;

use crate::block::{BlockDevice, BlockError};
use crate::drivers::pci::{self, PciAddress};
use crate::fat32::SECTOR_SIZE;
use crate::{log_fail, log_ok};

const VENDOR_VIRTIO: u16 = 0x1af4;
const DEVICE_BLK_MODERN: u16 = 0x1042;
const DEVICE_BLK_TRANSITIONAL: u16 = 0x1001;

const PCI_CAP_VENDOR: u8 = 0x09;
const CAP_COMMON: u8 = 1;
const CAP_NOTIFY: u8 = 2;
const CAP_DEVICE: u8 = 4;

const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_FAILED: u8 = 128;

// Feature bits (device feature word 0 unless noted).
const F_RO: u64 = 1 << 5;
const F_FLUSH: u64 = 1 << 9;
const F_VERSION_1: u64 = 1 << 32;

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const S_OK: u8 = 0;

const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;

const PAGE_SIZE: usize = 4096;
const QUEUE_SIZE: u16 = 16;
const TIMEOUT_MS: u64 = 3000;

// Layout of the per-device request page.
const HEADER_OFFSET: usize = 0;
const STATUS_OFFSET: usize = 16;
const DATA_OFFSET: usize = 512;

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
    notify_multiplier: u32,
    device: Region,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Descriptor {
    address: u64,
    length: u32,
    flags: u16,
    next: u16,
}

struct Dma {
    physical: u64,
    virt: *mut u8,
}

fn allocate_dma(pages: usize) -> Option<Dma> {
    let physical = crate::pmm::alloc_contiguous(pages)?;
    let virt = crate::pmm::phys_to_virt(physical);
    unsafe { ptr::write_bytes(virt, 0, pages * PAGE_SIZE) };
    Some(Dma { physical, virt })
}

fn align_up(value: usize, alignment: usize) -> usize {
    (value + alignment - 1) & !(alignment - 1)
}

struct Inner {
    common: *mut u8,
    notify: *mut u8,
    notify_multiplier: u32,
    notify_offset: u16,
    queue: Dma,
    queue_size: u16,
    avail_offset: usize,
    used_offset: usize,
    avail_index: u16,
    used_index: u16,
    request: Dma,
}

unsafe impl Send for Inner {}

pub struct VirtioBlk {
    inner: Mutex<Inner>,
    capacity: u64,
    read_only: bool,
    has_flush: bool,
}

unsafe impl Send for VirtioBlk {}
unsafe impl Sync for VirtioBlk {}

fn parse_caps(address: PciAddress) -> Option<Caps> {
    // Status bit 4: capabilities list present.
    if pci::read32(address, 0x04) & (1 << 20) == 0 {
        return None;
    }
    let mut pointer = (pci::read32(address, 0x34) & 0xfc) as u8;
    let mut caps = Caps::default();
    let mut visited = 0;
    while pointer >= 0x40 && visited < 48 {
        visited += 1;
        let header = pci::read32(address, pointer);
        let id = header as u8;
        let next = (header >> 8) as u8;
        let length = (header >> 16) as u8;
        if id == PCI_CAP_VENDOR && length >= 16 {
            let cap_type = (header >> 24) as u8;
            let bar = pci::read32(address, pointer + 4) as u8;
            let offset = pci::read32(address, pointer + 8);
            let region_length = pci::read32(address, pointer + 12);
            if let Some(base) = pci::bar_memory_base(address, bar) {
                let region = Region {
                    base,
                    offset,
                    length: region_length,
                };
                match cap_type {
                    CAP_COMMON => caps.common = region,
                    CAP_DEVICE => caps.device = region,
                    CAP_NOTIFY if length >= 20 => {
                        caps.notify = region;
                        caps.notify_multiplier = pci::read32(address, pointer + 16);
                    }
                    _ => {}
                }
            }
        }
        if next == 0 {
            break;
        }
        pointer = next & 0xfc;
    }
    if caps.common.base == 0
        || caps.common.length < 56
        || caps.notify.base == 0
        || caps.notify_multiplier == 0
        || caps.device.base == 0
        || caps.device.length < 8
    {
        None
    } else {
        Some(caps)
    }
}

fn map_region(region: Region) -> Option<*mut u8> {
    region.offset.checked_add(region.length)?;
    if region.base == 0 || region.length == 0 {
        return None;
    }
    Some(crate::vmm::map_mmio(
        region.base.checked_add(region.offset as u64)?,
        region.length as u64,
    ))
}

impl Inner {
    unsafe fn set_status(&self, value: u8) {
        ptr::write_volatile(self.common.add(20), value);
    }

    unsafe fn status(&self) -> u8 {
        ptr::read_volatile(self.common.add(20))
    }

    fn descriptor(&self, index: usize) -> *mut Descriptor {
        unsafe {
            self.queue
                .virt
                .add(index * core::mem::size_of::<Descriptor>())
                .cast()
        }
    }

    /// Sends one request and waits for completion. `data` is the sector
    /// buffer for reads/writes (`None` for flush).
    fn transfer(
        &mut self,
        kind: u32,
        sector: u64,
        write_data: Option<&[u8; SECTOR_SIZE]>,
        read_data: Option<&mut [u8; SECTOR_SIZE]>,
    ) -> Result<(), BlockError> {
        let has_data = write_data.is_some() || read_data.is_some();
        unsafe {
            let page = self.request.virt;
            ptr::write_bytes(page, 0, DATA_OFFSET);
            ptr::write_unaligned(page.add(HEADER_OFFSET).cast::<u32>(), kind.to_le());
            ptr::write_unaligned(page.add(HEADER_OFFSET + 8).cast::<u64>(), sector.to_le());
            // Poison the status so a device that never writes it is caught.
            ptr::write_volatile(page.add(STATUS_OFFSET), 0xff);
            if let Some(data) = write_data {
                ptr::copy_nonoverlapping(data.as_ptr(), page.add(DATA_OFFSET), SECTOR_SIZE);
            }

            let base = self.request.physical;
            ptr::write_volatile(
                self.descriptor(0),
                Descriptor {
                    address: base + HEADER_OFFSET as u64,
                    length: 16,
                    flags: DESC_NEXT,
                    next: 1,
                },
            );
            let status_index;
            if has_data {
                ptr::write_volatile(
                    self.descriptor(1),
                    Descriptor {
                        address: base + DATA_OFFSET as u64,
                        length: SECTOR_SIZE as u32,
                        flags: DESC_NEXT | if read_data.is_some() { DESC_WRITE } else { 0 },
                        next: 2,
                    },
                );
                status_index = 2;
            } else {
                // Flush: header -> status (descriptor 0 already chains to 1).
                status_index = 1;
            }
            ptr::write_volatile(
                self.descriptor(status_index),
                Descriptor {
                    address: base + STATUS_OFFSET as u64,
                    length: 1,
                    flags: DESC_WRITE,
                    next: 0,
                },
            );

            let avail = self.queue.virt.add(self.avail_offset);
            let slot = self.avail_index as usize % self.queue_size as usize;
            ptr::write_volatile(avail.add(4 + slot * 2).cast::<u16>(), 0);
            self.avail_index = self.avail_index.wrapping_add(1);
            fence(Ordering::Release);
            ptr::write_volatile(avail.add(2).cast::<u16>(), self.avail_index);
            fence(Ordering::SeqCst);

            let notify = self
                .notify
                .add(self.notify_offset as usize * self.notify_multiplier as usize);
            ptr::write_volatile(notify.cast::<u16>(), 0);

            let used = self.queue.virt.add(self.used_offset);
            let deadline = crate::clock::Deadline::after_ms(TIMEOUT_MS);
            while ptr::read_volatile(used.add(2).cast::<u16>()) == self.used_index {
                if deadline.expired() {
                    log_fail!("VirtIO Blk", "IO", "Request timed out (type {}, sector {})", kind, sector);
                    return Err(BlockError::BadBuffer);
                }
                core::hint::spin_loop();
            }
            fence(Ordering::Acquire);
            self.used_index = self.used_index.wrapping_add(1);

            let status = ptr::read_volatile(page.add(STATUS_OFFSET));
            if status != S_OK {
                log_fail!(
                    "VirtIO Blk",
                    "IO",
                    "Request failed (type {}, sector {}, status {})",
                    kind,
                    sector,
                    status
                );
                return Err(BlockError::BadBuffer);
            }
            if let Some(out) = read_data {
                ptr::copy_nonoverlapping(page.add(DATA_OFFSET), out.as_mut_ptr(), SECTOR_SIZE);
            }
        }
        Ok(())
    }
}

impl BlockDevice for VirtioBlk {
    fn sector_count(&self) -> u64 {
        self.capacity
    }

    fn read_sector(&self, lba: u64, out: &mut [u8; SECTOR_SIZE]) -> Result<(), BlockError> {
        if lba >= self.capacity {
            return Err(BlockError::OutOfRange);
        }
        self.inner.lock().transfer(T_IN, lba, None, Some(out))
    }

    fn write_sector(&self, lba: u64, data: &[u8; SECTOR_SIZE]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        if lba >= self.capacity {
            return Err(BlockError::OutOfRange);
        }
        self.inner.lock().transfer(T_OUT, lba, Some(data), None)
    }

    fn flush(&self) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        if !self.has_flush {
            return Ok(());
        }
        self.inner.lock().transfer(T_FLUSH, 0, None, None)
    }
}

unsafe fn initialize(address: PciAddress, caps: Caps) -> Option<VirtioBlk> {
    pci::enable_device(address, false, true, true);

    let common = map_region(caps.common)?;
    let notify = map_region(caps.notify)?;
    let device = map_region(caps.device)?;

    let desc_bytes = QUEUE_SIZE as usize * core::mem::size_of::<Descriptor>();
    let avail_offset = desc_bytes;
    let used_offset = align_up(avail_offset + 6 + QUEUE_SIZE as usize * 2, PAGE_SIZE);
    let queue_pages = align_up(used_offset + 6 + QUEUE_SIZE as usize * 8, PAGE_SIZE) / PAGE_SIZE;

    let mut inner = Inner {
        common,
        notify,
        notify_multiplier: caps.notify_multiplier,
        notify_offset: 0,
        queue: allocate_dma(queue_pages)?,
        queue_size: QUEUE_SIZE,
        avail_offset,
        used_offset,
        avail_index: 0,
        used_index: 0,
        request: allocate_dma(1)?,
    };

    inner.set_status(0);
    inner.set_status(STATUS_ACKNOWLEDGE);
    inner.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER);

    ptr::write_volatile(common.add(0).cast::<u32>(), 0);
    let low = ptr::read_volatile(common.add(4).cast::<u32>()) as u64;
    ptr::write_volatile(common.add(0).cast::<u32>(), 1);
    let high = ptr::read_volatile(common.add(4).cast::<u32>()) as u64;
    let offered = low | (high << 32);
    if offered & F_VERSION_1 == 0 {
        inner.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FAILED);
        return None;
    }
    let wanted = F_VERSION_1 | (offered & (F_RO | F_FLUSH));
    ptr::write_volatile(common.add(8).cast::<u32>(), 0);
    ptr::write_volatile(common.add(12).cast::<u32>(), wanted as u32);
    ptr::write_volatile(common.add(8).cast::<u32>(), 1);
    ptr::write_volatile(common.add(12).cast::<u32>(), (wanted >> 32) as u32);
    fence(Ordering::SeqCst);
    inner.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK);
    if inner.status() & STATUS_FEATURES_OK == 0 {
        inner.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FAILED);
        return None;
    }

    // Queue 0 is the request queue.
    ptr::write_volatile(common.add(22).cast::<u16>(), 0);
    let max_size = ptr::read_volatile(common.add(24).cast::<u16>());
    if max_size < 4 {
        inner.set_status(STATUS_FAILED);
        return None;
    }
    let size = max_size.min(QUEUE_SIZE);
    if !size.is_power_of_two() {
        inner.set_status(STATUS_FAILED);
        return None;
    }
    inner.queue_size = size;
    ptr::write_volatile(common.add(24).cast::<u16>(), size);
    let notify_offset = ptr::read_volatile(common.add(30).cast::<u16>());
    if (notify_offset as u64) * (caps.notify_multiplier as u64) + 2 > caps.notify.length as u64 {
        inner.set_status(STATUS_FAILED);
        return None;
    }
    inner.notify_offset = notify_offset;
    ptr::write_volatile(common.add(32).cast::<u64>(), inner.queue.physical);
    ptr::write_volatile(
        common.add(40).cast::<u64>(),
        inner.queue.physical + avail_offset as u64,
    );
    ptr::write_volatile(
        common.add(48).cast::<u64>(),
        inner.queue.physical + used_offset as u64,
    );
    fence(Ordering::SeqCst);
    ptr::write_volatile(common.add(28).cast::<u16>(), 1);
    if ptr::read_volatile(common.add(28).cast::<u16>()) != 1 {
        inner.set_status(STATUS_FAILED);
        return None;
    }
    inner.set_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK);

    // Device config: capacity in 512-byte sectors at offset 0.
    let capacity = ptr::read_volatile(device.cast::<u64>());
    if capacity == 0 {
        inner.set_status(STATUS_FAILED);
        return None;
    }

    Some(VirtioBlk {
        inner: Mutex::new(inner),
        capacity,
        read_only: wanted & F_RO != 0,
        has_flush: wanted & F_FLUSH != 0,
    })
}

pub fn init() {
    let mut devices = pci::find_all(VENDOR_VIRTIO, &[DEVICE_BLK_MODERN]);
    devices.extend(pci::find_all(VENDOR_VIRTIO, &[DEVICE_BLK_TRANSITIONAL]));
    if devices.is_empty() {
        log_ok!("VirtIO Blk", "Init", "No VirtIO block device found");
        return;
    }
    for (index, dev) in devices.iter().enumerate() {
        let a = dev.address;
        let Some(caps) = parse_caps(a) else {
            log_fail!(
                "VirtIO Blk",
                "Init",
                "{:02x}:{:02x}.{} has no modern virtio PCI capabilities",
                a.bus,
                a.device,
                a.function
            );
            continue;
        };
        let Some(disk) = (unsafe { initialize(a, caps) }) else {
            log_fail!(
                "VirtIO Blk",
                "Init",
                "{:02x}:{:02x}.{} did not initialize",
                a.bus,
                a.device,
                a.function
            );
            continue;
        };
        let sectors = disk.capacity;
        let read_only = disk.read_only;
        let disk: &'static dyn BlockDevice = Box::leak(Box::new(disk));
        let name: &'static str = Box::leak(alloc::format!("vd{}", (b'a' + index as u8) as char).into_boxed_str());
        crate::block::register_device(name, disk);
        crate::drivers::registry::claim(a, "virtio-blk");
        log_ok!(
            "VirtIO Blk",
            "Disk",
            "{} discovered ({} sectors, {})",
            name,
            sectors,
            if read_only { "read-only" } else { "read-write" }
        );
    }
}
