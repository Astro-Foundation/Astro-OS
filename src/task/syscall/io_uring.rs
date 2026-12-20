//! Synchronous Linux io_uring subset: setup/mmap and NOP, READ, WRITE, FSYNC.
use super::{errno, install_fd, FdKind, OPEN_FILES};
use crate::sync::IrqMutex;
use crate::{mm, scheduler, vmm};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
const EINVAL: i64 = 22;
const EFAULT: i64 = 14;
const EBADF: i64 = 9;
const ENOMEM: i64 = 12;
const EOPNOTSUPP: i64 = 95;
#[derive(Clone, Copy)]
struct Ring {
    id: u64,
    fd: u64,
    pid: u64,
    sq: u64,
    cq: u64,
    sqes: u64,
    sq_len: u64,
    cq_len: u64,
    sqe_len: u64,
    entries: u32,
    mask: u32,
    refs: u32,
}
static RINGS: IrqMutex<Vec<Ring>> = IrqMutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(1);
fn round_page(n: u64) -> u64 {
    (n + 4095) & !4095
}
fn get32(a: u64) -> Option<u32> {
    let mut b = [0; 4];
    vmm::copy_from_user(&mut b, a).then(|| u32::from_le_bytes(b))
}
fn put32(a: u64, v: u32) -> bool {
    vmm::copy_to_user(a, &v.to_le_bytes())
}
fn get64(a: u64) -> Option<u64> {
    let mut b = [0; 8];
    vmm::copy_from_user(&mut b, a).then(|| u64::from_le_bytes(b))
}
fn put64(a: u64, v: u64) -> bool {
    vmm::copy_to_user(a, &v.to_le_bytes())
}
pub fn setup(entries: u32, params: u64) -> u64 {
    if entries == 0 || entries > 256 || !vmm::validate_user_range(params, 120, true) {
        return errno(if entries == 0 || entries > 256 {
            EINVAL
        } else {
            EFAULT
        });
    }
    let mut input = [0u8; 32];
    if !vmm::copy_from_user(&mut input, params) {
        return errno(EFAULT);
    }
    if u32::from_le_bytes(input[8..12].try_into().unwrap()) != 0 {
        return errno(EOPNOTSUPP);
    }
    let entries = entries.next_power_of_two();
    let sq_len = round_page(64 + entries as u64 * 4);
    let cq_len = round_page(64 + entries as u64 * 2 * 16);
    let sqe_len = round_page(entries as u64 * 64);
    let sq = match mm::mmap(0, sq_len, 3, 0x22, u64::MAX, 0) {
        Ok(x) => x,
        Err(e) => return errno(e),
    };
    let cq = match mm::mmap(0, cq_len, 3, 0x22, u64::MAX, 0) {
        Ok(x) => x,
        Err(e) => {
            let _ = mm::munmap(sq, sq_len);
            return errno(e);
        }
    };
    let sqes = match mm::mmap(0, sqe_len, 3, 0x22, u64::MAX, 0) {
        Ok(x) => x,
        Err(e) => {
            let _ = mm::munmap(sq, sq_len);
            let _ = mm::munmap(cq, cq_len);
            return errno(e);
        }
    };
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let fd = match install_fd(FdKind::IoUring(id), true, true, false) {
        Ok(x) => x,
        Err(e) => {
            let _ = mm::munmap(sq, sq_len);
            let _ = mm::munmap(cq, cq_len);
            let _ = mm::munmap(sqes, sqe_len);
            return e;
        }
    };
    let r = Ring {
        id,
        fd,
        pid: scheduler::current_id(),
        sq,
        cq,
        sqes,
        sq_len,
        cq_len,
        sqe_len,
        entries,
        mask: entries - 1,
        refs: 1,
    };
    let mut raw = [0u8; 120];
    raw[0..4].copy_from_slice(&entries.to_le_bytes());
    raw[4..8].copy_from_slice(&(entries * 2).to_le_bytes());
    raw[20..24].copy_from_slice(&1u32.to_le_bytes());
    for (at, val) in [
        (40, 0u32),
        (44, 4),
        (48, 8),
        (52, 12),
        (56, 16),
        (60, 20),
        (64, 64),
        (68, 0),
        (72, 4),
        (76, 8),
        (80, 12),
        (84, 16),
        (88, 64),
    ] {
        raw[at..at + 4].copy_from_slice(&val.to_le_bytes())
    }
    if !vmm::copy_to_user(params, &raw) {
        return errno(EFAULT);
    }
    RINGS.lock().push(r);
    fd
}
fn lookup(fd: u64) -> Option<Ring> {
    let pid = scheduler::current_id();
    let id = OPEN_FILES
        .lock()
        .iter()
        .find(|f| f.pid == pid && f.fd == fd)
        .and_then(|f| {
            if let FdKind::IoUring(id) = f.kind {
                Some(id)
            } else {
                None
            }
        })?;
    RINGS.lock().iter().find(|r| r.id == id).copied()
}
pub fn mmap_region(fd: u64, offset: u64, len: u64) -> Option<u64> {
    let r = lookup(fd)?;
    match offset {
        0 if len <= r.sq_len => Some(r.sq),
        0x8000000 if len <= r.cq_len => Some(r.cq),
        0x10000000 if len <= r.sqe_len => Some(r.sqes),
        _ => None,
    }
}
pub fn enter(fd: u64, to_submit: u32, min_complete: u32, flags: u32) -> u64 {
    let Some(r) = lookup(fd) else {
        return errno(EBADF);
    };
    if flags & !1 != 0 {
        return errno(EINVAL);
    }
    let tail = match get32(r.sq + 4) {
        Some(x) => x,
        None => return errno(EFAULT),
    };
    let mut head = match get32(r.sq) {
        Some(x) => x,
        None => return errno(EFAULT),
    };
    let available = tail.wrapping_sub(head).min(to_submit).min(r.entries);
    let mut submitted = 0u32;
    for _ in 0..available {
        let index = match get32(r.sq + 64 + ((head & r.mask) as u64) * 4) {
            Some(x) => x & r.mask,
            None => return errno(EFAULT),
        };
        let p = r.sqes + index as u64 * 64;
        let mut s = [0u8; 64];
        if !vmm::copy_from_user(&mut s, p) {
            return errno(EFAULT);
        }
        let op = s[0];
        let fd = i32::from_le_bytes(s[4..8].try_into().unwrap()) as u64;
        let addr = u64::from_le_bytes(s[16..24].try_into().unwrap());
        let len = u32::from_le_bytes(s[24..28].try_into().unwrap()) as u64;
        let user = u64::from_le_bytes(s[32..40].try_into().unwrap());
        let res: i32 = match op {
            0 => 0,
            22 => super::sys_read(fd, addr, len) as i64 as i32,
            23 => super::sys_write(fd, addr, len) as i64 as i32,
            3 => super::sys_fsync(fd) as i64 as i32,
            _ => -(EOPNOTSUPP as i32),
        };
        let cq_head = match get32(r.cq) {
            Some(x) => x,
            None => return errno(EFAULT),
        };
        let cq_tail = match get32(r.cq + 4) {
            Some(x) => x,
            None => return errno(EFAULT),
        };
        if cq_tail.wrapping_sub(cq_head) >= r.entries * 2 {
            return if submitted > 0 {
                submitted as u64
            } else {
                errno(11)
            };
        }
        let cqe = r.cq + 64 + (cq_tail & (r.entries * 2 - 1)) as u64 * 16;
        if !put64(cqe, user)
            || !vmm::copy_to_user(cqe + 8, &res.to_le_bytes())
            || !put32(cqe + 12, 0)
            || !put32(r.cq + 4, cq_tail.wrapping_add(1))
        {
            return errno(EFAULT);
        }
        head = head.wrapping_add(1);
        submitted += 1;
        if !put32(r.sq, head) {
            return errno(EFAULT);
        }
    }
    if flags & 1 != 0 {
        for _ in 0..1000 {
            let h = get32(r.cq).unwrap_or(0);
            let t = get32(r.cq + 4).unwrap_or(0);
            if t.wrapping_sub(h) >= min_complete {
                break;
            }
            scheduler::sleep_ms(1)
        }
    }
    submitted as u64
}
pub fn register(fd: u64, opcode: u32, _arg: u64, _nr: u32) -> u64 {
    if lookup(fd).is_none() {
        return errno(EBADF);
    }
    match opcode {
        0 | 1 => 0,
        _ => errno(EOPNOTSUPP),
    }
}
pub fn ready(id: u64) -> bool {
    RINGS
        .lock()
        .iter()
        .find(|r| r.id == id)
        .is_some_and(|r| get32(r.cq + 4).unwrap_or(0) != get32(r.cq).unwrap_or(0))
}
pub fn add_ref(id: u64) {
    if let Some(r) = RINGS.lock().iter_mut().find(|r| r.id == id) {
        r.refs += 1
    }
}
pub fn drop_ref(id: u64) {
    let gone = {
        let mut rings = RINGS.lock();
        if let Some(r) = rings.iter_mut().find(|r| r.id == id) {
            r.refs = r.refs.saturating_sub(1)
        }
        let i = rings.iter().position(|r| r.id == id && r.refs == 0);
        i.map(|i| rings.remove(i))
    };
    if let Some(r) = gone {
        let _ = mm::munmap(r.sq, r.sq_len);
        let _ = mm::munmap(r.cq, r.cq_len);
        let _ = mm::munmap(r.sqes, r.sqe_len);
    }
}
