//! Intel and AMD chipset SMBus controllers. Reads the SPD EEPROM on each RAM stick and
//! lists the modules in /proc/memory-modules. It never writes to the bus devices.
use crate::drivers::pci::{self, PciDevice};
use crate::drivers::registry::{Driver, PciMatch, ProbeError};
use alloc::string::String;
use core::fmt::Write;
use spin::Mutex;

const STATUS: u16 = 0;
const CONTROL: u16 = 2;
const COMMAND: u16 = 3;
const ADDRESS: u16 = 4;
const DATA: u16 = 5;

static REPORT: Mutex<String> = Mutex::new(String::new());

unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    core::arch::asm!("in al, dx", in("dx") port, out("al") v, options(nomem, nostack, preserves_flags));
    v
}
unsafe fn outb(port: u16, v: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack, preserves_flags));
}

/// SMBus "read byte data". `None` when nothing answers.
unsafe fn read(io: u16, slave: u8, offset: u8) -> Option<u8> {
    outb(io + STATUS, 0x1e); // clear old results
    outb(io + ADDRESS, (slave << 1) | 1);
    outb(io + COMMAND, offset);
    outb(io + CONTROL, 0x48); // byte data, start
    let done = crate::clock::spin_until(30, || {
        let s = inb(io + STATUS);
        s & 1 == 0 && s & 0x1e != 0
    });
    let status = inb(io + STATUS);
    let value = inb(io + DATA);
    outb(io + STATUS, 0x1e);
    if !done {
        outb(io + CONTROL, 0x02); // abort
        outb(io + CONTROL, 0);
        return None;
    }
    (status & 0x1c == 0).then_some(value)
}

/// DDR3 and DDR4 keep capacity and organisation in different bytes.
unsafe fn describe(io: u16, slave: u8) -> Option<(&'static str, Option<u32>)> {
    let (name, org, width) = match read(io, slave, 2)? {
        0x0b => ("DDR3", 7, 8),
        0x0c => ("DDR4", 12, 13),
        0x12 => return Some(("DDR5", None)),
        _ => return None,
    };
    let density = read(io, slave, 4)? & 0x0f;
    let org = read(io, slave, org)?;
    let bus = read(io, slave, width)?;
    if density > 6 {
        return Some((name, None));
    }
    let chip_mib = 32u32 << density; // 256 Mbit = 32 MiB
    let chips = (8u32 << (bus & 7)) / (4u32 << (org & 7));
    let ranks = ((org >> 3) & 7) as u32 + 1;
    Some((name, Some(chip_mib * chips * ranks)))
}

/// Reads the SPD of all eight possible sticks into the report.
fn scan(io: u16) {
    let mut report = String::new();
    for slot in 0..8u8 {
        if let Some((kind, size)) = unsafe { describe(io, 0x50 + slot) } {
            let _ = match size {
                Some(mib) => writeln!(report, "slot {}: {} {} MiB", slot, kind, mib),
                None => writeln!(report, "slot {}: {}", slot, kind),
            };
        }
    }
    crate::log_ok!("SMBus", "Init", "{} RAM module(s) identified", report.lines().count());
    *REPORT.lock() = report;
}

pub fn report() -> String {
    REPORT.lock().clone()
}

pub struct Smbus;
pub static DRIVER: Smbus = Smbus;
static IDS: [PciMatch; 1] = [PciMatch {
    vendor: Some(0x8086),
    ..PciMatch::class(0x0c, 0x05)
}];

impl Driver for Smbus {
    fn name(&self) -> &'static str {
        "i801-smbus"
    }
    fn pci_ids(&self) -> &'static [PciMatch] {
        &IDS
    }
    fn probe(&self, dev: &PciDevice) -> Result<(), ProbeError> {
        let a = dev.address;
        let bar = pci::read32(a, 0x20);
        let io = (bar & 0xffe0) as u16;
        if bar & 1 == 0 || io == 0 {
            return Err(ProbeError::Failed("no I/O BAR"));
        }
        pci::enable_device(a, true, false, false);
        pci::write8(a, 0x40, pci::read8(a, 0x40) | 1); // host controller enable
        // Reading the status sets "in use"; a set bit means firmware has it.
        if unsafe { inb(io + STATUS) } & 0x40 != 0 {
            return Err(ProbeError::Failed("controller is in use"));
        }
        scan(io);
        unsafe { outb(io + STATUS, 0x40) }; // release
        Ok(())
    }
}

/// AMD FCH SMBus: the same register layout as Intel's, at a fixed I/O base.
pub struct AmdSmbus;
pub static AMD_DRIVER: AmdSmbus = AmdSmbus;
static AMD_IDS: [PciMatch; 1] = [PciMatch::id(0x1022, 0x790b)];

impl Driver for AmdSmbus {
    fn name(&self) -> &'static str {
        "amd-smbus"
    }
    fn pci_ids(&self) -> &'static [PciMatch] {
        &AMD_IDS
    }
    fn probe(&self, _dev: &PciDevice) -> Result<(), ProbeError> {
        const IO: u16 = 0x0b00;
        if unsafe { inb(IO + STATUS) } == 0xff {
            return Err(ProbeError::Failed("no controller at 0xb00"));
        }
        scan(IO);
        Ok(())
    }
}
