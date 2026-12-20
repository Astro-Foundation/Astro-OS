#![allow(dead_code)]

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::elf::{self, ElfError};
use crate::pmm::{self, PAGE_SIZE};
use crate::sync::IrqMutex;
use crate::{heap, pit, scheduler, vfs, vmm};
use crate::{log_busy, log_debug, log_fail, log_ok};

pub const USER_STACK_TOP: u64 = 0x0000_7fff_ffff_f000;

const USER_STACK_PAGES: u64 = 32;
// Keep fixed ET_DYN images away from the kernel's randomized mmap window.
const PIE_LOAD_BASE: u64 = 0x0000_2000_0000_0000;
const INTERP_LOAD_BASE: u64 = 0x0000_3800_0000_0000;
/// argv + envp + auxv may use at most half of the initial stack.
const MAX_ARG_BYTES: u64 = USER_STACK_PAGES * PAGE_SIZE / 2;

const INIT_PATH: &str = "/init";

const WAIT_FOR_INIT: bool = cfg!(feature = "test-harness");
const INIT_TIMEOUT_MS: u64 = 30_000;

struct Record {
    pid: u64,
    parent: u64,
    name: String,
    cwd: String,
    status: Option<i64>,
    /// Process group and session ids (inherited on fork).
    pgid: u64,
    sid: u64,
}

pub struct ProcessInfo {
    pub pid: u64,
    pub name: String,
    pub exit_status: Option<i64>,
}

/// Pid of the first user process; orphans are reparented to it.
static INIT_PID: AtomicU64 = AtomicU64::new(0);

/// Pid of the first user process (0 before it starts).
pub fn init_pid() -> u64 {
    INIT_PID.load(Ordering::Relaxed)
}

static PROCS: IrqMutex<Vec<Record>> = IrqMutex::new(Vec::new());

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SpawnError {
    NotFound,

    Elf(ElfError),
    NoMemory,

    NoThread,

    ArgsTooBig,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            SpawnError::NotFound => f.write_str("file not found"),
            SpawnError::Elf(e) => write!(f, "cannot load executable: {}", e),
            SpawnError::NoMemory => f.write_str("out of memory"),
            SpawnError::NoThread => f.write_str("no free thread slot"),
            SpawnError::ArgsTooBig => f.write_str("argument list too long"),
        }
    }
}

fn register(pid: u64, parent: u64, name: &str, cwd: String) {
    let mut procs = PROCS.lock();
    // A new process joins its parent's group and session; the first one
    // (no parent record) leads both.
    let (pgid, sid) = procs
        .iter()
        .find(|r| r.pid == parent)
        .map(|r| (r.pgid, r.sid))
        .unwrap_or((pid, pid));
    match procs.iter().position(|r| r.pid == pid) {
        Some(i) => {
            procs[i].parent = parent;
            procs[i].name = String::from(name);
            procs[i].cwd = cwd;
        }
        None => procs.push(Record {
            pid,
            parent,
            name: String::from(name),
            cwd,
            status: None,
            pgid,
            sid,
        }),
    }
}

pub fn exit_current(code: i64) -> ! {
    let pid = scheduler::current_id();
    let clear_tid = scheduler::clear_current_tid_address();
    crate::syscall::clear_tid_word(clear_tid);
    scheduler::kill_group(pid);
    crate::input::release(pid);
    if let Some(console) = crate::console::CONSOLE.lock().as_mut() {
        console.graphics_exit(pid);
    }
    crate::syscall::close_process_files(pid);
    let name = {
        let mut procs = PROCS.lock();
        // Orphans go to init (or to nobody if init itself is exiting).
        let init = INIT_PID.load(Ordering::Relaxed);
        let new_parent = if init != pid { init } else { 0 };
        for r in procs.iter_mut().filter(|r| r.parent == pid) {
            r.parent = new_parent;
        }
        match procs.iter().position(|r| r.pid == pid) {
            Some(i) => {
                procs[i].status = Some(code);
                procs[i].name.clone()
            }
            None => {
                procs.push(Record {
                    pid,
                    parent: 0,
                    name: String::new(),
                    cwd: String::from("/"),
                    status: Some(code),
                    pgid: pid,
                    sid: pid,
                });
                String::new()
            }
        }
    };
    log_debug!(
        "Process",
        "Exit",
        "pid {} ({}) exited with status {}",
        pid,
        name,
        code
    );
    crate::signal::notify_child_exit(parent(pid));
    scheduler::exit()
}

/// Parent process ID, or 0 if the process has no recorded parent.
pub fn parent(pid: u64) -> u64 {
    PROCS
        .lock()
        .iter()
        .find(|record| record.pid == pid)
        .map(|record| record.parent)
        .unwrap_or(0)
}

pub fn cwd(pid: u64) -> String {
    PROCS
        .lock()
        .iter()
        .find(|record| record.pid == pid)
        .map(|record| record.cwd.clone())
        .unwrap_or_else(|| String::from("/"))
}

pub fn set_cwd(pid: u64, cwd: String) -> bool {
    let mut procs = PROCS.lock();
    let Some(record) = procs
        .iter_mut()
        .find(|record| record.pid == pid && record.status.is_none())
    else {
        return false;
    };
    record.cwd = cwd;
    true
}

pub fn take_exit_status(pid: u64) -> Option<i64> {
    let mut procs = PROCS.lock();
    let i = procs
        .iter()
        .position(|r| r.pid == pid && r.status.is_some())?;
    procs.swap_remove(i).status
}

/// `group`: only children in that process group (wait4 with pid 0 or < -1).
pub fn take_child_exit_status(
    parent: u64,
    pid: u64,
    group: Option<u64>,
) -> Result<Option<(u64, i64)>, ()> {
    let mut procs = PROCS.lock();
    let any = pid == u64::MAX || pid == 0;
    let selected = |r: &Record| match group {
        Some(g) => r.pgid == g,
        None => any || r.pid == pid,
    };
    let has_child = procs.iter().any(|r| r.parent == parent && selected(r));
    if !has_child {
        return Err(());
    }
    let exited = procs
        .iter()
        .position(|r| r.parent == parent && selected(r) && r.status.is_some());
    Ok(exited.map(|i| {
        let record = procs.swap_remove(i);
        (record.pid, record.status.unwrap())
    }))
}

/// True if `pid` is a live (not yet exited) process.
pub fn exists(pid: u64) -> bool {
    PROCS
        .lock()
        .iter()
        .any(|r| r.pid == pid && r.status.is_none())
}

pub fn pgid(pid: u64) -> Option<u64> {
    PROCS.lock().iter().find(|r| r.pid == pid).map(|r| r.pgid)
}

pub fn sid(pid: u64) -> Option<u64> {
    PROCS.lock().iter().find(|r| r.pid == pid).map(|r| r.sid)
}

/// Live members of a process group.
pub fn group_members(pgid: u64) -> Vec<u64> {
    PROCS
        .lock()
        .iter()
        .filter(|r| r.pgid == pgid && r.status.is_none())
        .map(|r| r.pid)
        .collect()
}

/// setpgid(pid, pgid) with POSIX rules. 0 means "the caller" / "pid itself".
pub fn setpgid(caller: u64, pid: u64, pgid: u64) -> Result<(), i64> {
    const EPERM: i64 = 1;
    const ESRCH: i64 = 3;
    let pid = if pid == 0 { caller } else { pid };
    let pgid = if pgid == 0 { pid } else { pgid };
    let mut procs = PROCS.lock();
    let Some(me) = procs.iter().find(|r| r.pid == caller).map(|r| r.sid) else {
        return Err(ESRCH);
    };
    let Some(i) = procs.iter().position(|r| {
        r.pid == pid && r.status.is_none() && (r.pid == caller || r.parent == caller)
    }) else {
        return Err(ESRCH);
    };
    if procs[i].sid != me || procs[i].sid == procs[i].pid {
        return Err(EPERM); // other session, or a session leader
    }
    if pgid != pid
        && !procs
            .iter()
            .any(|r| r.pgid == pgid && r.sid == me && r.status.is_none())
    {
        return Err(EPERM); // joining a group that doesn't exist in this session
    }
    procs[i].pgid = pgid;
    Ok(())
}

/// setsid(): the caller becomes leader of a new session and group.
pub fn setsid(caller: u64) -> Result<u64, i64> {
    const EPERM: i64 = 1;
    const ESRCH: i64 = 3;
    let mut procs = PROCS.lock();
    if procs
        .iter()
        .any(|r| r.pgid == caller && r.pid != caller && r.status.is_none())
    {
        return Err(EPERM); // someone already uses our pid as a group id
    }
    let Some(r) = procs.iter_mut().find(|r| r.pid == caller) else {
        return Err(ESRCH);
    };
    if r.pgid == r.pid {
        return Err(EPERM); // already a group leader
    }
    r.sid = caller;
    r.pgid = caller;
    Ok(caller)
}

pub fn has_child(parent: u64, pid: u64) -> bool {
    PROCS
        .lock()
        .iter()
        .any(|record| record.parent == parent && record.pid == pid)
}

pub fn terminate_child(parent: u64, pid: u64, status: i64) -> bool {
    terminate_matching(Some(parent), pid, status)
}

/// Kills any live process (not only a child), e.g. a member of a process group.
pub fn terminate_pid(pid: u64, status: i64) -> bool {
    terminate_matching(None, pid, status)
}

fn terminate_matching(parent: Option<u64>, pid: u64, status: i64) -> bool {
    let saved = crate::sync::irq_save();
    let index = {
        let mut procs = PROCS.lock();
        match procs.iter().position(|record| {
            parent.map_or(true, |p| record.parent == p)
                && record.pid == pid
                && record.status.is_none()
        }) {
            Some(index) => {
                procs[index].status = Some(status);
                Some(index)
            }
            None => None,
        }
    };
    let Some(index) = index else {
        crate::sync::irq_restore(saved);
        return false;
    };
    crate::syscall::close_process_files(pid);
    if !scheduler::kill_user(pid) {
        PROCS.lock()[index].status = None;
        crate::sync::irq_restore(saved);
        return false;
    }
    if let Some(console) = crate::console::CONSOLE.lock().as_mut() {
        console.graphics_exit(pid);
    }
    crate::input::release(pid);
    let parent_pid = PROCS.lock()[index].parent;
    crate::signal::notify_child_exit(parent_pid);
    crate::sync::irq_restore(saved);
    true
}

pub fn list() -> Vec<ProcessInfo> {
    PROCS
        .lock()
        .iter()
        .map(|record| ProcessInfo {
            pid: record.pid,
            name: record.name.clone(),
            exit_status: record.status,
        })
        .collect()
}

pub fn try_copy_name(pid: u64, output: &mut [u8]) -> Option<usize> {
    let processes = PROCS.try_lock()?;
    let process = processes
        .iter()
        .find(|record| record.pid == pid && record.status.is_none())?;
    let length = process.name.len().min(output.len());
    output[..length].copy_from_slice(&process.name.as_bytes()[..length]);
    Some(length)
}

/// Path used to start the live process image, for `/proc/<pid>/exe`.
pub fn executable_path(pid: u64) -> Option<String> {
    PROCS
        .lock()
        .iter()
        .find(|record| record.pid == pid && record.status.is_none())
        .map(|record| record.name.clone())
        .filter(|path| !path.is_empty())
}

// Auxiliary vector keys (Linux x86_64 values).
const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_FLAGS: u64 = 8;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_CLKTCK: u64 = 17;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;

/// 16 bytes for AT_RANDOM (libc seeds its stack-protector canary from it).
/// Uses RDRAND when present, otherwise mixes the TSC. Not for cryptography.
fn at_random_bytes() -> [u8; 16] {
    let mut out = [0u8; 16];
    let has_rdrand = core::arch::x86_64::__cpuid(1).ecx & (1 << 30) != 0;
    let mut tsc = crate::clock::rdtsc() | 1;
    for chunk in out.chunks_mut(8) {
        let mut value = 0u64;
        let mut ok = false;
        if has_rdrand {
            for _ in 0..10 {
                let carry: u8;
                unsafe {
                    core::arch::asm!("rdrand {v}", "setc {c}",
                        v = lateout(reg) value, c = lateout(reg_byte) carry,
                        options(nomem, nostack));
                }
                if carry != 0 {
                    ok = true;
                    break;
                }
            }
        }
        if !ok {
            // xorshift64* seeded from the TSC
            tsc ^= tsc >> 12;
            tsc ^= tsc << 25;
            tsc ^= tsc >> 27;
            value = tsc.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ crate::clock::rdtsc();
        }
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    out
}

fn build_stack(
    aspace: &vmm::AddressSpace,
    argv: &[String],
    env: &[String],
    main_info: &elf::LoadInfo,
    interp_base: u64,
) -> Option<u64> {
    for i in 0..USER_STACK_PAGES {
        let phys = pmm::alloc_frame_zeroed()?;
        aspace.map(USER_STACK_TOP - (i + 1) * PAGE_SIZE, phys, vmm::USER_RW);
    }

    // Writes may cross page boundaries: translate and copy page by page.
    let write = |virt: u64, bytes: &[u8]| -> Option<()> {
        let mut done = 0usize;
        while done < bytes.len() {
            let addr = virt + done as u64;
            let phys = aspace.translate(addr)?;
            let room = (PAGE_SIZE - (addr & (PAGE_SIZE - 1))) as usize;
            let n = room.min(bytes.len() - done);
            unsafe {
                core::ptr::copy_nonoverlapping(bytes[done..].as_ptr(), pmm::phys_to_virt(phys), n)
            };
            done += n;
        }
        Some(())
    };

    let limit = USER_STACK_TOP - MAX_ARG_BYTES;
    let mut cursor = USER_STACK_TOP;
    let mut argv_ptrs = Vec::with_capacity(argv.len());
    let mut env_ptrs = Vec::with_capacity(env.len());
    for (values, ptrs) in [(argv, &mut argv_ptrs), (env, &mut env_ptrs)] {
        for value in values.iter().rev() {
            let bytes = value.as_bytes();
            cursor = cursor.checked_sub(bytes.len() as u64 + 1)?;
            if cursor < limit {
                return None;
            }
            write(cursor, bytes)?;
            ptrs.push(cursor);
        }
        ptrs.reverse();
    }

    // 16 random bytes for AT_RANDOM, below the argument strings.
    cursor = cursor.checked_sub(16)?;
    if cursor < limit {
        return None;
    }
    write(cursor, &at_random_bytes())?;
    let random_addr = cursor;

    let auxv: [(u64, u64); 14] = [
        (AT_PHDR, main_info.phdr),
        (AT_PHENT, main_info.phent),
        (AT_PHNUM, main_info.phnum),
        (AT_PAGESZ, PAGE_SIZE),
        (AT_BASE, interp_base),
        (AT_FLAGS, 0),
        (AT_ENTRY, main_info.entry),
        (AT_UID, 0),
        (AT_EUID, 0),
        (AT_GID, 0),
        (AT_EGID, 0),
        (AT_CLKTCK, 100),
        (AT_SECURE, 0),
        (AT_RANDOM, random_addr),
    ];

    let mut words = Vec::with_capacity(1 + argv.len() + 1 + env.len() + 1 + auxv.len() * 2 + 2);
    words.push(argv.len() as u64);
    words.extend(argv_ptrs);
    words.push(0);
    words.extend(env_ptrs);
    words.push(0);
    for (key, value) in auxv {
        words.push(key);
        words.push(value);
    }
    words.extend([AT_NULL, 0]);
    let word_bytes = words.len() as u64 * 8;
    let sp = cursor.checked_sub(word_bytes)? & !0xF;
    if sp < limit {
        return None;
    }
    for (i, w) in words.iter().enumerate() {
        write(sp + i as u64 * 8, &w.to_le_bytes())?;
    }
    Some(sp)
}

/// A fully loaded program that has not replaced anything yet.
pub struct ExecImage {
    pub aspace: vmm::AddressSpace,
    pub entry: u64,
    pub rsp: u64,
    regions: Vec<(u64, usize, u64, &'static str)>,
}

/// Loads `path` (following `#!` interpreters) into a fresh address space and
/// builds its initial stack. Touches nothing of the calling process, so a
/// failure leaves it intact (as `execve` requires).
pub fn prepare_exec(path: &str, argv: &[String], env: &[String]) -> Result<ExecImage, SpawnError> {
    let mut path = String::from(path);
    let mut argv: Vec<String> = argv.to_vec();
    let mut image = vfs::read_all(&path).map_err(|_| SpawnError::NotFound)?;

    for _ in 0..5 {
        if !image.starts_with(b"#!") {
            break;
        }
        let end = image
            .iter()
            .position(|&b| b == b'\n')
            .unwrap_or(image.len())
            .min(256);
        let line = core::str::from_utf8(&image[2..end])
            .map_err(|_| SpawnError::Elf(ElfError::BadMagic))?
            .trim();
        let (interp, arg) = match line.split_once(|c: char| c == ' ' || c == '\t') {
            Some((i, a)) => (i, a.trim()),
            None => (line, ""),
        };
        if interp.is_empty() {
            return Err(SpawnError::Elf(ElfError::BadMagic));
        }
        let mut next = Vec::new();
        next.push(String::from(interp));
        if !arg.is_empty() {
            next.push(String::from(arg));
        }
        next.push(path.clone());
        next.extend(argv.iter().skip(1).cloned());
        argv = next;
        path = String::from(interp);
        image = vfs::read_all(&path).map_err(|_| SpawnError::NotFound)?;
    }

    let aspace = vmm::create_address_space().ok_or(SpawnError::NoMemory)?;
    let is_dyn = image
        .get(16..18)
        .is_some_and(|ty| u16::from_le_bytes([ty[0], ty[1]]) == 3);
    let main_base = if is_dyn { PIE_LOAD_BASE } else { 0 };
    let main_info = elf::load_at(&image, &aspace, main_base).map_err(SpawnError::Elf)?;
    let mut regions: Vec<(u64, usize, u64, &'static str)> = main_info
        .mappings
        .iter()
        .map(|r| (r.start, r.pages, r.prot, "[exe]"))
        .collect();

    let (entry, interp_base) = if let Some(interp_path) = main_info.interpreter.as_deref() {
        let interp_image = vfs::read_all(interp_path).map_err(|_| SpawnError::NotFound)?;
        let interp_info =
            elf::load_at(&interp_image, &aspace, INTERP_LOAD_BASE).map_err(SpawnError::Elf)?;
        if interp_info.interpreter.is_some()
            || !interp_image
                .get(16..18)
                .is_some_and(|ty| u16::from_le_bytes([ty[0], ty[1]]) == 3)
        {
            return Err(SpawnError::Elf(ElfError::Dynamic));
        }
        regions.extend(
            interp_info
                .mappings
                .iter()
                .map(|r| (r.start, r.pages, r.prot, "[interp]")),
        );
        (interp_info.entry, interp_info.load_base)
    } else {
        (main_info.entry, 0)
    };
    let rsp =
        build_stack(&aspace, &argv, env, &main_info, interp_base).ok_or(SpawnError::ArgsTooBig)?;
    regions.push((
        USER_STACK_TOP - USER_STACK_PAGES * PAGE_SIZE,
        USER_STACK_PAGES as usize,
        crate::mm::PROT_READ | crate::mm::PROT_WRITE,
        "[stack]",
    ));
    Ok(ExecImage {
        aspace,
        entry,
        rsp,
        regions,
    })
}

fn register_image_regions(pid: u64, regions: &[(u64, usize, u64, &'static str)]) {
    for &(start, pages, prot, label) in regions {
        crate::mm::register_image_region(pid, start, pages, prot, label);
    }
}

fn set_name(pid: u64, name: &str) {
    if let Some(r) = PROCS.lock().iter_mut().find(|r| r.pid == pid) {
        r.name = String::from(name);
    }
}

/// Makes `image` the current process's program (same pid, fds and cwd kept).
pub fn commit_exec(path: &str, image: ExecImage) {
    let ExecImage {
        aspace,
        entry: _,
        rsp: _,
        regions,
    } = image;
    let pid = scheduler::current_id();
    // Linux exec de-threads the process before replacing its address space.
    scheduler::kill_siblings(pid);
    let old = scheduler::replace_current_aspace(Arc::new(aspace));
    crate::fpu::load_default();
    scheduler::set_fs_base(0);
    crate::syscall::exec_reset_process(pid);
    register_image_regions(pid, &regions);
    set_name(pid, path);
    drop(old); // frees the old image's pages
}

/// `fork`: clones the address space (eager copy) and per-process state and
/// starts the child at `regs`. Returns the child's pid.
pub fn fork_current(regs: scheduler::UserRegs) -> Result<u64, i64> {
    const ENOMEM: i64 = 12;
    const EAGAIN: i64 = 11;
    const EINVAL: i64 = 22;
    if vmm::current_cr3() == vmm::kernel_cr3() {
        return Err(EINVAL);
    }
    let aspace = vmm::clone_current_address_space().ok_or(ENOMEM)?;

    // Interrupts stay off until the child's tables exist: it must not run
    // before its fds and signal state are set up.
    let irq_state = crate::sync::irq_save();
    let parent = scheduler::current_id();
    let Some(child) = scheduler::spawn_forked(Arc::new(aspace), regs) else {
        crate::sync::irq_restore(irq_state);
        return Err(EAGAIN);
    };
    crate::syscall::fork_process_files(parent, child);
    crate::mm::fork_process(parent, child);
    crate::signal::fork_process(parent, child);
    let (name, cwd) = {
        let procs = PROCS.lock();
        match procs.iter().find(|r| r.pid == parent) {
            Some(r) => (r.name.clone(), r.cwd.clone()),
            None => (String::new(), String::from("/")),
        }
    };
    register(child, parent, &name, cwd);
    crate::sync::irq_restore(irq_state);
    Ok(child)
}

pub fn spawn(path: &str) -> Result<u64, SpawnError> {
    let mut argv = Vec::new();
    argv.push(String::from(path));
    spawn_with(path, &argv, &[])
}

pub fn spawn_with(path: &str, argv: &[String], env: &[String]) -> Result<u64, SpawnError> {
    spawn_with_io(path, argv, env, None, None)
}

pub fn spawn_with_io(
    path: &str,
    argv: &[String],
    env: &[String],
    stdin_fd: Option<u64>,
    stdout_fd: Option<u64>,
) -> Result<u64, SpawnError> {
    let image = prepare_exec(path, argv, env)?;
    let ExecImage {
        aspace,
        entry,
        rsp,
        regions,
    } = image;

    let irq_state = crate::sync::irq_save();
    let parent = scheduler::current_id();
    let cwd = cwd(parent);

    let pid = match scheduler::spawn_user("user", Arc::new(aspace), entry, rsp) {
        Some(pid) => pid,
        None => {
            crate::sync::irq_restore(irq_state);
            return Err(SpawnError::NoThread);
        }
    };
    crate::syscall::init_process_files(pid, parent, stdin_fd, stdout_fd);
    register(pid, parent, path, cwd);
    register_image_regions(pid, &regions);
    crate::sync::irq_restore(irq_state);
    Ok(pid)
}

pub fn start_init() {
    let frames_before = pmm::free_frame_count();
    let heap_before = heap::heap_size();

    let pid = match spawn(INIT_PATH) {
        Ok(pid) => pid,
        Err(SpawnError::NotFound) => {
            log_busy!(
                "Process",
                "Init",
                "No {} in the initramfs yet, running without userland",
                INIT_PATH
            );
            return;
        }
        Err(e) => {
            log_fail!("Process", "Init", "Could not start {}: {}", INIT_PATH, e);
            return;
        }
    };
    INIT_PID.store(pid, Ordering::Relaxed);
    log_ok!("Process", "Init", "Started {} as pid {}", INIT_PATH, pid);

    if !WAIT_FOR_INIT {
        return;
    }

    let deadline = pit::uptime_ms() + INIT_TIMEOUT_MS;
    let status = loop {
        if let Some(status) = take_exit_status(pid) {
            break status;
        }
        if pit::uptime_ms() > deadline {
            log_fail!(
                "Process",
                "Init",
                "{} (pid {}) still running after {} ms",
                INIT_PATH,
                pid,
                INIT_TIMEOUT_MS
            );
            return;
        }
        scheduler::yield_now();
    };

    scheduler::sleep_ms(20);

    let heap_growth = (heap::heap_size().saturating_sub(heap_before) as u64 / PAGE_SIZE) as i64;
    let leaked = frames_before as i64 - pmm::free_frame_count() as i64 - heap_growth;

    if status != 0 {
        log_fail!(
            "Process",
            "Init",
            "{} (pid {}) exited with status {}",
            INIT_PATH,
            pid,
            status
        );
    } else if leaked != 0 {
        log_fail!(
            "Process",
            "Init",
            "{} exited cleanly but {} physical frames were not returned",
            INIT_PATH,
            leaked
        );
    } else {
        log_ok!(
            "Process",
            "Init",
            "{} (pid {}) ran to completion, exit status 0, all its memory returned",
            INIT_PATH,
            pid
        );
    }
}

const TEST_CODE_VIRT: u64 = 0x0040_0000;

const TEST_DATA: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];
const TEST_MEMSZ: u64 = 2 * PAGE_SIZE;

fn make_test_elf(entry: u64, vaddr: u64, filesz: u64, memsz: u64, flags: u32) -> [u8; 124] {
    let mut b = [0u8; 124];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 2;
    b[5] = 1;
    b[6] = 1;
    b[16..18].copy_from_slice(&2u16.to_le_bytes());
    b[18..20].copy_from_slice(&62u16.to_le_bytes());
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[24..32].copy_from_slice(&entry.to_le_bytes());
    b[32..40].copy_from_slice(&64u64.to_le_bytes());
    b[52..54].copy_from_slice(&64u16.to_le_bytes());
    b[54..56].copy_from_slice(&56u16.to_le_bytes());
    b[56..58].copy_from_slice(&1u16.to_le_bytes());

    b[64..68].copy_from_slice(&1u32.to_le_bytes());
    b[68..72].copy_from_slice(&flags.to_le_bytes());
    b[72..80].copy_from_slice(&120u64.to_le_bytes());
    b[80..88].copy_from_slice(&vaddr.to_le_bytes());
    b[88..96].copy_from_slice(&vaddr.to_le_bytes());
    b[96..104].copy_from_slice(&filesz.to_le_bytes());
    b[104..112].copy_from_slice(&memsz.to_le_bytes());
    b[112..120].copy_from_slice(&PAGE_SIZE.to_le_bytes());
    b[120..124].copy_from_slice(&TEST_DATA);
    b
}

fn try_load(image: &[u8]) -> Option<Result<u64, ElfError>> {
    let aspace = vmm::create_address_space()?;
    Some(elf::load(image, &aspace))
}

pub fn self_test() {
    let frames_before = pmm::free_frame_count();
    let heap_before = heap::heap_size();

    let good = make_test_elf(TEST_CODE_VIRT, TEST_CODE_VIRT, 4, TEST_MEMSZ, 5);

    let mut bad_magic = good;
    bad_magic[0] = 0;
    let mut not_elf64 = good;
    not_elf64[4] = 1;
    let mut wrong_arch = good;
    wrong_arch[18] = 3;
    let kernel_addr = make_test_elf(
        0xffff_ffff_8000_0000,
        0xffff_ffff_8000_0000,
        4,
        TEST_MEMSZ,
        5,
    );
    let null_page = make_test_elf(0x10, 0x10, 4, TEST_MEMSZ, 5);
    let wx = make_test_elf(TEST_CODE_VIRT, TEST_CODE_VIRT, 4, TEST_MEMSZ, 7);
    let entry_outside = make_test_elf(TEST_CODE_VIRT + 0x10_0000, TEST_CODE_VIRT, 4, TEST_MEMSZ, 5);
    let too_long = make_test_elf(TEST_CODE_VIRT, TEST_CODE_VIRT, 4096, TEST_MEMSZ, 5);
    let filesz_over_memsz = make_test_elf(TEST_CODE_VIRT, TEST_CODE_VIRT, 8, 4, 5);

    let cases: [(&str, &[u8], ElfError); 9] = [
        ("truncated header", &good[..32], ElfError::TooShort),
        ("bad magic", &bad_magic, ElfError::BadMagic),
        ("32-bit ELF", &not_elf64, ElfError::NotElf64Le),
        ("wrong architecture", &wrong_arch, ElfError::WrongArch),
        ("kernel-space segment", &kernel_addr, ElfError::BadSegment),
        ("segment at the null page", &null_page, ElfError::BadSegment),
        ("filesz > memsz", &filesz_over_memsz, ElfError::BadSegment),
        ("segment past end of file", &too_long, ElfError::Truncated),
        ("writable + executable", &wx, ElfError::WritableExecutable),
    ];
    for (what, image, expected) in cases {
        match try_load(image) {
            Some(Err(e)) if e == expected => {}
            Some(other) => {
                log_fail!(
                    "Process",
                    "SelfTest",
                    "Loader on '{}': expected {:?}, got {:?}",
                    what,
                    expected,
                    other
                );
                return;
            }
            None => {
                log_fail!(
                    "Process",
                    "SelfTest",
                    "No memory for a scratch address space"
                );
                return;
            }
        }
    }
    match try_load(&entry_outside) {
        Some(Err(ElfError::BadEntry)) => {}
        _ => {
            log_fail!(
                "Process",
                "SelfTest",
                "Loader accepted an entry point outside every segment"
            );
            return;
        }
    }

    let Some(aspace) = vmm::create_address_space() else {
        log_fail!(
            "Process",
            "SelfTest",
            "No memory for a scratch address space"
        );
        return;
    };
    match elf::load(&good, &aspace) {
        Ok(entry) if entry == TEST_CODE_VIRT => {}
        other => {
            log_fail!(
                "Process",
                "SelfTest",
                "Loader failed on a valid image: {:?}",
                other
            );
            return;
        }
    }
    let (Some(p0), Some(p1)) = (
        aspace.translate(TEST_CODE_VIRT),
        aspace.translate(TEST_CODE_VIRT + PAGE_SIZE),
    ) else {
        log_fail!("Process", "SelfTest", "Loaded segment is not fully mapped");
        return;
    };
    if aspace.translate(TEST_CODE_VIRT + 2 * PAGE_SIZE).is_some()
        || aspace.translate(TEST_CODE_VIRT - PAGE_SIZE).is_some()
    {
        log_fail!(
            "Process",
            "SelfTest",
            "Loader mapped pages outside the segment"
        );
        return;
    }
    let contents_ok = unsafe {
        let first = pmm::phys_to_virt(p0);
        let second = pmm::phys_to_virt(p1);
        let mut ok = true;
        for (i, &expected) in TEST_DATA.iter().enumerate() {
            ok &= first.add(i).read() == expected;
        }

        for i in TEST_DATA.len()..PAGE_SIZE as usize {
            ok &= first.add(i).read() == 0 && second.add(i).read() == 0;
        }
        ok
    };
    if !contents_ok {
        log_fail!(
            "Process",
            "SelfTest",
            "Loaded segment contents are wrong (data or zero fill)"
        );
        return;
    }
    drop(aspace);

    let heap_growth = (heap::heap_size().saturating_sub(heap_before) as u64 / PAGE_SIZE) as i64;
    let leaked = frames_before as i64 - pmm::free_frame_count() as i64 - heap_growth;
    if leaked != 0 {
        log_fail!(
            "Process",
            "SelfTest",
            "Frames leaked by the loader tests: {} free before, {} after (heap grew {} pages)",
            frames_before,
            pmm::free_frame_count(),
            heap_growth
        );
        return;
    }

    log_ok!(
        "Process",
        "SelfTest",
        "ELF loader rejects {} kinds of bad images, maps a valid one with correct data and zero fill, no frames leaked",
        cases.len() + 1
    );
}
