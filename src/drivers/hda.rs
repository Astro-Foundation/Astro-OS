//! Intel High Definition Audio controller link initialization.
use crate::drivers::pci;
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
static READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Reset the HDA link and report codecs advertised in STATESTS. The codec DMA
/// command and stream engines are left for a later PCM engine implementation.
pub fn init() {
    let devices = pci::find_class(0x04, 0x03);
    for dev in devices {
        let Some(base) = pci::bar_memory_base(dev.address, 0) else {
            continue;
        };
        if base == 0 {
            continue;
        }
        pci::enable_device(dev.address, false, true, true);
        let mmio = crate::vmm::map_mmio(base, 0x1000);
        unsafe {
            let gctl = mmio.add(0x08).cast::<u32>();
            ptr::write_volatile(gctl, ptr::read_volatile(gctl) & !1);
            let deadline = crate::clock::Deadline::after_ms(100);
            while ptr::read_volatile(gctl) & 1 != 0 {
                if deadline.expired() {
                    crate::log_fail!("Intel HDA", "Init", "controller reset did not assert");
                    return;
                }
                core::hint::spin_loop()
            }
            ptr::write_volatile(gctl, ptr::read_volatile(gctl) | 1);
            let deadline = crate::clock::Deadline::after_ms(100);
            while ptr::read_volatile(gctl) & 1 == 0 {
                if deadline.expired() {
                    crate::log_fail!("Intel HDA", "Init", "controller reset timed out");
                    return;
                }
                core::hint::spin_loop()
            }
            fence(Ordering::SeqCst);
            let codecs = ptr::read_volatile(mmio.add(0x0e).cast::<u16>());
            crate::drivers::registry::claim(dev.address, "intel-hda");
            READY.store(true, Ordering::Release);
            crate::log_ok!(
                "Intel HDA",
                "Init",
                "HDA controller reset; codec presence mask {:#06x}",
                codecs
            );
            return;
        }
    }
    crate::log_ok!("Intel HDA", "Init", "No Intel HDA PCI controller found")
}
pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}
