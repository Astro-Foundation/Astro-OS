//! QEMU pvpanic (PCI): tells the host that the guest kernel has crashed.
use crate::drivers::pci::{self, PciDevice};
use crate::drivers::registry::{Driver, PciMatch, ProbeError};
use core::{
    ptr,
    sync::atomic::{AtomicPtr, Ordering},
};

const PANICKED: u8 = 1;
static IDS: [PciMatch; 1] = [PciMatch::id(0x1b36, 0x0011)];
static REGISTER: AtomicPtr<u8> = AtomicPtr::new(ptr::null_mut());

pub struct PvPanic;
pub static DRIVER: PvPanic = PvPanic;

impl Driver for PvPanic {
    fn name(&self) -> &'static str {
        "pvpanic"
    }
    fn pci_ids(&self) -> &'static [PciMatch] {
        &IDS
    }
    fn probe(&self, dev: &PciDevice) -> Result<(), ProbeError> {
        if !REGISTER.load(Ordering::Acquire).is_null() {
            return Err(ProbeError::NotSupported);
        }
        let base = pci::bar_memory_base(dev.address, 0)
            .filter(|&b| b != 0)
            .ok_or(ProbeError::Failed("BAR0 is not a memory BAR"))?;
        pci::enable_device(dev.address, false, true, false);
        let register = crate::vmm::map_mmio(base, 1);
        // Reading the register returns the events the device supports.
        if unsafe { ptr::read_volatile(register) } & PANICKED == 0 {
            return Err(ProbeError::Failed("panic event not supported"));
        }
        REGISTER.store(register, Ordering::Release);
        crate::log_ok!("pvpanic", "Init", "host will be notified of kernel panics");
        Ok(())
    }
    fn remove(&self, _dev: &PciDevice) {
        REGISTER.store(ptr::null_mut(), Ordering::Release);
    }
}

pub fn notify() {
    let register = REGISTER.load(Ordering::Acquire);
    if !register.is_null() {
        unsafe { ptr::write_volatile(register, PANICKED) }
    }
}
