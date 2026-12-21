use crate::block::{BlockDevice, BlockError};
use crate::fat32::SECTOR_SIZE;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{fence, Ordering};
use spin::Mutex;

const CF8: u16 = 0xcf8;
const CFC: u16 = 0xcfc;
const PORT_BASE: usize = 0x100;
const PORT_STRIDE: usize = 0x80;
const TIMEOUT_MS: u64 = 3000;

#[derive(Clone, Copy)]
struct PciLoc {
    bus: u8,
    dev: u8,
    fun: u8,
}
unsafe fn outl(port: u16, val: u32) {
    core::arch::asm!("out dx, eax", in("dx") port, in("eax") val, options(nomem, nostack, preserves_flags));
}
unsafe fn inl(port: u16) -> u32 {
    let v: u32;
    core::arch::asm!("in eax, dx", in("dx") port, out("eax") v, options(nomem, nostack, preserves_flags));
    v
}
unsafe fn outw(port: u16, val: u16) {
    core::arch::asm!("out dx, ax", in("dx") port, in("ax") val, options(nomem, nostack, preserves_flags));
}
fn pci_addr(l: PciLoc, off: u8) -> u32 {
    (1 << 31)
        | ((l.bus as u32) << 16)
        | ((l.dev as u32) << 11)
        | ((l.fun as u32) << 8)
        | (off as u32 & 0xfc)
}
fn pci_read(l: PciLoc, off: u8) -> u32 {
    unsafe {
        outl(CF8, pci_addr(l, off));
        inl(CFC)
    }
}

fn pci_ahci_controllers() -> Vec<(PciLoc, u64)> {
    let mut found = Vec::new();
    for bus in 0..=255u16 {
        for dev in 0..32u8 {
            let l = PciLoc {
                bus: bus as u8,
                dev,
                fun: 0,
            };
            if pci_read(l, 0) as u16 == 0xffff {
                continue;
            }
            let multi = (pci_read(l, 0x0c) >> 23) & 1 != 0;
            for fun in 0..if multi { 8 } else { 1 } {
                let l = PciLoc { fun, ..l };
                if pci_read(l, 0) as u16 == 0xffff || pci_read(l, 8) >> 8 & 0x00ff_ffff != 0x0106_01
                {
                    continue;
                }
                let bar = pci_read(l, 0x24);
                if bar & 1 != 0 {
                    continue;
                }
                let mut base = (bar & !0xf) as u64;
                if (bar >> 1) & 3 == 2 {
                    base |= (pci_read(l, 0x28) as u64) << 32;
                }
                if base == 0 {
                    continue;
                }
                let command = (pci_read(l, 4) as u16) | 0x6;
                unsafe {
                    outl(CF8, pci_addr(l, 4));
                    outw(CFC, command);
                }
                found.push((l, base));
            }
        }
    }
    found
}

#[repr(C, align(1024))]
struct CommandList([u8; 1024]);
#[repr(C, align(256))]
struct FisArea([u8; 256]);
#[repr(C, align(128))]
struct CommandTable([u8; 512]);
#[repr(C, align(4096))]
struct DataPage([u8; 4096]);

struct DmaMem<T> {
    phys: u64,
    ptr: *mut T,
}
unsafe impl<T> Send for DmaMem<T> {}
fn dma_mem<T>(zero: bool) -> Option<DmaMem<T>> {
    let phys = crate::pmm::alloc_contiguous(core::mem::size_of::<T>().div_ceil(4096))?;
    let ptr = crate::pmm::phys_to_virt(phys) as *mut T;
    if zero {
        unsafe {
            core::ptr::write_bytes(ptr.cast::<u8>(), 0, core::mem::size_of::<T>());
        }
    }
    Some(DmaMem { phys, ptr })
}

struct AhciDisk {
    port: *mut u32,
    lock: Mutex<()>,
    _cl: DmaMem<CommandList>,
    _fis: DmaMem<FisArea>,
    table: DmaMem<CommandTable>,
    data: DmaMem<DataPage>,
    sectors: u64,
}
unsafe impl Send for AhciDisk {}
unsafe impl Sync for AhciDisk {}

fn rd(p: *mut u32, n: usize) -> u32 {
    unsafe { core::ptr::read_volatile(p.add(n)) }
}
fn wr(p: *mut u32, n: usize, v: u32) {
    unsafe {
        core::ptr::write_volatile(p.add(n), v);
    }
}
/// Polls `predicate` until it holds or `timeout` ms pass. Uses the TSC-based
/// clock, so it also expires with interrupts disabled (panic path).
fn spin_until(timeout: u64, predicate: impl FnMut() -> bool) -> bool {
    crate::clock::spin_until(timeout, predicate)
}

impl AhciDisk {
    fn new(port: *mut u32, supports_64bit_dma: bool) -> Option<Self> {
        let cl = dma_mem::<CommandList>(true)?;
        let fis = dma_mem::<FisArea>(true)?;
        let table = dma_mem::<CommandTable>(true)?;
        let data = dma_mem::<DataPage>(true)?;
        if !supports_64bit_dma
            && [cl.phys, fis.phys, table.phys, data.phys]
                .iter()
                .any(|&p| p >= (1u64 << 32))
        {
            return None;
        }

        let cmd = rd(port, 0x18 / 4);
        wr(port, 0x18 / 4, cmd & !1);
        if !spin_until(TIMEOUT_MS, || rd(port, 0x18 / 4) & (1 << 15) == 0) {
            crate::log_debug!("AHCI", "Port", "stop engine timed out: CMD={:#010x}", rd(port, 0x18 / 4));
            return None;
        }
        wr(port, 0x18 / 4, rd(port, 0x18 / 4) & !(1 << 4));
        if !spin_until(TIMEOUT_MS, || {
            rd(port, 0x18 / 4) & (1 << 14) == 0
        }) {
            crate::log_debug!("AHCI", "Port", "FIS receive stop timed out: CMD={:#010x}", rd(port, 0x18 / 4));
            return None;
        }
        wr(port, 0x00 / 4, cl.phys as u32);
        wr(port, 0x04 / 4, (cl.phys >> 32) as u32);
        wr(port, 0x08 / 4, fis.phys as u32);
        wr(port, 0x0c / 4, (fis.phys >> 32) as u32);

        let h = unsafe { &mut (&mut (*cl.ptr).0)[..32] };
        h[0..2].copy_from_slice(&5u16.to_le_bytes());
        h[2..4].copy_from_slice(&1u16.to_le_bytes());
        let table_addr = table.phys.to_le_bytes();
        h[8..16].copy_from_slice(&table_addr);
        let t = unsafe { &mut (*table.ptr).0 };
        t[0x80..0x88].copy_from_slice(&data.phys.to_le_bytes());
        t[0x8c..0x90].copy_from_slice(&((SECTOR_SIZE as u32 - 1) | (1 << 31)).to_le_bytes());
        wr(port, 0x10 / 4, 0xffff_ffff);
        wr(port, 0x14 / 4, 0xffff_ffff);
        wr(port, 0x30 / 4, 0xffff_ffff);
        let cmd = rd(port, 0x18 / 4);
        wr(port, 0x18 / 4, cmd | (1 << 4));
        if !spin_until(TIMEOUT_MS, || {
            rd(port, 0x18 / 4) & (1 << 14) != 0
        }) {
            crate::log_debug!("AHCI", "Port", "FIS receive start timed out: CMD={:#010x}", rd(port, 0x18 / 4));
            return None;
        }
        wr(port, 0x18 / 4, cmd | (1 << 4) | 1);
        let mut disk = Self {
            port,
            lock: Mutex::new(()),
            _cl: cl,
            _fis: fis,
            table,
            data,
            sectors: 0,
        };
        let mut identify = [0u8; 512];
        if !disk.transfer(0xec, 0, 1, &mut identify) {
            crate::log_debug!("AHCI", "Port", "IDENTIFY failed: IS={:#010x} TFD={:#010x} CI={:#010x} SERR={:#010x}",
                rd(port, 0x10 / 4), rd(port, 0x20 / 4), rd(port, 0x38 / 4), rd(port, 0x30 / 4));
            return None;
        }
        let sectors = u64::from_le_bytes(identify[200..208].try_into().ok()?);
        if sectors == 0 {
            return None;
        }
        disk.sectors = sectors;
        Some(disk)
    }

    fn transfer(&self, command: u8, lba: u64, count: u16, out: &mut [u8; 512]) -> bool {
        self.transfer_dir(command, lba, count, out, false, true)
    }

    /// Runs one command. `write` selects the DMA direction (host to device);
    /// `has_data` is false for commands without a data phase (cache flush).
    fn transfer_dir(
        &self,
        command: u8,
        lba: u64,
        count: u16,
        out: &mut [u8; 512],
        write: bool,
        has_data: bool,
    ) -> bool {
        let _guard = self.lock.lock();
        let p = self.port;
        if rd(p, 0x20 / 4) & 0x88 != 0 {
            return false;
        }
        unsafe {
            core::ptr::write_bytes(self.data.ptr.cast::<u8>(), 0, 4096);
            if write {
                (&mut (*self.data.ptr).0)[..512].copy_from_slice(&out[..]);
            }
            // Command header: CFL = 5 dwords, W bit for host-to-device data,
            // PRDTL = 1 when there is a data phase.
            let header = &mut (&mut (*self._cl.ptr).0)[..4];
            let flags: u16 = 5 | if write { 1 << 6 } else { 0 };
            header[0..2].copy_from_slice(&flags.to_le_bytes());
            header[2..4].copy_from_slice(&(has_data as u16).to_le_bytes());
        }
        let fis = unsafe { &mut (&mut (*self.table.ptr).0)[0..20] };
        fis.fill(0);
        fis[0] = 0x27;
        fis[1] = 0x80;
        fis[2] = command;
        // READ DMA EXT (0x25), WRITE DMA EXT (0x35), FLUSH CACHE EXT (0xEA)
        if matches!(command, 0x25 | 0x35 | 0xEA) {
            fis[4] = lba as u8;
            fis[5] = (lba >> 8) as u8;
            fis[6] = (lba >> 16) as u8;
            fis[7] = 1 << 6;
            fis[8] = (lba >> 24) as u8;
            fis[9] = (lba >> 32) as u8;
            fis[10] = (lba >> 40) as u8;
            fis[12..14].copy_from_slice(&count.to_le_bytes());
        }
        fence(Ordering::SeqCst);
        wr(p, 0x30 / 4, 0xffff_ffff);
        wr(p, 0x38 / 4, 1);
        let completed = spin_until(TIMEOUT_MS, || {
            // PxIS bit 0 is DHRS (a normal command completion), not an error.
            // TFES is bit 30; treating DHRS as failure rejected every successful
            // command, including IDENTIFY on QEMU's SATA disk.
            rd(p, 0x38 / 4) & 1 == 0 || rd(p, 0x10 / 4) & (1 << 30) != 0
        });
        let status = rd(p, 0x10 / 4);
        if !completed || status & (1 << 30) != 0 {
            return false;
        }
        fence(Ordering::SeqCst);
        if !write && has_data {
            out.copy_from_slice(unsafe { &(&(*self.data.ptr).0)[..512] });
        }
        true
    }
}

impl BlockDevice for AhciDisk {
    fn sector_count(&self) -> u64 {
        self.sectors
    }
    fn read_sector(&self, lba: u64, out: &mut [u8; SECTOR_SIZE]) -> Result<(), BlockError> {
        if lba >= self.sectors {
            return Err(BlockError::OutOfRange);
        }
        if self.transfer(0x25, lba, 1, out) {
            Ok(())
        } else {
            Err(BlockError::BadBuffer)
        }
    }
    fn write_sector(&self, lba: u64, data: &[u8; SECTOR_SIZE]) -> Result<(), BlockError> {
        if lba >= self.sectors {
            return Err(BlockError::OutOfRange);
        }
        let mut buffer = *data;
        if self.transfer_dir(0x35, lba, 1, &mut buffer, true, true) {
            Ok(())
        } else {
            Err(BlockError::BadBuffer)
        }
    }
    fn flush(&self) -> Result<(), BlockError> {
        let mut scratch = [0u8; SECTOR_SIZE];
        if self.transfer_dir(0xEA, 0, 0, &mut scratch, false, false) {
            Ok(())
        } else {
            Err(BlockError::BadBuffer)
        }
    }
}

pub fn init() {
    let mut index = 0usize;
    let controllers = pci_ahci_controllers();
    if controllers.is_empty() {
        crate::log_ok!("AHCI", "Init", "No AHCI PCI controller found");
        return;
    }
    for (loc, base) in controllers {
        crate::log_ok!(
            "AHCI",
            "Init",
            "Controller at {:02x}:{:02x}.{} BAR5 {:#x}",
            loc.bus,
            loc.dev,
            loc.fun,
            base
        );
        let hba = crate::vmm::map_mmio(base, 0x1100) as *mut u8;
        let caps = unsafe { core::ptr::read_volatile(hba.cast::<u32>()) };
        let supports_64bit_dma = caps & (1 << 31) != 0;
        let ghc = unsafe { hba.add(4).cast::<u32>() };
        unsafe {
            core::ptr::write_volatile(ghc, core::ptr::read_volatile(ghc) | (1 << 31));
        }
        crate::drivers::registry::claim_bdf(loc.bus, loc.dev, loc.fun, "ahci");
        let pi = unsafe { core::ptr::read_volatile(hba.add(0x0c).cast::<u32>()) };
        for port_index in 0..32usize {
            if pi & (1 << port_index) == 0 {
                continue;
            }
            let port = unsafe { hba.add(PORT_BASE + PORT_STRIDE * port_index).cast::<u32>() };
            let ssts = unsafe { core::ptr::read_volatile(port.add(0x28 / 4)) };
            let sig = unsafe { core::ptr::read_volatile(port.add(0x24 / 4)) };
            crate::log_debug!("AHCI", "Port", "{}:{}.{}/{} SSTS={:#010x} SIG={:#010x} CMD={:#010x}",
                loc.bus, loc.dev, loc.fun, port_index, ssts, sig,
                unsafe { core::ptr::read_volatile(port.add(0x18 / 4)) });
            if ssts & 0xf != 3 || (ssts >> 8) & 0xf != 1 || sig != 0x0000_0101 {
                continue;
            }
            let Some(disk) = AhciDisk::new(port, supports_64bit_dma) else {
                continue;
            };
            let disk: &'static dyn BlockDevice = Box::leak(Box::new(disk));
            let name = alloc::format!("sd{}", (b'a' + index as u8) as char);
            let name: &'static str = Box::leak(name.into_boxed_str());
            crate::block::register_device(name, disk);
            crate::log_ok!(
                "AHCI",
                "Disk",
                "{}: SATA disk, {} sectors ({} MiB)",
                name,
                disk.sector_count(),
                disk.sector_count() as u64 * 512 / (1024 * 1024)
            );
            index += 1;
        }
    }
    if index == 0 {
        crate::log_ok!("AHCI", "Init", "No usable SATA disks found");
    }
}