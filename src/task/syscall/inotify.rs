//! Minimal Linux inotify support for tmpfs-backed paths.
use super::{errno, install_fd, FdKind, OPEN_FILES};
use crate::sync::IrqMutex;
use crate::vmm;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

const EINVAL: i64 = 22;
const EFAULT: i64 = 14;
const EBADF: i64 = 9;
const EAGAIN: i64 = 11;
const IN_MODIFY: u32 = 0x2;
const IN_ATTRIB: u32 = 0x4;
const IN_CLOSE_WRITE: u32 = 0x8;
const IN_MOVED_FROM: u32 = 0x40;
const IN_MOVED_TO: u32 = 0x80;
const IN_CREATE: u32 = 0x100;
const IN_DELETE: u32 = 0x200;
const IN_DELETE_SELF: u32 = 0x400;
const IN_MOVE_SELF: u32 = 0x800;
const IN_IGNORED: u32 = 0x8000;
const IN_Q_OVERFLOW: u32 = 0x4000;
const IN_ONLYDIR: u32 = 0x01000000;
const IN_DONT_FOLLOW: u32 = 0x02000000;
const IN_EXCL_UNLINK: u32 = 0x04000000;
const IN_MASK_ADD: u32 = 0x20000000;
const IN_MASK_CREATE: u32 = 0x10000000;
const IN_ISDIR: u32 = 0x40000000;
const IN_ONESHOT: u32 = 0x80000000;
const IN_CLOEXEC: u64 = 0x80000;
const IN_NONBLOCK: u64 = 0x800;
#[derive(Clone)]
struct Watch {
    wd: i32,
    path: String,
    mask: u32,
}
struct Instance {
    id: u64,
    refs: u32,
    watches: Vec<Watch>,
    queue: VecDeque<u8>,
    nonblock: bool,
}
static INSTANCES: IrqMutex<Vec<Instance>> = IrqMutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);
static NEXT_WD: AtomicU64 = AtomicU64::new(1);
fn find(v: &mut [Instance], id: u64) -> Option<&mut Instance> {
    v.iter_mut().find(|x| x.id == id)
}
pub fn init(flags: u64) -> u64 {
    if flags & !(IN_CLOEXEC | IN_NONBLOCK) != 0 {
        return errno(EINVAL);
    };
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    INSTANCES.lock().push(Instance {
        id,
        refs: 1,
        watches: Vec::new(),
        queue: VecDeque::new(),
        nonblock: flags & IN_NONBLOCK != 0,
    });
    match install_fd(FdKind::Inotify(id), true, false, flags & IN_CLOEXEC != 0) {
        Ok(fd) => fd,
        Err(e) => {
            INSTANCES.lock().retain(|x| x.id != id);
            e
        }
    }
}
pub fn add_ref(id: u64) {
    if let Some(x) = find(&mut INSTANCES.lock(), id) {
        x.refs += 1
    }
}
fn instance_fd(fd: u64) -> Result<u64, u64> {
    let pid = crate::scheduler::current_id();
    OPEN_FILES
        .lock()
        .iter()
        .find(|f| f.pid == pid && f.fd == fd)
        .and_then(|f| {
            if let FdKind::Inotify(id) = f.kind {
                Some(id)
            } else {
                None
            }
        })
        .ok_or(errno(EBADF))
}
pub fn add_watch_fd(fd: u64, path: String, mask: u32) -> u64 {
    match instance_fd(fd) {
        Ok(id) => add_watch(id, path, mask),
        Err(e) => e,
    }
}
pub fn rm_watch_fd(fd: u64, wd: i32) -> u64 {
    match instance_fd(fd) {
        Ok(id) => rm_watch(id, wd),
        Err(e) => e,
    }
}
pub fn drop_ref(id: u64) {
    let mut v = INSTANCES.lock();
    if let Some(x) = find(&mut v, id) {
        x.refs = x.refs.saturating_sub(1)
    }
    v.retain(|x| x.id != id || x.refs != 0)
}
pub fn add_watch(id: u64, path: String, mask: u32) -> u64 {
    let allowed = 0x00000fff
        | 0x00002000
        | 0x00004000
        | IN_ONLYDIR
        | IN_DONT_FOLLOW
        | IN_EXCL_UNLINK
        | IN_MASK_ADD
        | IN_MASK_CREATE
        | IN_ONESHOT;
    if mask & !allowed != 0 {
        return errno(EINVAL);
    }
    if crate::vfs::stat(&path).is_err() {
        return errno(2);
    }
    let mut v = INSTANCES.lock();
    let Some(x) = find(&mut v, id) else {
        return errno(EBADF);
    };
    if let Some(w) = x.watches.iter_mut().find(|w| w.path == path) {
        if mask & IN_MASK_CREATE != 0 {
            return errno(EINVAL);
        }
        if mask & IN_MASK_ADD != 0 {
            w.mask |= mask & 0x0fff
        } else {
            w.mask = mask & 0x0fff
        };
        return w.wd as u64;
    }
    let wd = NEXT_WD.fetch_add(1, Ordering::Relaxed) as i32;
    x.watches.push(Watch {
        wd,
        path,
        mask: mask & 0x0fff,
    });
    wd as u64
}
pub fn rm_watch(id: u64, wd: i32) -> u64 {
    let mut v = INSTANCES.lock();
    let Some(x) = find(&mut v, id) else {
        return errno(EBADF);
    };
    let Some(i) = x.watches.iter().position(|w| w.wd == wd) else {
        return errno(EINVAL);
    };
    x.watches.remove(i);
    enqueue(x, wd, IN_IGNORED, 0, "");
    0
}
fn push_bytes(q: &mut VecDeque<u8>, bytes: &[u8]) {
    q.extend(bytes.iter().copied());
}
fn enqueue(x: &mut Instance, wd: i32, mask: u32, cookie: u32, name: &str) {
    let len = if name.is_empty() {
        0
    } else {
        ((name.len() + 1 + 3) & !3) as u32
    };
    let needed = 16 + len as usize;
    if x.queue.len() + needed > 65536 {
        x.queue.clear();
        push_bytes(&mut x.queue, &(-1i32).to_le_bytes());
        push_bytes(&mut x.queue, &IN_Q_OVERFLOW.to_le_bytes());
        push_bytes(&mut x.queue, &0u32.to_le_bytes());
        push_bytes(&mut x.queue, &0u32.to_le_bytes());
        return;
    }
    push_bytes(&mut x.queue, &wd.to_le_bytes());
    push_bytes(&mut x.queue, &mask.to_le_bytes());
    push_bytes(&mut x.queue, &cookie.to_le_bytes());
    push_bytes(&mut x.queue, &len.to_le_bytes());
    if len > 0 {
        push_bytes(&mut x.queue, name.as_bytes());
        x.queue.push_back(0);
        for _ in name.len() + 1..len as usize {
            x.queue.push_back(0)
        }
    }
}
/// Notify exact watched paths and direct children of watched directories.
pub fn notify(path: &str, mask: u32) {
    let mut v = INSTANCES.lock();
    for x in v.iter_mut() {
        let events: Vec<(i32, String)> = x
            .watches
            .iter()
            .filter_map(|w| {
                if w.mask & mask == 0 {
                    return None;
                }
                if w.path == path {
                    Some((w.wd, String::new()))
                } else {
                    path.strip_prefix(&w.path)
                        .and_then(|r| r.strip_prefix('/'))
                        .filter(|n| !n.is_empty() && !n.contains('/'))
                        .map(|n| (w.wd, String::from(n)))
                }
            })
            .collect();
        for (wd, name) in events {
            enqueue(x, wd, mask, 0, &name);
        }
    }
}
pub fn read(id: u64, buf: u64, len: usize) -> u64 {
    loop {
        let mut v = INSTANCES.lock();
        let Some(x) = find(&mut v, id) else {
            return errno(EBADF);
        };
        if x.queue.is_empty() {
            let nb = x.nonblock;
            drop(v);
            if nb {
                return errno(EAGAIN);
            }
            if crate::signal::interrupted() {
                return errno(4);
            }
            crate::scheduler::sleep_ms(1);
            continue;
        }
        let mut count = 0;
        while count + 16 <= len && x.queue.len() >= 16 {
            let raw: Vec<u8> = x.queue.iter().take(16).copied().collect();
            let evlen = u32::from_le_bytes(raw[12..16].try_into().unwrap()) as usize;
            let total = 16 + evlen;
            if count + total > len {
                if count == 0 {
                    return errno(EINVAL);
                }
                break;
            }
            for _ in 0..total {
                if let Some(b) = x.queue.pop_front() {
                    if !vmm::copy_to_user(buf + count as u64, &[b]) {
                        return errno(EFAULT);
                    }
                    count += 1
                }
            }
        }
        return count as u64;
    }
}

pub fn ready(id: u64) -> bool {
    INSTANCES
        .lock()
        .iter()
        .find(|x| x.id == id)
        .is_some_and(|x| !x.queue.is_empty())
}
pub fn set_nonblock(id: u64, on: bool) {
    if let Some(x) = find(&mut INSTANCES.lock(), id) {
        x.nonblock = on
    }
}
pub fn is_nonblock(id: u64) -> bool {
    INSTANCES
        .lock()
        .iter()
        .find(|x| x.id == id)
        .is_some_and(|x| x.nonblock)
}
