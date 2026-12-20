//! Interval timers: `setitimer`, `getitimer` and `alarm`.
//!
//! Only `ITIMER_REAL` counts, and it delivers `SIGALRM`. `ITIMER_VIRTUAL` and
//! `ITIMER_PROF` are accepted but never fire, because the kernel does not
//! account CPU time per process. A kernel thread (started the first time a
//! timer is armed) checks the deadlines every 5 ms, so expiry can be up to
//! 5 ms late. Timers are not inherited by `fork` and survive `exec`.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use super::{errno, monotonic_ns};
use crate::sync::IrqMutex;
use crate::{process, scheduler, vmm};

const ITIMER_REAL: u64 = 0;
const SIGALRM: u64 = 14;
const TICK_MS: u64 = 5;

const EAGAIN: i64 = 11;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;

struct Timer {
    pid: u64,
    deadline_ns: u64,
    interval_ns: u64,
}

static TIMERS: IrqMutex<Vec<Timer>> = IrqMutex::new(Vec::new());
static THREAD_STARTED: AtomicBool = AtomicBool::new(false);

fn ensure_thread() -> bool {
    if THREAD_STARTED.load(Ordering::Acquire) {
        return true;
    }
    if THREAD_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return true;
    }
    if scheduler::spawn("itimerd", timer_thread).is_none() {
        THREAD_STARTED.store(false, Ordering::Release);
        return false;
    }
    true
}

fn timer_thread() {
    loop {
        scheduler::sleep_ms(TICK_MS);
        let pids: Vec<u64> = TIMERS.lock().iter().map(|t| t.pid).collect();
        let dead: Vec<u64> = pids.into_iter().filter(|&pid| !process::exists(pid)).collect();
        let now = monotonic_ns();
        let mut due: Vec<u64> = Vec::new();
        {
            let mut timers = TIMERS.lock();
            timers.retain(|t| !dead.contains(&t.pid));
            for timer in timers.iter_mut() {
                if timer.deadline_ns > now {
                    continue;
                }
                due.push(timer.pid);
                if timer.interval_ns > 0 {
                    timer.deadline_ns = timer.deadline_ns.saturating_add(timer.interval_ns);
                    if timer.deadline_ns <= now {
                        timer.deadline_ns = now + timer.interval_ns;
                    }
                } else {
                    timer.deadline_ns = 0;
                }
            }
            timers.retain(|t| t.deadline_ns != 0);
        }
        for pid in due {
            let _ = crate::signal::sys_kill(pid, SIGALRM);
        }
    }
}

/// Reads a `struct timeval` pair at `ptr`; returns (interval_ns, value_ns).
fn read_itimerval(ptr: u64) -> Result<(u64, u64), u64> {
    if ptr == 0 {
        return Ok((0, 0));
    }
    let mut raw = [0u8; 32];
    if !vmm::copy_from_user(&mut raw, ptr) {
        return Err(errno(EFAULT));
    }
    let field = |i: usize| i64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
    let (interval_s, interval_us, value_s, value_us) = (field(0), field(1), field(2), field(3));
    for (seconds, micros) in [(interval_s, interval_us), (value_s, value_us)] {
        if seconds < 0 || !(0..1_000_000).contains(&micros) {
            return Err(errno(EINVAL));
        }
    }
    let to_ns = |s: i64, us: i64| (s as u64).saturating_mul(1_000_000_000).saturating_add(us as u64 * 1000);
    Ok((to_ns(interval_s, interval_us), to_ns(value_s, value_us)))
}

fn write_itimerval(ptr: u64, interval_ns: u64, value_ns: u64) -> u64 {
    let mut raw = [0u8; 32];
    let mut put = |i: usize, ns: u64| {
        raw[i * 16..i * 16 + 8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_le_bytes());
        raw[i * 16 + 8..i * 16 + 16].copy_from_slice(&(((ns % 1_000_000_000) / 1000) as i64).to_le_bytes());
    };
    put(0, interval_ns);
    put(1, value_ns);
    if vmm::copy_to_user(ptr, &raw) { 0 } else { errno(EFAULT) }
}

/// Current (interval, remaining) of `pid`'s real-time timer, in nanoseconds.
fn current(pid: u64, now: u64) -> (u64, u64) {
    TIMERS
        .lock()
        .iter()
        .find(|t| t.pid == pid)
        .map(|t| (t.interval_ns, t.deadline_ns.saturating_sub(now).max(1000)))
        .unwrap_or((0, 0))
}

/// Replaces the timer; returns the previous (interval, remaining).
fn arm(pid: u64, interval_ns: u64, value_ns: u64) -> Result<(u64, u64), u64> {
    let now = monotonic_ns();
    let previous = current(pid, now);
    let mut timers = TIMERS.lock();
    timers.retain(|t| t.pid != pid);
    if value_ns != 0 {
        drop(timers);
        if !ensure_thread() {
            return Err(errno(EAGAIN));
        }
        TIMERS.lock().push(Timer {
            pid,
            deadline_ns: now.saturating_add(value_ns),
            interval_ns,
        });
    }
    Ok(previous)
}

pub fn sys_setitimer(which: u64, new: u64, old: u64) -> u64 {
    if which > 2 {
        return errno(EINVAL);
    }
    let (interval_ns, value_ns) = match read_itimerval(new) {
        Ok(pair) => pair,
        Err(error) => return error,
    };
    if which != ITIMER_REAL {
        // Accepted, never fires (no per-process CPU accounting).
        return if old != 0 { write_itimerval(old, 0, 0) } else { 0 };
    }
    match arm(scheduler::current_id(), interval_ns, value_ns) {
        Ok((old_interval, old_value)) => {
            if old != 0 { write_itimerval(old, old_interval, old_value) } else { 0 }
        }
        Err(error) => error,
    }
}

pub fn sys_getitimer(which: u64, out: u64) -> u64 {
    if which > 2 {
        return errno(EINVAL);
    }
    let (interval, value) = if which == ITIMER_REAL {
        current(scheduler::current_id(), monotonic_ns())
    } else {
        (0, 0)
    };
    write_itimerval(out, interval, value)
}

/// alarm(seconds): returns the seconds left on the previous alarm, rounded up.
pub fn sys_alarm(seconds: u64) -> u64 {
    let seconds = seconds & 0xFFFF_FFFF;
    match arm(scheduler::current_id(), 0, seconds.saturating_mul(1_000_000_000)) {
        Ok((_, remaining)) => remaining.div_ceil(1_000_000_000),
        Err(error) => error,
    }
}

/// A process that exits takes its timer with it.
pub fn process_exit(pid: u64) {
    TIMERS.lock().retain(|t| t.pid != pid);
}