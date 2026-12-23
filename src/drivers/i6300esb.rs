//! Intel 6300ESB hardware watchdog. Resets the machine if the driver service
//! thread stops running, even when interrupts are off (which the software
//! watchdog in `task/watchdog.rs` cannot catch).
use crate::drivers::pci::{self, PciAddress, PciDevice};
use crate::drivers::registry::{Driver, PciMatch, ProbeError};
use core::{
    ptr,
    sync::atomic::{AtomicU32, Ordering},
};
use spin::Mutex;

const CONFIG: u8 = 0x60;
const LOCK: u8 = 0x68;
const ENABLE: u8 = 1 << 1;
const TIMER1: usize = 0x00;
const TIMER2: usize = 0x04;
const RELOAD: usize = 0x0c;
const KICK: u16 = 1 << 8;
/// Units of about 1 ms. The device runs two stages, so 30 s in total.
const STAGE_TICKS: u32 = 15_000;

static IDS: [PciMatch; 1] = [PciMatch::id(0x8086, 0x25ab)];

/// Registers of the armed watchdog.
static REGS: Mutex<Option<usize>> = Mutex::new(None);
/// Its bus/device/function (plus bit 31), readable without a lock on panic.
static ARMED: AtomicU32 = AtomicU32::new(0);

unsafe fn unlock(regs: usize) {
    ptr::write_volatile((regs + RELOAD) as *mut u16, 0x80);
    ptr::write_volatile((regs + RELOAD) as *mut u16, 0x86);
}

unsafe fn kick(regs: usize) {
    unlock(regs);
    ptr::write_volatile((regs + RELOAD) as *mut u16, KICK);
}

pub fn disarm() {
    let packed = ARMED.swap(0, Ordering::AcqRel);
    if packed != 0 {
        let address = PciAddress {
            bus: (packed >> 16) as u8,
            device: (packed >> 8) as u8,
            function: packed as u8,
        };
        pci::write8(address, LOCK, 0);
    }
}

pub struct Watchdog;
pub static DRIVER: Watchdog = Watchdog;

impl Driver for Watchdog {
    fn name(&self) -> &'static str {
        "i6300esb"
    }
    fn pci_ids(&self) -> &'static [PciMatch] {
        &IDS
    }
    fn probe(&self, dev: &PciDevice) -> Result<(), ProbeError> {
        let mut slot = REGS.lock();
        if slot.is_some() {
            return Err(ProbeError::NotSupported);
        }
        let a = dev.address;
        let base = pci::bar_memory_base(a, 0)
            .filter(|&b| b != 0)
            .ok_or(ProbeError::Failed("BAR0 is not a memory BAR"))?;
        pci::enable_device(a, false, true, false);
        let regs = crate::vmm::map_mmio(base, 16) as usize;
        // 1 kHz scale, reboot on expiry, no first-stage interrupt.
        pci::write16_narrow(a, CONFIG, 0x0003);
        pci::write8(a, LOCK, 0);
        unsafe {
            unlock(regs);
            ptr::write_volatile((regs + TIMER1) as *mut u32, STAGE_TICKS);
            unlock(regs);
            ptr::write_volatile((regs + TIMER2) as *mut u32, STAGE_TICKS);
            kick(regs);
        }
        pci::write8(a, LOCK, ENABLE);
        *slot = Some(regs);
        let packed = (1 << 31) | ((a.bus as u32) << 16) | ((a.device as u32) << 8) | a.function as u32;
        ARMED.store(packed, Ordering::Release);
        crate::log_ok!("i6300esb", "Init", "hardware watchdog armed (30 s)");
        Ok(())
    }
    fn remove(&self, _dev: &PciDevice) {
        disarm();
        *REGS.lock() = None;
    }
    fn poll(&self) {
        if let Some(regs) = *REGS.lock() {
            unsafe { kick(regs) }
        }
    }
}
