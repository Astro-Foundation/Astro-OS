#![allow(dead_code)]

//! Shared PCI configuration-space access, device enumeration and ID tables.

use crate::sync::IrqMutex;
use alloc::vec::Vec;

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PciAddress {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct PciDevice {
    pub address: PciAddress,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub revision: u8,
    pub header_type: u8,
}

unsafe fn outl(port: u16, value: u32) {
    core::arch::asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags));
}

unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    core::arch::asm!("in eax, dx", in("dx") port, out("eax") value, options(nomem, nostack, preserves_flags));
    value
}

unsafe fn outw(port: u16, value: u16) {
    core::arch::asm!("out dx, ax", in("dx") port, in("ax") value, options(nomem, nostack, preserves_flags));
}

unsafe fn outb(port: u16, value: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
}

fn config_address(a: PciAddress, offset: u8) -> u32 {
    (1 << 31)
        | ((a.bus as u32) << 16)
        | ((a.device as u32) << 11)
        | ((a.function as u32) << 8)
        | (offset as u32 & 0xfc)
}

pub fn read32(a: PciAddress, offset: u8) -> u32 {
    unsafe {
        outl(CONFIG_ADDRESS, config_address(a, offset));
        inl(CONFIG_DATA)
    }
}

pub fn write32(a: PciAddress, offset: u8, value: u32) {
    unsafe {
        outl(CONFIG_ADDRESS, config_address(a, offset));
        outl(CONFIG_DATA, value);
    }
}

/// A real 8-bit config write. Some devices (i6300ESB) ignore wider accesses.
pub fn write8(a: PciAddress, offset: u8, value: u8) {
    unsafe {
        outl(CONFIG_ADDRESS, config_address(a, offset));
        outb(CONFIG_DATA + (offset & 3) as u16, value);
    }
}

/// A real 16-bit config write ([`write16`] does a 32-bit read-modify-write).
pub fn write16_narrow(a: PciAddress, offset: u8, value: u16) {
    unsafe {
        outl(CONFIG_ADDRESS, config_address(a, offset));
        outw(CONFIG_DATA + (offset & 2) as u16, value);
    }
}

pub fn read16(a: PciAddress, offset: u8) -> u16 {
    (read32(a, offset & 0xfc) >> ((offset & 2) * 8)) as u16
}

pub fn write16(a: PciAddress, offset: u8, value: u16) {
    let shift = (offset & 2) as u32 * 8;
    let old = read32(a, offset & 0xfc);
    let new = (old & !(0xffff << shift)) | ((value as u32) << shift);
    write32(a, offset & 0xfc, new);
}

pub fn read8(a: PciAddress, offset: u8) -> u8 {
    (read32(a, offset & 0xfc) >> ((offset & 3) * 8)) as u8
}

/// Sets I/O space (bit 0), memory space (bit 1) and bus mastering (bit 2).
pub fn enable_device(a: PciAddress, io: bool, memory: bool, bus_master: bool) {
    let mut command = read16(a, 0x04);
    if io {
        command |= 1;
    }
    if memory {
        command |= 1 << 1;
    }
    if bus_master {
        command |= 1 << 2;
    }
    write16(a, 0x04, command);
}

/// Physical base of a memory BAR (32- or 64-bit). Returns `None` for I/O BARs.
pub fn bar_memory_base(a: PciAddress, bar: u8) -> Option<u64> {
    if bar >= 6 {
        return None;
    }
    let low = read32(a, 0x10 + bar * 4);
    if low & 1 != 0 {
        return None;
    }
    let address = (low & !0xf) as u64;
    match (low >> 1) & 3 {
        0 => Some(address),
        2 if bar < 5 => Some(address | ((read32(a, 0x10 + (bar + 1) * 4) as u64) << 32)),
        _ => None,
    }
}

/// Size in bytes of a BAR, found by the standard write-ones probe. Decoding is
/// restored afterwards.
pub fn bar_size(a: PciAddress, bar: u8) -> u64 {
    if bar >= 6 {
        return 0;
    }
    let offset = 0x10 + bar * 4;
    let original = read32(a, offset);
    let is_io = original & 1 != 0;
    let is_64 = !is_io && (original >> 1) & 3 == 2;
    let command = read16(a, 0x04);
    write16(a, 0x04, command & !0x3);
    write32(a, offset, 0xffff_ffff);
    let mut mask = read32(a, offset) as u64;
    write32(a, offset, original);
    let mut full_mask_bits = 32;
    if is_64 && bar < 5 {
        let high_original = read32(a, offset + 4);
        write32(a, offset + 4, 0xffff_ffff);
        mask |= (read32(a, offset + 4) as u64) << 32;
        write32(a, offset + 4, high_original);
        full_mask_bits = 64;
    }
    write16(a, 0x04, command);
    let flag_bits = if is_io { 0x3 } else { 0xf };
    mask &= !flag_bits;
    if mask == 0 {
        return 0;
    }
    let value = if full_mask_bits == 64 {
        mask
    } else {
        mask | 0xffff_ffff_0000_0000
    };
    (!value).wrapping_add(1)
}

fn probe(address: PciAddress) -> Option<PciDevice> {
    let id = read32(address, 0x00);
    let vendor_id = id as u16;
    if vendor_id == 0xffff {
        return None;
    }
    let class_reg = read32(address, 0x08);
    Some(PciDevice {
        address,
        vendor_id,
        device_id: (id >> 16) as u16,
        class: (class_reg >> 24) as u8,
        subclass: (class_reg >> 16) as u8,
        prog_if: (class_reg >> 8) as u8,
        revision: class_reg as u8,
        header_type: (read32(address, 0x0c) >> 16) as u8,
    })
}

/// Walks every bus/device/function through port I/O and returns all present
/// devices. This is the slow path: callers should use [`enumerate`], which is
/// served from the cache below.
fn scan() -> Vec<PciDevice> {
    let mut found = Vec::new();
    for bus in 0u16..256 {
        for device in 0u8..32 {
            let base = PciAddress {
                bus: bus as u8,
                device,
                function: 0,
            };
            let Some(first) = probe(base) else {
                continue;
            };
            let multifunction = first.header_type & 0x80 != 0;
            found.push(first);
            if multifunction {
                for function in 1u8..8 {
                    let address = PciAddress { function, ..base };
                    if let Some(dev) = probe(address) {
                        found.push(dev);
                    }
                }
            }
        }
    }
    found
}

/// Result of the last bus walk. Vendor/device/class registers are read-only, so
/// the list only goes stale if the topology changes (hotplug); call [`rescan`]
/// after such an event.
static CACHE: IrqMutex<Option<Vec<PciDevice>>> = IrqMutex::new(None);

/// Runs `f` over the cached device list, walking the bus first if nothing has
/// been cached yet. `f` runs with the cache lock held (interrupts off), so it
/// must be short and must not call back into this module.
fn with_devices<R>(f: impl FnOnce(&[PciDevice]) -> R) -> R {
    {
        let guard = CACHE.lock();
        if let Some(devices) = guard.as_ref() {
            return f(devices);
        }
    }
    // Walk the bus without the lock held: it takes thousands of port accesses.
    let fresh = scan();
    let mut guard = CACHE.lock();
    f(guard.get_or_insert(fresh))
}

/// Walks the bus again, replaces the cache and returns the new device list.
pub fn rescan() -> Vec<PciDevice> {
    let fresh = scan();
    *CACHE.lock() = Some(fresh.clone());
    fresh
}

/// All present devices (cached; see [`rescan`]).
pub fn enumerate() -> Vec<PciDevice> {
    with_devices(|devices| devices.to_vec())
}

pub fn find(vendor_id: u16, device_id: u16) -> Option<PciDevice> {
    with_devices(|devices| {
        devices
            .iter()
            .find(|d| d.vendor_id == vendor_id && d.device_id == device_id)
            .copied()
    })
}

pub fn find_all(vendor_id: u16, device_ids: &[u16]) -> Vec<PciDevice> {
    with_devices(|devices| {
        devices
            .iter()
            .filter(|d| d.vendor_id == vendor_id && device_ids.contains(&d.device_id))
            .copied()
            .collect()
    })
}

pub fn find_class(class: u8, subclass: u8) -> Vec<PciDevice> {
    with_devices(|devices| {
        devices
            .iter()
            .filter(|d| d.class == class && d.subclass == subclass)
            .copied()
            .collect()
    })
}

// ---------------------------------------------------------------------------
// ID tables
// ---------------------------------------------------------------------------

const VENDORS: &[(u16, &str)] = &[
    (0x1022, "AMD"),
    (0x1002, "AMD/ATI"),
    (0x1033, "NEC"),
    (0x104c, "Texas Instruments"),
    (0x1106, "VIA"),
    (0x10de, "NVIDIA"),
    (0x10ec, "Realtek"),
    (0x1179, "Toshiba"),
    (0x1234, "QEMU"),
    (0x126f, "Silicon Motion"),
    (0x1344, "Micron"),
    (0x144d, "Samsung"),
    (0x14e4, "Broadcom"),
    (0x15ad, "VMware"),
    (0x15b7, "SanDisk"),
    (0x168c, "Qualcomm Atheros"),
    (0x1912, "Renesas"),
    (0x1987, "Phison"),
    (0x1af4, "Red Hat (virtio)"),
    (0x1b21, "ASMedia"),
    (0x1b36, "Red Hat (QEMU)"),
    (0x1b4b, "Marvell"),
    (0x1c5c, "SK hynix"),
    (0x1d0f, "Amazon"),
    (0x80ee, "VirtualBox"),
    (0x8086, "Intel"),
];

pub fn vendor_name(vendor_id: u16) -> &'static str {
    VENDORS
        .iter()
        .find(|(id, _)| *id == vendor_id)
        .map(|(_, name)| *name)
        .unwrap_or("Unknown vendor")
}

const DEVICES: &[(u16, u16, &str)] = &[
    // QEMU / Bochs
    (0x1234, 0x1111, "Standard VGA"),
    // Intel chipsets as emulated by QEMU (i440FX and Q35)
    (0x8086, 0x1237, "440FX host bridge"),
    (0x8086, 0x7000, "PIIX3 ISA bridge"),
    (0x8086, 0x7010, "PIIX3 IDE"),
    (0x8086, 0x7113, "PIIX4 ACPI"),
    (0x8086, 0x29c0, "Q35 host bridge"),
    (0x8086, 0x2918, "ICH9 LPC bridge"),
    (0x8086, 0x2922, "ICH9 AHCI"),
    (0x8086, 0x2930, "ICH9 SMBus"),
    (0x8086, 0x293e, "ICH9 HD Audio"),
    (0x8086, 0x2668, "ICH6 HD Audio"),
    (0x8086, 0x2415, "82801AA AC'97 Audio"),
    // Network
    (0x8086, 0x100e, "82540EM (e1000)"),
    (0x8086, 0x100f, "82545EM (e1000)"),
    (0x8086, 0x10d3, "82574L (e1000e)"),
    (0x8086, 0x153a, "I217-LM"),
    (0x8086, 0x15b8, "I219-V"),
    (0x8086, 0x15f3, "I225-V"),
    (0x10ec, 0x8139, "RTL8139"),
    (0x10ec, 0x8168, "RTL8111/8168"),
    (0x10ec, 0x8125, "RTL8125 2.5GbE"),
    // virtio
    (0x1af4, 0x1000, "virtio-net (transitional)"),
    (0x1af4, 0x1001, "virtio-blk (transitional)"),
    (0x1af4, 0x1002, "virtio-balloon (transitional)"),
    (0x1af4, 0x1003, "virtio-console (transitional)"),
    (0x1af4, 0x1041, "virtio-net"),
    (0x1af4, 0x1042, "virtio-blk"),
    (0x1af4, 0x1043, "virtio-console"),
    (0x1af4, 0x1044, "virtio-rng"),
    (0x1af4, 0x1045, "virtio-balloon"),
    (0x1af4, 0x1048, "virtio-scsi"),
    (0x1af4, 0x1049, "virtio-9p"),
    (0x1af4, 0x1050, "virtio-gpu"),
    (0x1af4, 0x1052, "virtio-input"),
    (0x1af4, 0x1053, "virtio-vsock"),
    // QEMU devices
    (0x8086, 0x25ab, "6300ESB watchdog"),
    (0x1b36, 0x0011, "pvpanic"),
    (0x1b36, 0x0001, "PCI-PCI bridge"),
    (0x1b36, 0x0008, "Q35 PCIe host bridge"),
    (0x1b36, 0x000c, "PCIe root port"),
    (0x1b36, 0x000d, "xHCI USB controller"),
    (0x1b36, 0x0010, "NVMe controller"),
    // VMware / VirtualBox
    (0x15ad, 0x0405, "SVGA II adapter"),
    (0x15ad, 0x07a0, "PCIe root port"),
    (0x80ee, 0xbeef, "VirtualBox graphics"),
    (0x80ee, 0xcafe, "VirtualBox guest service"),
];

pub fn device_name(vendor_id: u16, device_id: u16) -> Option<&'static str> {
    DEVICES
        .iter()
        .find(|(v, d, _)| *v == vendor_id && *d == device_id)
        .map(|(_, _, name)| *name)
}

pub fn class_name(class: u8, subclass: u8) -> &'static str {
    match (class, subclass) {
        (0x00, 0x01) => "VGA-compatible (legacy)",
        (0x00, _) => "Unclassified",
        (0x01, 0x00) => "SCSI controller",
        (0x01, 0x01) => "IDE controller",
        (0x01, 0x02) => "Floppy controller",
        (0x01, 0x05) => "ATA controller",
        (0x01, 0x06) => "SATA controller",
        (0x01, 0x07) => "SAS controller",
        (0x01, 0x08) => "NVMe controller",
        (0x01, _) => "Mass storage",
        (0x02, 0x00) => "Ethernet controller",
        (0x02, 0x80) => "Network controller",
        (0x02, _) => "Network controller",
        (0x03, 0x00) => "VGA controller",
        (0x03, 0x02) => "3D controller",
        (0x03, _) => "Display controller",
        (0x04, 0x00) => "Video device",
        (0x04, 0x01) => "Audio device",
        (0x04, 0x03) => "HD Audio controller",
        (0x04, _) => "Multimedia controller",
        (0x05, _) => "Memory controller",
        (0x06, 0x00) => "Host bridge",
        (0x06, 0x01) => "ISA bridge",
        (0x06, 0x04) => "PCI-PCI bridge",
        (0x06, 0x80) => "Other bridge",
        (0x06, _) => "Bridge",
        (0x07, _) => "Communication controller",
        (0x08, 0x00) => "PIC",
        (0x08, 0x02) => "Timer",
        (0x08, 0x03) => "RTC controller",
        (0x08, _) => "System peripheral",
        (0x09, _) => "Input device controller",
        (0x0a, _) => "Docking station",
        (0x0b, _) => "Processor",
        (0x0c, 0x00) => "FireWire controller",
        (0x0c, 0x03) => "USB controller",
        (0x0c, 0x05) => "SMBus controller",
        (0x0c, _) => "Serial bus controller",
        (0x0d, _) => "Wireless controller",
        (0x0e, _) => "Intelligent controller",
        (0x0f, _) => "Satellite controller",
        (0x10, _) => "Encryption controller",
        (0x11, _) => "Signal processing controller",
        (0x12, _) => "Processing accelerator",
        (0x13, _) => "Non-essential instrumentation",
        (0x40, _) => "Co-processor",
        (0xff, _) => "Unassigned class",
        _ => "Unknown class",
    }
}

/// Logs every PCI function found, with vendor, device and class names.
pub fn init() {
    // Always walk the bus here: this is the authoritative scan that fills the cache.
    let devices = rescan();
    for d in &devices {
        let device = device_name(d.vendor_id, d.device_id).unwrap_or(class_name(d.class, d.subclass));
        crate::log_ok!(
            "PCI",
            "Scan",
            "{:02x}:{:02x}.{} [{:04x}:{:04x}] {} {} (class {:02x}{:02x})",
            d.address.bus,
            d.address.device,
            d.address.function,
            d.vendor_id,
            d.device_id,
            vendor_name(d.vendor_id),
            device,
            d.class,
            d.subclass
        );
    }
    crate::log_ok!("PCI", "Scan", "{} device(s) found", devices.len());
}