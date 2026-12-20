//! `poll`, `ppoll`, `select`, `pselect6` and `epoll`.
//!
//! Readiness is level-triggered and checked by polling (sleeping 1 ms between
//! checks), which is simple and correct if not the most efficient. Terminal
//! input counts as readable as soon as one byte is available.
//! `EPOLLET` reports readiness transitions observed by epoll_wait; `EPOLLONESHOT`
//! works. Regular files and directories cannot be added to an epoll set
//! (`EPERM`, as on Linux).

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::{errno, FdKind, OpenFile, OPEN_FILES, PIPES, PIPE_CAPACITY};
use crate::sync::IrqMutex;
use crate::{pit, scheduler, vmm};

const POLLIN: u32 = 0x001;
const POLLOUT: u32 = 0x004;
const POLLERR: u32 = 0x008;
const POLLHUP: u32 = 0x010;
const POLLNVAL: u32 = 0x020;
const POLLRDNORM: u32 = 0x040;
const POLLWRNORM: u32 = 0x100;
const ALWAYS_REPORTED: u32 = POLLERR | POLLHUP | POLLNVAL;

const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
const EPOLL_CLOEXEC: u64 = 0x80000;
const EPOLL_CTL_ADD: u64 = 1;
const EPOLL_CTL_DEL: u64 = 2;
const EPOLL_CTL_MOD: u64 = 3;

const ENOENT: i64 = 2;
const EBADF: i64 = 9;
const EPERM: i64 = 1;
const EEXIST: i64 = 17;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;
const EINTR: i64 = 4;

const MAX_POLL_FDS: usize = 1024;
const MAX_EVENTS: usize = 1024;

fn terminal_has_input() -> bool {
    crate::tty::readable()
}

/// Events currently true for descriptor `fd` of process `pid`, limited to
/// what the caller asked for plus the always-reported error bits.
fn readiness(pid: u64, fd: u64, wanted: u32) -> u32 {
    let entry = {
        let files = OPEN_FILES.lock();
        files
            .iter()
            .find(|f| f.pid == pid && f.fd == fd)
            .map(|f| (f.kind, f.readable, f.writable))
    };
    let Some((kind, readable, writable)) = entry else {
        return POLLNVAL;
    };
    let mut ready = 0u32;
    let input = POLLIN | POLLRDNORM;
    let output = POLLOUT | POLLWRNORM;
    match kind {
        FdKind::Stdin | FdKind::Console => {
            if readable && wanted & input != 0 && terminal_has_input() {
                ready |= input;
            }
            if writable || kind == FdKind::Console {
                ready |= output;
            }
        }
        FdKind::Stdout | FdKind::Stderr => ready |= output,
        FdKind::Null
        | FdKind::Zero
        | FdKind::Full
        | FdKind::Urandom
        | FdKind::File
        | FdKind::Dir => {
            if readable {
                ready |= input;
            }
            if writable {
                ready |= output;
            }
        }
        FdKind::PipeRead(id) => {
            let pipes = PIPES.lock();
            match pipes.iter().find(|p| p.id == id) {
                Some(pipe) => {
                    if !pipe.bytes.is_empty() {
                        ready |= input;
                    }
                    if pipe.writers == 0 {
                        ready |= POLLHUP;
                    }
                }
                None => ready |= POLLHUP,
            }
        }
        FdKind::PipeWrite(id) => {
            let pipes = PIPES.lock();
            match pipes.iter().find(|p| p.id == id) {
                Some(pipe) => {
                    if pipe.readers == 0 {
                        ready |= POLLERR;
                    } else if pipe.bytes.len() < PIPE_CAPACITY {
                        ready |= output;
                    }
                }
                None => ready |= POLLERR,
            }
        }
        FdKind::Event(id) => {
            let (readable, writable) = super::eventfd::ready(id);
            if readable {
                ready |= input;
            }
            if writable {
                ready |= output;
            }
        }
        FdKind::Inotify(id) => { if wanted & input != 0 && super::inotify::ready(id) { ready |= input; } }
        FdKind::IoUring(id) => { if wanted & input != 0 && super::io_uring::ready(id) { ready |= input; } }
        FdKind::Socket(id) => {
            let state = super::socket::poll_state(id);
            if state.readable {
                ready |= input;
            }
            if state.writable {
                ready |= output;
            }
            if state.hangup {
                ready |= POLLHUP;
            }
        }
        FdKind::Epoll(id) => {
            if wanted & input != 0 && epoll_has_ready(pid, id) {
                ready |= input;
            }
        }
    }
    ready & (wanted | ALWAYS_REPORTED)
}

/// Runs `check` until it yields a result, the timeout passes (`Ok(0)`), or a
/// signal arrives (`EINTR`). `timeout_ms < 0` waits forever.
fn wait_until(
    timeout_ms: i64,
    mut check: impl FnMut() -> Result<Option<u64>, i64>,
) -> Result<u64, i64> {
    let start = pit::uptime_ms();
    loop {
        if let Some(result) = check()? {
            return Ok(result);
        }
        if timeout_ms == 0 {
            return Ok(0);
        }
        if crate::signal::interrupted() {
            return Err(EINTR);
        }
        if timeout_ms > 0 && pit::uptime_ms().saturating_sub(start) >= timeout_ms as u64 {
            return Ok(0);
        }
        scheduler::sleep_ms(1);
    }
}

fn result(value: Result<u64, i64>) -> u64 {
    match value {
        Ok(n) => n,
        Err(e) => errno(e),
    }
}

fn timespec_ms(ptr: u64) -> Result<i64, i64> {
    if ptr == 0 {
        return Ok(-1);
    }
    let mut raw = [0u8; 16];
    if !vmm::copy_from_user(&mut raw, ptr) {
        return Err(EFAULT);
    }
    let seconds = i64::from_le_bytes(raw[..8].try_into().unwrap());
    let nanos = i64::from_le_bytes(raw[8..].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return Err(EINVAL);
    }
    Ok(seconds
        .saturating_mul(1000)
        .saturating_add((nanos + 999_999) / 1_000_000))
}

fn timeval_ms(ptr: u64) -> Result<i64, i64> {
    if ptr == 0 {
        return Ok(-1);
    }
    let mut raw = [0u8; 16];
    if !vmm::copy_from_user(&mut raw, ptr) {
        return Err(EFAULT);
    }
    let seconds = i64::from_le_bytes(raw[..8].try_into().unwrap());
    let micros = i64::from_le_bytes(raw[8..].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000).contains(&micros) {
        return Err(EINVAL);
    }
    Ok(seconds
        .saturating_mul(1000)
        .saturating_add((micros + 999) / 1000))
}

// ------------------------------------------------------------------- poll

fn poll_impl(fds: u64, nfds: u64, timeout_ms: i64) -> Result<u64, i64> {
    if nfds as usize > MAX_POLL_FDS {
        return Err(EINVAL);
    }
    let count = nfds as usize;
    let mut raw = alloc::vec![0u8; count * 8];
    if count != 0 && !vmm::copy_from_user(&mut raw, fds) {
        return Err(EFAULT);
    }
    let pid = scheduler::current_id();
    let mut revents = alloc::vec![0u16; count];

    let ready = wait_until(timeout_ms, || {
        let mut n = 0u64;
        for i in 0..count {
            let fd = i32::from_le_bytes(raw[i * 8..i * 8 + 4].try_into().unwrap());
            let events = u16::from_le_bytes(raw[i * 8 + 4..i * 8 + 6].try_into().unwrap()) as u32;
            revents[i] = if fd < 0 {
                0
            } else {
                readiness(pid, fd as u64, events) as u16
            };
            if revents[i] != 0 {
                n += 1;
            }
        }
        Ok((n > 0).then_some(n))
    })?;

    for i in 0..count {
        raw[i * 8 + 6..i * 8 + 8].copy_from_slice(&revents[i].to_le_bytes());
    }
    if count != 0 && !vmm::copy_to_user(fds, &raw) {
        return Err(EFAULT);
    }
    Ok(ready)
}

pub fn sys_poll(fds: u64, nfds: u64, timeout: u64) -> u64 {
    result(poll_impl(fds, nfds, timeout as i32 as i64))
}

pub fn sys_ppoll(fds: u64, nfds: u64, timeout: u64, _sigmask: u64, _size: u64) -> u64 {
    result(timespec_ms(timeout).and_then(|ms| poll_impl(fds, nfds, ms)))
}

// ----------------------------------------------------------------- select

fn select_impl(
    nfds: u64,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    timeout_ms: i64,
) -> Result<u64, i64> {
    if nfds as usize > MAX_POLL_FDS {
        return Err(EINVAL);
    }
    let nfds = nfds as usize;
    let words = nfds.div_ceil(64);
    let load = |ptr: u64| -> Result<Option<Vec<u64>>, i64> {
        if ptr == 0 {
            return Ok(None);
        }
        let mut raw = alloc::vec![0u8; words * 8];
        if words != 0 && !vmm::copy_from_user(&mut raw, ptr) {
            return Err(EFAULT);
        }
        Ok(Some(
            raw.chunks_exact(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect(),
        ))
    };
    let (rin, win, ein) = (load(readfds)?, load(writefds)?, load(exceptfds)?);
    let pid = scheduler::current_id();
    let is_set = |set: &Option<Vec<u64>>, fd: usize| {
        set.as_ref()
            .is_some_and(|s| s[fd / 64] & (1 << (fd % 64)) != 0)
    };

    let mut rout = alloc::vec![0u64; words];
    let mut wout = alloc::vec![0u64; words];
    let ready = wait_until(timeout_ms, || {
        rout.fill(0);
        wout.fill(0);
        let mut n = 0u64;
        for fd in 0..nfds {
            let (want_r, want_w) = (is_set(&rin, fd), is_set(&win, fd));
            if !want_r && !want_w && !is_set(&ein, fd) {
                continue;
            }
            let mut wanted = 0;
            if want_r {
                wanted |= POLLIN;
            }
            if want_w {
                wanted |= POLLOUT;
            }
            let events = readiness(pid, fd as u64, wanted);
            if events & POLLNVAL != 0 {
                return Err(EBADF);
            }
            if want_r && events & (POLLIN | POLLHUP | POLLERR) != 0 {
                rout[fd / 64] |= 1 << (fd % 64);
                n += 1;
            }
            if want_w && events & (POLLOUT | POLLERR) != 0 {
                wout[fd / 64] |= 1 << (fd % 64);
                n += 1;
            }
        }
        Ok((n > 0).then_some(n))
    })?;

    let store = |ptr: u64, bits: &[u64]| -> Result<(), i64> {
        if ptr == 0 {
            return Ok(());
        }
        let mut raw = Vec::with_capacity(words * 8);
        for word in bits {
            raw.extend_from_slice(&word.to_le_bytes());
        }
        if words != 0 && !vmm::copy_to_user(ptr, &raw) {
            return Err(EFAULT);
        }
        Ok(())
    };
    store(readfds, &rout)?;
    store(writefds, &wout)?;
    store(exceptfds, &alloc::vec![0u64; words])?;
    Ok(ready)
}

pub fn sys_select(nfds: u64, r: u64, w: u64, e: u64, timeval: u64) -> u64 {
    result(timeval_ms(timeval).and_then(|ms| select_impl(nfds, r, w, e, ms)))
}

pub fn sys_pselect6(nfds: u64, r: u64, w: u64, e: u64, timespec: u64, _sigmask: u64) -> u64 {
    result(timespec_ms(timespec).and_then(|ms| select_impl(nfds, r, w, e, ms)))
}

// ------------------------------------------------------------------ epoll

struct Item {
    fd: u64,
    events: u32,
    data: u64,
    disabled: bool,
    last_ready: bool,
}

struct Epoll {
    id: u64,
    pid: u64,
    items: Vec<Item>,
}

static EPOLLS: IrqMutex<Vec<Epoll>> = IrqMutex::new(Vec::new());
static NEXT_EPOLL_ID: AtomicU64 = AtomicU64::new(1);

fn epoll_has_ready(pid: u64, id: u64) -> bool {
    let items: Vec<(u64, u32)> = {
        let epolls = EPOLLS.lock();
        match epolls.iter().find(|e| e.id == id) {
            Some(e) => e
                .items
                .iter()
                .filter(|i| !i.disabled)
                .map(|i| (i.fd, i.events))
                .collect(),
            None => return false,
        }
    };
    // Nested epoll sets are looked at one level deep only, which rules out cycles.
    items
        .iter()
        .any(|&(fd, events)| fd_is_epoll(pid, fd).is_none() && readiness(pid, fd, events) != 0)
}

fn fd_is_epoll(pid: u64, fd: u64) -> Option<u64> {
    OPEN_FILES
        .lock()
        .iter()
        .find(|f| f.pid == pid && f.fd == fd)
        .and_then(|f| match f.kind {
            FdKind::Epoll(id) => Some(id),
            _ => None,
        })
}

pub fn epoll_close(id: u64) {
    EPOLLS.lock().retain(|e| e.id != id);
}

pub fn process_exit(pid: u64) {
    EPOLLS.lock().retain(|e| e.pid != pid);
}

pub fn sys_epoll_create1(flags: u64) -> u64 {
    if flags & !EPOLL_CLOEXEC != 0 {
        return errno(EINVAL);
    }
    let pid = scheduler::current_id();
    let id = NEXT_EPOLL_ID.fetch_add(1, Ordering::Relaxed);
    EPOLLS.lock().push(Epoll {
        id,
        pid,
        items: Vec::new(),
    });
    let mut files = OPEN_FILES.lock();
    let fd = (3..)
        .find(|fd| !files.iter().any(|f| f.pid == pid && f.fd == *fd))
        .unwrap_or(3);
    files.push(OpenFile {
        cloexec: flags & EPOLL_CLOEXEC != 0,
        pid,
        fd,
        kind: FdKind::Epoll(id),
        path: alloc::string::String::new(),
        offset: alloc::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0)),
        readable: true,
        writable: false,
        append: false,
        handle: None,
    });
    fd
}

pub fn sys_epoll_create(size: u64) -> u64 {
    if size as i32 <= 0 {
        return errno(EINVAL);
    }
    sys_epoll_create1(0)
}

pub fn sys_epoll_ctl(epfd: u64, op: u64, fd: u64, event: u64) -> u64 {
    let pid = scheduler::current_id();
    let Some(id) = fd_is_epoll(pid, epfd) else {
        return errno(EBADF);
    };
    let target = {
        let files = OPEN_FILES.lock();
        files
            .iter()
            .find(|f| f.pid == pid && f.fd == fd)
            .map(|f| f.kind)
    };
    let Some(target) = target else {
        return errno(EBADF);
    };
    if fd == epfd {
        return errno(EINVAL);
    }
    if matches!(target, FdKind::File | FdKind::Dir) {
        return errno(EPERM);
    }
    let (events, data) = if op == EPOLL_CTL_DEL {
        (0, 0)
    } else {
        let mut raw = [0u8; 12];
        if !vmm::copy_from_user(&mut raw, event) {
            return errno(EFAULT);
        }
        (
            u32::from_le_bytes(raw[..4].try_into().unwrap()),
            // x86-64 Linux's packed epoll_event places data at offset 4.
            u64::from_le_bytes(raw[4..].try_into().unwrap()),
        )
    };
    let mut epolls = EPOLLS.lock();
    let Some(set) = epolls.iter_mut().find(|e| e.id == id) else {
        return errno(EBADF);
    };
    let position = set.items.iter().position(|i| i.fd == fd);
    match (op, position) {
        (EPOLL_CTL_ADD, Some(_)) => errno(EEXIST),
        (EPOLL_CTL_ADD, None) => {
            set.items.push(Item {
                fd,
                events,
                data,
                disabled: false,
                last_ready: false,
            });
            0
        }
        (EPOLL_CTL_MOD, Some(i)) => {
            set.items[i] = Item {
                fd,
                events,
                data,
                disabled: false,
                last_ready: false,
            };
            0
        }
        (EPOLL_CTL_DEL, Some(i)) => {
            set.items.remove(i);
            0
        }
        (EPOLL_CTL_MOD | EPOLL_CTL_DEL, None) => errno(ENOENT),
        _ => errno(EINVAL),
    }
}

fn epoll_wait_impl(epfd: u64, events: u64, max: u64, timeout_ms: i64) -> Result<u64, i64> {
    if max as i32 <= 0 || max as usize > MAX_EVENTS {
        return Err(EINVAL);
    }
    let pid = scheduler::current_id();
    let id = fd_is_epoll(pid, epfd).ok_or(EBADF)?;
    let max = max as usize;

    let mut out: Vec<u8> = Vec::new();
    let ready = wait_until(timeout_ms, || {
        out.clear();
        let items: Vec<(u64, u32, u64, bool, bool)> = {
            let epolls = EPOLLS.lock();
            let Some(set) = epolls.iter().find(|e| e.id == id) else {
                return Err(EBADF);
            };
            set.items
                .iter()
                .map(|i| (i.fd, i.events, i.data, i.last_ready, i.disabled))
                .collect()
        };
        let mut n = 0u64;
        for (fd, wanted, data, was_ready, disabled) in items {
            if disabled {
                continue;
            }
            if n as usize == max {
                break;
            }
            let got = readiness(pid, fd, wanted & !(EPOLLET | EPOLLONESHOT));
            let is_ready = got != 0 && got & POLLNVAL == 0;
            if let Some(item) = EPOLLS
                .lock()
                .iter_mut()
                .find(|e| e.id == id)
                .and_then(|e| e.items.iter_mut().find(|i| i.fd == fd))
            {
                item.last_ready = is_ready;
            }
            if got == 0 || got & POLLNVAL != 0 {
                continue;
            }
            if wanted & EPOLLET != 0 && was_ready {
                continue;
            }
            // The Linux x86-64 epoll_event ABI is packed (12 bytes).
            out.extend_from_slice(&got.to_le_bytes());
            out.extend_from_slice(&data.to_le_bytes());
            n += 1;
            if wanted & EPOLLONESHOT != 0 {
                let mut epolls = EPOLLS.lock();
                if let Some(item) = epolls
                    .iter_mut()
                    .find(|e| e.id == id)
                    .and_then(|e| e.items.iter_mut().find(|i| i.fd == fd))
                {
                    item.disabled = true;
                }
            }
        }
        Ok((n > 0).then_some(n))
    })?;
    if ready > 0 && !vmm::copy_to_user(events, &out) {
        return Err(EFAULT);
    }
    Ok(ready)
}

pub fn sys_epoll_wait(epfd: u64, events: u64, max: u64, timeout: u64) -> u64 {
    result(epoll_wait_impl(epfd, events, max, timeout as i32 as i64))
}
