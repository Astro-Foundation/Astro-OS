#![allow(dead_code)]

//! CPU hardening: NX, write-protect, SMEP, SMAP and UMIP.
//!
//! * **NX** (EFER.NXE): data pages cannot be executed.
//! * **WP** (CR0.WP): read-only pages stay read-only for the kernel too.
//! * **SMEP** (CR4.SMEP): the kernel cannot execute user-space pages.
//! * **SMAP** (CR4.SMAP): the kernel cannot read or write user-space pages
//!   unless RFLAGS.AC is set (`stac`/`clac`). All kernel access to user memory
//!   goes through `vmm::copy_from_user` / `copy_to_user`, which walk the page
//!   tables and use the kernel's physical-memory mapping, so they are not
//!   affected. Code that really must touch a user address directly has to be
//!   wrapped in [`with_user_access`].
//! * **UMIP** (CR4.UMIP): user code cannot run SGDT/SIDT/SLDT/SMSW/STR.

use core::arch::x86_64::{__cpuid, __cpuid_count};
use core::sync::atomic::{AtomicBool, Ordering};

use crate::{log_busy, log_fail, log_ok};

const CR0_WP: u64 = 1 << 16;
const CR4_UMIP: u64 = 1 << 11;
const CR4_SMEP: u64 = 1 << 20;
const CR4_SMAP: u64 = 1 << 21;
const EFER_NXE: u64 = 1 << 11;
const MSR_EFER: u32 = 0xC000_0080;
const RFLAGS_AC: u64 = 1 << 18;

static NX_ON: AtomicBool = AtomicBool::new(false);
static SMEP_ON: AtomicBool = AtomicBool::new(false);
static SMAP_ON: AtomicBool = AtomicBool::new(false);
static UMIP_ON: AtomicBool = AtomicBool::new(false);

unsafe fn read_cr0() -> u64 {
    let value: u64;
    core::arch::asm!("mov {}, cr0", out(reg) value, options(nomem, nostack, preserves_flags));
    value
}

unsafe fn write_cr0(value: u64) {
    core::arch::asm!("mov cr0, {}", in(reg) value, options(nomem, nostack, preserves_flags));
}

unsafe fn read_cr4() -> u64 {
    let value: u64;
    core::arch::asm!("mov {}, cr4", out(reg) value, options(nomem, nostack, preserves_flags));
    value
}

unsafe fn write_cr4(value: u64) {
    core::arch::asm!("mov cr4, {}", in(reg) value, options(nomem, nostack, preserves_flags));
}

unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    core::arch::asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    ((hi as u64) << 32) | lo as u64
}

unsafe fn wrmsr(msr: u32, value: u64) {
    core::arch::asm!(
        "wrmsr",
        in("ecx") msr,
        in("eax") value as u32,
        in("edx") (value >> 32) as u32,
        options(nomem, nostack, preserves_flags),
    );
}

fn rflags() -> u64 {
    let flags: u64;
    unsafe { core::arch::asm!("pushfq; pop {}", out(reg) flags, options(preserves_flags)) };
    flags
}

fn state(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "unsupported"
    }
}

/// Enables every protection the CPU supports. Call once, early on the boot CPU.
pub fn init() {
    let max_basic = __cpuid(0).eax;
    let (smep, smap, umip) = if max_basic >= 7 {
        let leaf = __cpuid_count(7, 0);
        (
            leaf.ebx & (1 << 7) != 0,
            leaf.ebx & (1 << 20) != 0,
            leaf.ecx & (1 << 2) != 0,
        )
    } else {
        (false, false, false)
    };
    let nx = __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).edx & (1 << 20) != 0;

    unsafe {
        write_cr0(read_cr0() | CR0_WP);
        if nx {
            wrmsr(MSR_EFER, rdmsr(MSR_EFER) | EFER_NXE);
        }
        let mut cr4 = read_cr4();
        if smep {
            cr4 |= CR4_SMEP;
        }
        if smap {
            cr4 |= CR4_SMAP;
        }
        if umip {
            cr4 |= CR4_UMIP;
        }
        write_cr4(cr4);
    }

    NX_ON.store(nx, Ordering::Release);
    SMEP_ON.store(smep, Ordering::Release);
    SMAP_ON.store(smap, Ordering::Release);
    UMIP_ON.store(umip, Ordering::Release);

    if nx && smep && smap {
        log_ok!(
            "CPU",
            "Protect",
            "NX, SMEP, SMAP and write-protect enabled (UMIP {})",
            state(umip)
        );
    } else {
        log_busy!(
            "CPU",
            "Protect",
            "Partial hardening: NX {}, SMEP {}, SMAP {}, UMIP {}",
            state(nx),
            state(smep),
            state(smap),
            state(umip)
        );
    }
}

pub fn nx_enabled() -> bool {
    NX_ON.load(Ordering::Acquire)
}

pub fn smep_enabled() -> bool {
    SMEP_ON.load(Ordering::Acquire)
}

pub fn smap_enabled() -> bool {
    SMAP_ON.load(Ordering::Acquire)
}

/// Runs `f` with kernel access to user pages allowed (RFLAGS.AC set).
///
/// Only for code that dereferences a user address directly. Prefer
/// `vmm::copy_from_user` / `copy_to_user`, which never need this. Without SMAP
/// support this just calls `f`.
pub fn with_user_access<R>(f: impl FnOnce() -> R) -> R {
    if smap_enabled() {
        // No `nomem`: the memory accesses inside `f` must not move across these.
        unsafe { core::arch::asm!("stac", options(nostack)) };
        let result = f();
        unsafe { core::arch::asm!("clac", options(nostack)) };
        result
    } else {
        f()
    }
}

/// Verifies that the control bits stuck and that `stac`/`clac` work.
pub fn self_test() {
    let (cr0, cr4, efer) = unsafe { (read_cr0(), read_cr4(), rdmsr(MSR_EFER)) };
    let mut problems = 0;
    let mut check = |name: &str, expected: bool, actual: bool| {
        if expected != actual {
            problems += 1;
            log_fail!("CPU", "SelfTest", "{} expected {} but is {}", name, expected, actual);
        }
    };
    check("CR0.WP", true, cr0 & CR0_WP != 0);
    check("EFER.NXE", nx_enabled(), efer & EFER_NXE != 0);
    check("CR4.SMEP", smep_enabled(), cr4 & CR4_SMEP != 0);
    check("CR4.SMAP", smap_enabled(), cr4 & CR4_SMAP != 0);
    check("CR4.UMIP", UMIP_ON.load(Ordering::Acquire), cr4 & CR4_UMIP != 0);

    if smap_enabled() {
        let before = rflags() & RFLAGS_AC != 0;
        let during = with_user_access(|| rflags() & RFLAGS_AC != 0);
        let after = rflags() & RFLAGS_AC != 0;
        check("RFLAGS.AC before stac", false, before);
        check("RFLAGS.AC after stac", true, during);
        check("RFLAGS.AC after clac", false, after);
    }

    if problems == 0 {
        log_ok!("CPU", "SelfTest", "Protection bits verified (CR0/CR4/EFER, stac/clac)");
    }
}
