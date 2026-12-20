#![allow(dead_code)]

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use crate::interrupts;
use crate::{idt, log_fail, log_ok};

const CHANNEL0_DATA: u16 = 0x40;
const COMMAND: u16 = 0x43;

const BASE_FREQUENCY: u32 = 1_193_182;

const IRQ_LINE: u8 = 0;

static TICKS: AtomicU64 = AtomicU64::new(0);
static HZ: AtomicU64 = AtomicU64::new(0);

/// Once the HPET is up, `uptime_ms` follows it: IRQ0 can run fast or slow
/// (QEMU's PIT ticks ~1.7x fast), but the HPET counter is exact.
static USE_HPET: AtomicBool = AtomicBool::new(false);
/// `pit_ms - hpet_ms` at the moment of the switch, so time never jumps.
static HPET_OFFSET_MS: AtomicI64 = AtomicI64::new(0);

unsafe fn outb(port: u16, val: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack, preserves_flags));
}

pub fn init(hz: u32) {

    let hz = hz.clamp(19, 1000);
    let divisor = (BASE_FREQUENCY / hz).clamp(1, 65535) as u16;

    unsafe {
        outb(COMMAND, 0x36); 
        outb(CHANNEL0_DATA, (divisor & 0xFF) as u8);
        outb(CHANNEL0_DATA, (divisor >> 8) as u8);
    }

    HZ.store(hz as u64, Ordering::Relaxed);
    TICKS.store(0, Ordering::Relaxed);

    idt::register_irq(IRQ_LINE, on_tick);
    interrupts::unmask_isa_irq(IRQ_LINE);

    log_ok!(
        "PIT",
        "Init",
        "Channel 0 programmed for {} Hz (divisor {}), IRQ0 registered and unmasked",
        hz,
        divisor
    );
}

fn on_tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);

    crate::scheduler::tick();
    crate::watchdog::check();
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

pub fn frequency_hz() -> u64 {
    HZ.load(Ordering::Relaxed)
}

fn tick_uptime_ms() -> u64 {
    let hz = frequency_hz();
    if hz == 0 {
        return 0;
    }
    ticks() * 1000 / hz
}

/// Switches `uptime_ms` (and so every sleep and timeout) to the HPET.
/// Does nothing if there is no HPET.
pub fn use_hpet_clock() {
    if !crate::hpet::is_available() {
        return;
    }
    let hpet_ms = (crate::hpet::now_ns() / 1_000_000) as i64;
    HPET_OFFSET_MS.store(tick_uptime_ms() as i64 - hpet_ms, Ordering::Relaxed);
    USE_HPET.store(true, Ordering::Release);
    log_ok!("PIT", "Clock", "Uptime now follows the HPET (the PIT tick count is only used for scheduling slices)");
}

pub fn uptime_ms() -> u64 {
    if USE_HPET.load(Ordering::Acquire) {
        let hpet_ms = (crate::hpet::now_ns() / 1_000_000) as i64;
        return (hpet_ms + HPET_OFFSET_MS.load(Ordering::Relaxed)).max(0) as u64;
    }
    tick_uptime_ms()
}

pub fn self_test() {
    let hz = frequency_hz();
    if hz == 0 {
        log_fail!("PIT", "SelfTest", "Timer not initialized");
        return;
    }

    let start = ticks();
    let target_ticks = (hz / 20).max(1); 
    let deadline = start + target_ticks;

    let tsc_start = rdtsc();

    let tsc_timeout = 1u64 << 33;

    while ticks() < deadline {
        unsafe { core::arch::asm!("pause", options(nomem, nostack)) };
        if rdtsc().wrapping_sub(tsc_start) > tsc_timeout {
            log_fail!(
                "PIT",
                "SelfTest",
                "No timer interrupts after ~{} TSC cycles -- IRQ0 is not reaching the handler \
                 (common on UEFI-only hardware that never programmed the legacy PIC; this kernel \
                 has no IOAPIC support yet, so the timer and any other legacy-IRQ device will be \
                 unusable on this machine)",
                tsc_timeout
            );
            return;
        }
    }

    log_ok!(
        "PIT",
        "SelfTest",
        "{} timer interrupts observed via IRQ0 in {}ms (uptime {}ms)",
        ticks() - start,
        (ticks() - start) * 1000 / hz,
        uptime_ms()
    );
}

fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}