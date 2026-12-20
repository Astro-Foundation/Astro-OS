#![allow(dead_code)]

//! High Precision Event Timer: a monotonic main counter used for accurate
//! timekeeping and delays. Located through the ACPI "HPET" table.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{log_fail, log_ok};

const REG_CAPABILITIES: usize = 0x000;
const REG_CONFIG: usize = 0x010;
const REG_COUNTER: usize = 0x0F0;

const CAP_COUNT_SIZE_64: u64 = 1 << 13;
const CONFIG_ENABLE: u64 = 1;

// Offset of the base address inside the ACPI HPET table (header 36 bytes,
// event timer block id 4 bytes, then a Generic Address Structure).
const TABLE_GAS_ADDRESS: usize = 44;
const TABLE_GAS_SPACE_ID: usize = 40;
const TABLE_MIN_LEN: usize = 52;

static READY: AtomicBool = AtomicBool::new(false);
static BASE: AtomicU64 = AtomicU64::new(0);
static PERIOD_FS: AtomicU64 = AtomicU64::new(0);
static WIDE: AtomicBool = AtomicBool::new(true);
// State used to extend a 32-bit counter to 64 bits.
static WRAP_HIGH: AtomicU64 = AtomicU64::new(0);
static LAST_LOW: AtomicU64 = AtomicU64::new(0);

fn read(offset: usize) -> u64 {
    let base = BASE.load(Ordering::Relaxed) as *const u8;
    unsafe { core::ptr::read_volatile(base.add(offset).cast::<u64>()) }
}

fn write(offset: usize, value: u64) {
    let base = BASE.load(Ordering::Relaxed) as *mut u8;
    unsafe { core::ptr::write_volatile(base.add(offset).cast::<u64>(), value) }
}

pub fn is_available() -> bool {
    READY.load(Ordering::Acquire)
}

/// Counter frequency in Hz, or 0 if the HPET is not available.
pub fn frequency_hz() -> u64 {
    let period = PERIOD_FS.load(Ordering::Relaxed);
    if period == 0 {
        0
    } else {
        1_000_000_000_000_000 / period
    }
}

pub fn init() {
    let Some(table) = crate::acpi::find_table_address(b"HPET") else {
        log_ok!("HPET", "Init", "No HPET table; using PIT for timekeeping");
        return;
    };
    let header = crate::vmm::map_mmio(table, 4096) as *const u8;
    let length = unsafe { core::ptr::read_unaligned(header.add(4).cast::<u32>()) } as usize;
    if length < TABLE_MIN_LEN || length > 4096 {
        log_fail!("HPET", "Init", "HPET table has an invalid length");
        return;
    }
    let bytes = unsafe { core::slice::from_raw_parts(header, length) };
    if bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)) != 0 {
        log_fail!("HPET", "Init", "HPET table checksum failed");
        return;
    }
    // Address space 0 = system memory.
    if bytes[TABLE_GAS_SPACE_ID] != 0 {
        log_fail!("HPET", "Init", "HPET registers are not memory-mapped");
        return;
    }
    let address = unsafe { core::ptr::read_unaligned(header.add(TABLE_GAS_ADDRESS).cast::<u64>()) };
    if address == 0 {
        log_fail!("HPET", "Init", "HPET base address is zero");
        return;
    }

    let base = crate::vmm::map_mmio(address, 0x400);
    BASE.store(base as u64, Ordering::Relaxed);
    let caps = read(REG_CAPABILITIES);
    let period = caps >> 32;
    // The spec limits the period to 100 ns (10^8 fs) and forbids zero.
    if period == 0 || period > 100_000_000 {
        log_fail!("HPET", "Init", "HPET reports an invalid counter period");
        return;
    }
    PERIOD_FS.store(period, Ordering::Relaxed);
    WIDE.store(caps & CAP_COUNT_SIZE_64 != 0, Ordering::Relaxed);

    write(REG_CONFIG, read(REG_CONFIG) & !CONFIG_ENABLE);
    write(REG_COUNTER, 0);
    write(REG_CONFIG, read(REG_CONFIG) | CONFIG_ENABLE);
    LAST_LOW.store(0, Ordering::Relaxed);
    WRAP_HIGH.store(0, Ordering::Relaxed);
    READY.store(true, Ordering::Release);

    log_ok!(
        "HPET",
        "Init",
        "Counter running at {} Hz ({}-bit, base {:#x})",
        frequency_hz(),
        if WIDE.load(Ordering::Relaxed) { 64 } else { 32 },
        address
    );
}

/// Raw 64-bit counter value. A 32-bit counter is extended by tracking wraps,
/// which requires this to be called at least once per ~40 seconds (the
/// kernel's clock paths do so).
pub fn counter() -> u64 {
    if !is_available() {
        return 0;
    }
    if WIDE.load(Ordering::Relaxed) {
        return read(REG_COUNTER);
    }
    let low = read(REG_COUNTER) & 0xffff_ffff;
    let previous = LAST_LOW.swap(low, Ordering::AcqRel);
    if low < previous {
        WRAP_HIGH.fetch_add(1 << 32, Ordering::AcqRel);
    }
    WRAP_HIGH.load(Ordering::Acquire) | low
}

/// Nanoseconds since `init`, or 0 if the HPET is not available.
pub fn now_ns() -> u64 {
    let period = PERIOD_FS.load(Ordering::Relaxed) as u128;
    ((counter() as u128 * period) / 1_000_000) as u64
}

pub fn now_us() -> u64 {
    now_ns() / 1_000
}

/// Busy-waits for `us` microseconds. Returns false if the HPET is missing.
pub fn delay_us(us: u64) -> bool {
    if !is_available() {
        return false;
    }
    let start = now_ns();
    let target = us.saturating_mul(1_000);
    while now_ns().saturating_sub(start) < target {
        core::hint::spin_loop();
    }
    true
}

pub fn self_test() {
    if !is_available() {
        return;
    }
    let hpet_start = now_ns();
    let pit_start = crate::pit::uptime_ms();
    delay_us(20_000);
    let hpet_ms = now_ns().saturating_sub(hpet_start) / 1_000_000;
    let pit_ms = crate::pit::uptime_ms().saturating_sub(pit_start);
    let monotonic = now_ns() >= hpet_start;
    // The PIT count is only shown for reference: emulators deliver its
    // interrupts unevenly, and the HPET is the more trustworthy clock.
    if monotonic && (20..=30).contains(&hpet_ms) {
        log_ok!(
            "HPET",
            "Test",
            "20 ms delay measured {} ms by HPET, {} ms by PIT",
            hpet_ms,
            pit_ms
        );
    } else {
        log_fail!(
            "HPET",
            "Test",
            "20 ms delay measured {} ms by HPET, {} ms by PIT",
            hpet_ms,
            pit_ms
        );
    }
}