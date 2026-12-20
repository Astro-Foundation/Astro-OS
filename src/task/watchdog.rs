#![allow(dead_code)]

//! Software watchdog.
//!
//! A kernel thread records a heartbeat once per second. The timer interrupt
//! checks that heartbeat on every tick; if the scheduler has stopped running
//! threads for `TIMEOUT_MS`, the system is declared hung and a crash report
//! (with a backtrace of the interrupted context) is shown and saved.
//!
//! This catches a wedged scheduler or a thread stuck with preemption blocked.
//! It cannot fire if interrupts are disabled for good, because the timer is
//! what drives the check.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{log_fail, log_ok, pit, scheduler};

const TIMEOUT_MS: u64 = 15_000;
const HEARTBEAT_MS: u64 = 1_000;

static ENABLED: AtomicBool = AtomicBool::new(false);
static LAST_HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);

pub fn init() {
    LAST_HEARTBEAT_MS.store(pit::uptime_ms(), Ordering::Relaxed);
    if scheduler::spawn("watchdog", heartbeat_thread).is_none() {
        log_fail!("Watchdog", "Init", "Could not start the heartbeat thread");
        return;
    }
    ENABLED.store(true, Ordering::Release);
    log_ok!(
        "Watchdog",
        "Init",
        "Scheduler heartbeat armed ({} s timeout)",
        TIMEOUT_MS / 1000
    );
}

fn heartbeat_thread() {
    loop {
        LAST_HEARTBEAT_MS.store(pit::uptime_ms(), Ordering::Relaxed);
        scheduler::sleep_ms(HEARTBEAT_MS);
    }
}

/// Stops the watchdog from firing (for example around long, deliberate work).
pub fn disable() {
    ENABLED.store(false, Ordering::Release);
}

/// Re-arms the watchdog with a fresh heartbeat.
pub fn enable() {
    LAST_HEARTBEAT_MS.store(pit::uptime_ms(), Ordering::Relaxed);
    ENABLED.store(true, Ordering::Release);
}

/// Called from the timer interrupt on every tick.
pub fn check() {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    let now = pit::uptime_ms();
    let silent_for = now.saturating_sub(LAST_HEARTBEAT_MS.load(Ordering::Relaxed));
    if silent_for > TIMEOUT_MS {
        trigger(silent_for);
    }
}

fn trigger(silent_for: u64) -> ! {
    ENABLED.store(false, Ordering::Release);
    let frame_pointer: u64;
    unsafe {
        core::arch::asm!("mov {}, rbp", out(reg) frame_pointer, options(nomem, nostack, preserves_flags));
    }
    crate::panic_screen::show("WATCHDOG: SYSTEM UNRESPONSIVE", 0xE000_00DD, |w| {
        use core::fmt::Write;
        let _ = writeln!(
            w,
            "The scheduler did not run the heartbeat thread for {} ms.",
            silent_for
        );
        let _ = writeln!(w, "Backtrace below is the context the timer interrupted.");
        let bounds = crate::panic_screen::write_crash_context(w, None);
        crate::panic_screen::write_stack_trace(w, frame_pointer, None, bounds);
    });
}
