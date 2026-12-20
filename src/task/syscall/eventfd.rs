//! `eventfd2` / `eventfd`: a 64-bit counter behind a file descriptor.
//!
//! `write` adds to the counter, `read` returns it and resets it to zero (or, with
//! `EFD_SEMAPHORE`, returns 1 and decrements). The descriptor is readable while
//! the counter is non-zero and writable while there is room to add. Blocking
//! calls sleep 1 ms at a time and return `EINTR` when a signal arrives.
//! Reference counts follow the descriptors (`dup`, `fork`, `close`).

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::{errno, install_fd, FdKind};
use crate::sync::IrqMutex;
use crate::{scheduler, vmm};

const EFD_SEMAPHORE: u64 = 1;
const EFD_NONBLOCK: u64 = 0o4000;
const EFD_CLOEXEC: u64 = 0o2000000;

const EBADF: i64 = 9;
const EAGAIN: i64 = 11;
const EFAULT: i64 = 14;
const EINTR: i64 = 4;
const EINVAL: i64 = 22;

struct EventFd {
    id: u64,
    counter: u64,
    semaphore: bool,
    nonblock: bool,
    refs: usize,
}

static EVENTS: IrqMutex<Vec<EventFd>> = IrqMutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub fn sys_eventfd2(initval: u64, flags: u64) -> u64 {
    if flags & !(EFD_SEMAPHORE | EFD_NONBLOCK | EFD_CLOEXEC) != 0 {
        return errno(EINVAL);
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    EVENTS.lock().push(EventFd {
        id,
        counter: initval & 0xFFFF_FFFF,
        semaphore: flags & EFD_SEMAPHORE != 0,
        nonblock: flags & EFD_NONBLOCK != 0,
        refs: 1,
    });
    match install_fd(FdKind::Event(id), true, true, flags & EFD_CLOEXEC != 0) {
        Ok(fd) => fd,
        Err(error) => {
            EVENTS.lock().retain(|e| e.id != id);
            error
        }
    }
}

pub fn sys_eventfd(initval: u64) -> u64 {
    sys_eventfd2(initval, 0)
}

/// read(2) on an eventfd; `len` is the size of the caller's buffer.
pub fn read(id: u64, buffer: u64, len: u64) -> u64 {
    if len < 8 {
        return errno(EINVAL);
    }
    loop {
        let nonblock = {
            let mut events = EVENTS.lock();
            let Some(event) = events.iter_mut().find(|e| e.id == id) else {
                return errno(EBADF);
            };
            if event.counter > 0 {
                let value = if event.semaphore {
                    event.counter -= 1;
                    1
                } else {
                    core::mem::take(&mut event.counter)
                };
                drop(events);
                return if vmm::copy_to_user(buffer, &value.to_le_bytes()) { 8 } else { errno(EFAULT) };
            }
            event.nonblock
        };
        if nonblock {
            return errno(EAGAIN);
        }
        if crate::signal::interrupted() {
            return errno(EINTR);
        }
        scheduler::sleep_ms(1);
    }
}

/// write(2) on an eventfd.
pub fn write(id: u64, data: &[u8]) -> u64 {
    if data.len() < 8 {
        return errno(EINVAL);
    }
    let value = u64::from_le_bytes(data[..8].try_into().unwrap());
    if value == u64::MAX {
        return errno(EINVAL);
    }
    loop {
        let nonblock = {
            let mut events = EVENTS.lock();
            let Some(event) = events.iter_mut().find(|e| e.id == id) else {
                return errno(EBADF);
            };
            if event.counter <= (u64::MAX - 1) - value {
                event.counter += value;
                return 8;
            }
            event.nonblock
        };
        if nonblock {
            return errno(EAGAIN);
        }
        if crate::signal::interrupted() {
            return errno(EINTR);
        }
        scheduler::sleep_ms(1);
    }
}

/// (readable, writable) for poll/select/epoll.
pub fn ready(id: u64) -> (bool, bool) {
    EVENTS
        .lock()
        .iter()
        .find(|e| e.id == id)
        .map(|e| (e.counter > 0, e.counter < u64::MAX - 1))
        .unwrap_or((false, false))
}

pub fn set_nonblock(id: u64, on: bool) {
    if let Some(event) = EVENTS.lock().iter_mut().find(|e| e.id == id) {
        event.nonblock = on;
    }
}

pub fn is_nonblock(id: u64) -> bool {
    EVENTS.lock().iter().find(|e| e.id == id).is_some_and(|e| e.nonblock)
}

pub fn add_ref(id: u64) {
    if let Some(event) = EVENTS.lock().iter_mut().find(|e| e.id == id) {
        event.refs += 1;
    }
}

pub fn drop_ref(id: u64) {
    let mut events = EVENTS.lock();
    if let Some(event) = events.iter_mut().find(|e| e.id == id) {
        event.refs = event.refs.saturating_sub(1);
    }
    events.retain(|e| e.refs != 0);
}