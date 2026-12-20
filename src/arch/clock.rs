#![allow(dead_code)]

//! Interrupt-independent monotonic clock based on the TSC.
//!
//! `pit::uptime_ms()` only advances while timer interrupts are delivered, so a
//! device timeout built on it never expires with interrupts off (for example
//! while the panic screen saves a crash report). The TSC keeps counting, so
//! deadlines built here always expire.
//!
//! The TSC frequency is measured once at boot against the HPET, CPUID leaf
//! 0x15 or the PIT, whichever is available first. Until then (or if
//! calibration fails) deadlines fall back to the PIT clock.

use core::arch::x86_64::{__cpuid, _rdtsc};
use core::sync::atomic::{AtomicU64, Ordering};

use crate::{log_busy, log_ok, pit};

static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static BOOT_TSC: AtomicU64 = AtomicU64::new(0);

const MIN_HZ: u64 = 100_000_000;
const MAX_HZ: u64 = 10_000_000_000;

pub fn rdtsc() -> u64 {
    unsafe { _rdtsc() }
}

pub fn is_calibrated() -> bool {
    TSC_HZ.load(Ordering::Relaxed) != 0
}

pub fn frequency_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed)
}

/// Microseconds since calibration (0 before it).
pub fn now_us() -> u64 {
    let hz = frequency_hz();
    if hz == 0 {
        return 0;
    }
    let elapsed = rdtsc().saturating_sub(BOOT_TSC.load(Ordering::Relaxed));
    (elapsed as u128 * 1_000_000 / hz as u128) as u64
}

fn ticks_for_ms(ms: u64) -> u64 {
    (ms as u128 * frequency_hz() as u128 / 1000).min(u64::MAX as u128) as u64
}

/// A point in the future. Uses the TSC when calibrated, otherwise the PIT.
#[derive(Clone, Copy)]
pub struct Deadline {
    tsc_end: u64,
    pit_end_ms: u64,
    use_tsc: bool,
}

impl Deadline {
    pub fn after_ms(ms: u64) -> Self {
        let use_tsc = is_calibrated();
        Self {
            tsc_end: rdtsc().saturating_add(if use_tsc { ticks_for_ms(ms) } else { 0 }),
            pit_end_ms: pit::uptime_ms().saturating_add(ms),
            use_tsc,
        }
    }

    pub fn expired(&self) -> bool {
        if self.use_tsc {
            rdtsc() >= self.tsc_end
        } else {
            pit::uptime_ms() >= self.pit_end_ms
        }
    }
}

/// Polls `condition` until it is true or `timeout_ms` has passed. The
/// condition is checked once more after expiry, so a result that arrives right
/// at the deadline is not lost.
pub fn spin_until(timeout_ms: u64, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Deadline::after_ms(timeout_ms);
    loop {
        if condition() {
            return true;
        }
        if deadline.expired() {
            return condition();
        }
        core::hint::spin_loop();
    }
}

/// CPUID leaf 0x15: TSC = crystal Hz * numerator / denominator.
fn cpuid_frequency() -> Option<u64> {
    if __cpuid(0).eax < 0x15 {
        return None;
    }
    let leaf = __cpuid(0x15);
    if leaf.eax == 0 || leaf.ebx == 0 || leaf.ecx == 0 {
        return None;
    }
    Some(leaf.ecx as u64 * leaf.ebx as u64 / leaf.eax as u64)
}

/// Measures TSC ticks across 10 ms of HPET time.
fn hpet_frequency() -> Option<u64> {
    if !crate::hpet::is_available() {
        return None;
    }
    let start_ns = crate::hpet::now_ns();
    let start_tsc = rdtsc();
    while crate::hpet::now_ns().saturating_sub(start_ns) < 10_000_000 {
        core::hint::spin_loop();
    }
    let elapsed_ns = crate::hpet::now_ns().saturating_sub(start_ns);
    let elapsed_tsc = rdtsc().saturating_sub(start_tsc);
    (elapsed_ns != 0).then(|| (elapsed_tsc as u128 * 1_000_000_000 / elapsed_ns as u128) as u64)
}

/// Measures TSC ticks across 20 PIT ticks. Needs interrupts enabled; the spin
/// count is bounded so a stopped timer cannot hang boot.
fn pit_frequency() -> Option<u64> {
    let hz = pit::frequency_hz();
    if hz == 0 {
        return None;
    }
    let wanted_ticks = (hz * 20 / 1000).max(2);
    let mut spins = 2_000_000_000u64;
    let first = pit::ticks();
    while pit::ticks() == first {
        spins -= 1;
        if spins == 0 {
            return None;
        }
    }
    let start_ticks = pit::ticks();
    let start_tsc = rdtsc();
    while pit::ticks().saturating_sub(start_ticks) < wanted_ticks {
        spins -= 1;
        if spins == 0 {
            return None;
        }
    }
    let elapsed_ticks = pit::ticks().saturating_sub(start_ticks);
    let elapsed_tsc = rdtsc().saturating_sub(start_tsc);
    Some((elapsed_tsc as u128 * hz as u128 / elapsed_ticks as u128) as u64)
}

pub fn init() {
    let sources: [(&str, fn() -> Option<u64>); 3] = [
        ("HPET", hpet_frequency),
        ("CPUID 0x15", cpuid_frequency),
        ("PIT", pit_frequency),
    ];
    for (name, measure) in sources {
        let Some(hz) = measure().filter(|hz| (MIN_HZ..=MAX_HZ).contains(hz)) else {
            continue;
        };
        BOOT_TSC.store(rdtsc(), Ordering::Relaxed);
        TSC_HZ.store(hz, Ordering::Release);
        let invariant = __cpuid(0x8000_0000).eax >= 0x8000_0007
            && __cpuid(0x8000_0007).edx & (1 << 8) != 0;
        log_ok!(
            "Clock",
            "Init",
            "TSC calibrated at {} MHz via {} (invariant: {}); disk timeouts no longer depend on interrupts",
            hz / 1_000_000,
            name,
            if invariant { "yes" } else { "no" }
        );
        return;
    }
    log_busy!(
        "Clock",
        "Init",
        "Could not calibrate the TSC; device timeouts keep using the PIT clock"
    );
}

pub fn self_test() {
    if !is_calibrated() {
        return;
    }
    let pit_start = pit::uptime_ms();
    let tsc_start = now_us();
    let deadline = Deadline::after_ms(20);
    while !deadline.expired() {
        core::hint::spin_loop();
    }
    let tsc_ms = (now_us().saturating_sub(tsc_start)) / 1000;
    let pit_ms = pit::uptime_ms().saturating_sub(pit_start);
    if (20..=30).contains(&tsc_ms) {
        log_ok!("Clock", "Test", "20 ms deadline measured {} ms by TSC, {} ms by PIT", tsc_ms, pit_ms);
    } else {
        crate::log_fail!("Clock", "Test", "20 ms deadline measured {} ms by TSC, {} ms by PIT", tsc_ms, pit_ms);
    }
}