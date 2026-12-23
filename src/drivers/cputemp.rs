//! CPU temperature from the on-die sensor: Intel Core (per core, MSR) and AMD
//! Zen (package, over SMN). Shown in /proc/cputemp. Not available in a VM.
use crate::drivers::pci::{self, PciAddress};
use core::arch::x86_64::__cpuid;
use spin::Mutex;

/// The SMN index/data pair must not be used by two readers at once.
static SMN: Mutex<()> = Mutex::new(());

unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    core::arch::asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    ((hi as u64) << 32) | lo as u64
}

/// Degrees Celsius of the current CPU, or `None` if there is no usable sensor.
pub fn read() -> Option<i32> {
    let v = __cpuid(0);
    let id = __cpuid(1);
    if id.ecx & (1 << 31) != 0 {
        return None; // hypervisor
    }
    let base = (id.eax >> 8) & 0xf;
    let family = if base == 0xf { base + ((id.eax >> 20) & 0xff) } else { base };
    let model = ((id.eax >> 4) & 0xf) | ((id.eax >> 12) & 0xf0);
    match v.ebx {
        // "Genu"ineIntel, Nehalem or newer with a digital thermal sensor.
        0x756e_6547 if family == 6 && model >= 0x1a && v.eax >= 6 && __cpuid(6).eax & 1 != 0 => {
            let status = unsafe { rdmsr(0x19c) };
            if status & (1 << 31) == 0 {
                return None;
            }
            let target = unsafe { rdmsr(0x1a2) };
            Some(((target >> 16) & 0xff) as i32 - ((status >> 16) & 0x7f) as i32)
        }
        // "Auth"enticAMD, family 17h or newer.
        0x6874_7541 if family >= 0x17 => {
            let root = PciAddress { bus: 0, device: 0, function: 0 };
            if pci::read16(root, 0) != 0x1022 {
                return None;
            }
            let _guard = SMN.lock();
            pci::write32(root, 0x60, 0x0005_9800);
            let raw = pci::read32(root, 0x64);
            let mut celsius = (raw >> 21) as i32 / 8;
            if raw & (1 << 19) != 0 {
                celsius -= 49;
            }
            (raw != 0 && raw != u32::MAX).then_some(celsius)
        }
        _ => None,
    }
}
