//! `futex(2)`: the wait/wake primitive behind userspace mutexes, condition
//! variables and semaphores.
//!
//! Waiters are keyed by (address space, user address), which is what
//! `FUTEX_PRIVATE_FLAG` means; processes do not share memory yet, so private and
//! shared futexes behave the same. A waiter registers itself *before* it checks
//! the futex word, so a wake that arrives in between is never lost. Waiting is
//! done by sleeping 1 ms at a time, like the other blocking calls.
//!
//! Supported: WAIT, WAKE, WAIT_BITSET, WAKE_BITSET, REQUEUE, CMP_REQUEUE and
//! WAKE_OP. Priority-inheritance futexes return `ENOSYS`.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::{errno, monotonic_ns, realtime_ns};
use crate::sync::IrqMutex;
use crate::{scheduler, vmm};

const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const FUTEX_REQUEUE: u64 = 3;
const FUTEX_CMP_REQUEUE: u64 = 4;
const FUTEX_WAKE_OP: u64 = 5;
const FUTEX_WAIT_BITSET: u64 = 9;
const FUTEX_WAKE_BITSET: u64 = 10;
const FUTEX_PRIVATE_FLAG: u64 = 128;
const FUTEX_CLOCK_REALTIME: u64 = 256;

const EAGAIN: i64 = 11;
const EFAULT: i64 = 14;
const EINTR: i64 = 4;
const EINVAL: i64 = 22;
const ESRCH: i64 = 3;
const ENOSYS: i64 = 38;
const ETIMEDOUT: i64 = 110;

struct Waiter {
    id: u64,
    pid: u64,
    space: u64,
    addr: u64,
    bitset: u32,
    woken: bool,
}

struct RobustHead { tid: u64, head: u64 }
static ROBUST: IrqMutex<Vec<RobustHead>> = IrqMutex::new(Vec::new());

static WAITERS: IrqMutex<Vec<Waiter>> = IrqMutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn read_word(addr: u64) -> Result<u32, u64> {
    let mut raw = [0u8; 4];
    if !vmm::copy_from_user(&mut raw, addr) {
        return Err(errno(EFAULT));
    }
    Ok(u32::from_le_bytes(raw))
}

/// Reads a `struct timespec` and returns it in nanoseconds (None for NULL).
fn read_timeout(ptr: u64) -> Result<Option<u64>, u64> {
    if ptr == 0 {
        return Ok(None);
    }
    let mut raw = [0u8; 16];
    if !vmm::copy_from_user(&mut raw, ptr) {
        return Err(errno(EFAULT));
    }
    let seconds = i64::from_le_bytes(raw[..8].try_into().unwrap());
    let nanos = i64::from_le_bytes(raw[8..].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return Err(errno(EINVAL));
    }
    Ok(Some((seconds as u64).saturating_mul(1_000_000_000).saturating_add(nanos as u64)))
}

/// Ends a wait: success if the waiter was woken in the meantime, `err` otherwise.
fn finish(id: u64, err: i64) -> u64 {
    let mut waiters = WAITERS.lock();
    match waiters.iter().position(|w| w.id == id) {
        Some(index) => {
            let woken = waiters[index].woken;
            waiters.swap_remove(index);
            if woken { 0 } else { errno(err) }
        }
        None => 0,
    }
}

fn wait(addr: u64, expected: u32, bitset: u32, deadline: Option<u64>) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    WAITERS.lock().push(Waiter {
        id,
        pid: scheduler::current_id(),
        space: vmm::current_cr3(),
        addr,
        bitset,
        woken: false,
    });
    // Register first, then check the word: a wake after this point finds us.
    match read_word(addr) {
        Ok(value) if value == expected => {}
        Ok(_) => return finish(id, EAGAIN),
        Err(error) => {
            finish(id, EFAULT);
            return error;
        }
    }
    loop {
        {
            let mut waiters = WAITERS.lock();
            match waiters.iter().position(|w| w.id == id) {
                Some(index) if waiters[index].woken => {
                    waiters.swap_remove(index);
                    return 0;
                }
                Some(_) => {}
                None => return 0,
            }
        }
        if crate::signal::interrupted() {
            return finish(id, EINTR);
        }
        if deadline.is_some_and(|limit| monotonic_ns() >= limit) {
            return finish(id, ETIMEDOUT);
        }
        scheduler::sleep_ms(1);
    }
}

fn wake(space: u64, addr: u64, count: i32, bitset: u32) -> u64 {
    let mut woken = 0u64;
    let mut waiters = WAITERS.lock();
    for waiter in waiters.iter_mut() {
        if woken >= count.max(0) as u64 {
            break;
        }
        if waiter.space == space && waiter.addr == addr && !waiter.woken && waiter.bitset & bitset != 0 {
            waiter.woken = true;
            woken += 1;
        }
    }
    woken
}

/// Completes Linux clear-child-tid on thread exit and wakes one joiner.
pub fn clear_child_tid(addr: u64) {
    if addr == 0 { return; }
    let zero = 0u32.to_ne_bytes();
    if crate::vmm::copy_to_user(addr, &zero) {
        let _ = wake(crate::vmm::current_cr3(), addr, 1, 0xffff_ffff);
    }
}

/// Moves up to `limit` waiters from `from` to `to`; returns how many moved.
fn requeue(space: u64, from: u64, to: u64, limit: i32) -> u64 {
    let mut moved = 0u64;
    let mut waiters = WAITERS.lock();
    for waiter in waiters.iter_mut() {
        if moved >= limit.max(0) as u64 {
            break;
        }
        if waiter.space == space && waiter.addr == from && !waiter.woken {
            waiter.addr = to;
            moved += 1;
        }
    }
    moved
}

fn sign_extend_12(value: u32) -> i32 {
    ((value << 20) as i32) >> 20
}

fn wake_op(space: u64, addr: u64, wake_one: i32, addr2: u64, wake_two: i32, encoded: u32) -> u64 {
    let mut op = (encoded >> 28) & 0xf;
    let cmp = (encoded >> 24) & 0xf;
    let mut oparg = sign_extend_12((encoded >> 12) & 0xfff);
    let cmparg = sign_extend_12(encoded & 0xfff);
    if op & 8 != 0 {
        oparg = 1i32.wrapping_shl(oparg as u32 & 31);
        op &= 7;
    }
    let old = match read_word(addr2) {
        Ok(value) => value as i32,
        Err(error) => return error,
    };
    let new = match op {
        0 => oparg,
        1 => old.wrapping_add(oparg),
        2 => old | oparg,
        3 => old & !oparg,
        4 => old ^ oparg,
        _ => return errno(ENOSYS),
    };
    if !vmm::copy_to_user(addr2, &(new as u32).to_le_bytes()) {
        return errno(EFAULT);
    }
    let mut woken = wake(space, addr, wake_one, !0);
    let condition = match cmp {
        0 => old == cmparg,
        1 => old != cmparg,
        2 => old < cmparg,
        3 => old <= cmparg,
        4 => old > cmparg,
        5 => old >= cmparg,
        _ => return errno(ENOSYS),
    };
    if condition {
        woken += wake(space, addr2, wake_two, !0);
    }
    woken
}

pub fn sys_futex(uaddr: u64, op: u64, val: u64, timeout: u64, uaddr2: u64, val3: u64) -> u64 {
    let op = op & 0xFFFF_FFFF;
    let command = op & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);
    if uaddr & 3 != 0 {
        return errno(EINVAL);
    }
    let space = vmm::current_cr3();
    match command {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let (bitset, absolute) = if command == FUTEX_WAIT_BITSET {
                let mask = val3 as u32;
                if mask == 0 {
                    return errno(EINVAL);
                }
                (mask, true)
            } else {
                (!0u32, false)
            };
            let deadline = match read_timeout(timeout) {
                Ok(None) => None,
                Ok(Some(nanos)) => {
                    let now = monotonic_ns();
                    Some(if !absolute {
                        now.saturating_add(nanos)
                    } else if op & FUTEX_CLOCK_REALTIME != 0 {
                        match realtime_ns() {
                            Some(real) => now.saturating_add(nanos.saturating_sub(real)),
                            None => return errno(EINVAL),
                        }
                    } else {
                        nanos
                    })
                }
                Err(error) => return error,
            };
            wait(uaddr, val as u32, bitset, deadline)
        }
        FUTEX_WAKE => {
            if (val as i32) < 0 {
                return errno(EINVAL);
            }
            wake(space, uaddr, val as i32, !0)
        }
        FUTEX_WAKE_BITSET => {
            if (val as i32) < 0 || val3 as u32 == 0 {
                return errno(EINVAL);
            }
            wake(space, uaddr, val as i32, val3 as u32)
        }
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            if uaddr2 & 3 != 0 || (val as i32) < 0 || (timeout as i32) < 0 {
                return errno(EINVAL);
            }
            if command == FUTEX_CMP_REQUEUE {
                match read_word(uaddr) {
                    Ok(value) if value == val3 as u32 => {}
                    Ok(_) => return errno(EAGAIN),
                    Err(error) => return error,
                }
            }
            let woken = wake(space, uaddr, val as i32, !0);
            woken + requeue(space, uaddr, uaddr2, timeout as i32)
        }
        FUTEX_WAKE_OP => {
            if uaddr2 & 3 != 0 || (val as i32) < 0 || (timeout as i32) < 0 {
                return errno(EINVAL);
            }
            wake_op(space, uaddr, val as i32, uaddr2, timeout as i32, val3 as u32)
        }
        _ => errno(ENOSYS),
    }
}

/// A process that exits (or is killed) cannot still be waiting.
pub fn process_exit(pid: u64) {
    WAITERS.lock().retain(|w| w.pid != pid);
}

pub fn sys_set_robust_list(head: u64, len: u64) -> u64 {
    if len != 24 || head == 0 || !vmm::validate_user_range(head, 24, false) { return errno(EINVAL); }
    let tid = scheduler::current_tid();
    let mut list = ROBUST.lock();
    list.retain(|entry| entry.tid != tid);
    list.push(RobustHead { tid, head });
    0
}

pub fn sys_get_robust_list(tid: u64, head_out: u64, len_out: u64) -> u64 {
    let target = if tid == 0 { scheduler::current_tid() } else { tid };
    let Some(head) = ROBUST.lock().iter().find(|e| e.tid == target).map(|e| e.head) else { return errno(ESRCH); };
    if !vmm::copy_to_user(head_out, &head.to_le_bytes()) || !vmm::copy_to_user(len_out, &24u64.to_le_bytes()) { return errno(EFAULT); }
    0
}

/// Walk and mark the exiting thread's robust mutexes owner-dead, as Linux does.
pub fn thread_exit(tid: u64) {
    let Some(head) = ROBUST.lock().iter().find(|e| e.tid == tid).map(|e| e.head) else { return; };
    ROBUST.lock().retain(|e| e.tid != tid);
    let mut raw = [0u8; 24];
    if !vmm::copy_from_user(&mut raw, head) { return; }
    let first = u64::from_le_bytes(raw[..8].try_into().unwrap());
    let offset = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let pending = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let mut node = first;
    let mut visited = 0;
    while node != head && node != 0 && visited < 2048 {
        if node != pending { robust_mark_dead(node, offset, tid); }
        let mut next = [0u8; 8];
        if !vmm::copy_from_user(&mut next, node) { break; }
        let following = u64::from_le_bytes(next);
        if following == node { break; }
        node = following;
        visited += 1;
    }
    if pending != 0 { robust_mark_dead(pending, offset, tid); }
}

fn robust_mark_dead(node: u64, offset: i64, tid: u64) {
    let Some(addr) = (node as i128).checked_add(offset as i128).filter(|a| *a >= 0 && *a <= u64::MAX as i128).map(|a| a as u64) else { return; };
    if addr & 3 != 0 { return; }
    if let Ok(word) = read_word(addr) {
        if word & 0x3fff_ffff == tid as u32 {
            let updated = (word & 0x8000_0000) | 0x4000_0000;
            if vmm::copy_to_user(addr, &updated.to_le_bytes()) {
                let _ = wake(vmm::current_cr3(), addr, 1, !0);
            }
        }
    }
}
