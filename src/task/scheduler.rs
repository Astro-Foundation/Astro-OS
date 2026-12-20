#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::pmm::{self, PAGE_SIZE};
use crate::sync::{self, IrqMutex};
use crate::{idt, pit, vmm};
use crate::{log_fail, log_ok};

const STACK_REGION: u64 = 0xffff_ffff_a000_0000;

const SLOT_SIZE: u64 = 0x2_0000; 
const MAX_SLOTS: usize = 512;
const STACK_PAGES: u64 = 16; 

extern "C" {

    fn switch_context(
        old_rsp: *mut u64,
        new_rsp: u64,
        old_fpu: *mut crate::fpu::FpuState,
        new_fpu: *const crate::fpu::FpuState,
    );

    fn thread_trampoline();
}

core::arch::global_asm!(
    r#"
.section .text

.global switch_context
switch_context:
    fxsave64 [rdx]
    fxrstor64 [rcx]
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov [rdi], rsp
    mov rsp, rsi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret

.global thread_trampoline
thread_trampoline:
    mov rdi, r12
    call thread_start
    ud2
"#
);

struct Thread {
    id: u64,
    /// Process ID (thread group leader ID). Kernel threads use their own ID.
    pid: u64,
    name: &'static str,

    rsp: u64,

    stack_slot: Option<usize>,

    wake_at: u64,
    is_idle: bool,

    aspace: Option<Arc<vmm::AddressSpace>>,

    user_entry: u64,
    user_rsp: u64,

    fpu: crate::fpu::FpuState,

    /// User-visible FS segment base (thread-local storage), set via arch_prctl.
    fs_base: u64,
    clear_tid: u64,

    /// Register state for a `fork`ed child's first return to user mode.
    fork_regs: Option<Box<UserRegs>>,
}

/// User registers a forked child starts with (rax is always 0).
/// Field order is used by `enter_user_forked_asm`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UserRegs {
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r10: u64,
    pub r8: u64,
    pub r9: u64,
    pub rip: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub fs_base: u64,
}

pub struct CrashContext {
    pub id: u64,
    pub thread_name: &'static str,
    pub user_process: bool,
    pub stack_low: u64,
    pub stack_high: u64,
}

struct Scheduler {
    current: Option<Box<Thread>>,
    ready: VecDeque<Box<Thread>>,
    sleeping: Vec<Box<Thread>>,
    idle: Option<Box<Thread>>,
    zombies: Vec<Box<Thread>>,
    /// Tracks threads parked on external wait queues too.
    live_threads: Vec<(u64, u64, alloc::sync::Arc<AtomicBool>)>,
    free_slots: Vec<usize>,
    next_slot: usize,
    next_id: u64,
}

impl Scheduler {
    const fn new() -> Self {
        Scheduler {
            current: None,
            ready: VecDeque::new(),
            sleeping: Vec::new(),
            idle: None,
            zombies: Vec::new(),
            live_threads: Vec::new(),
            free_slots: Vec::new(),
            next_slot: 0,
            next_id: 1, 
        }
    }
}

static SCHED: IrqMutex<Scheduler> = IrqMutex::new(Scheduler::new());
static READY: AtomicBool = AtomicBool::new(false);

const TIME_SLICE_MS: u64 = 10;

static SLICE_TICKS: AtomicU64 = AtomicU64::new(0);

static NEED_RESCHED: AtomicBool = AtomicBool::new(false);

static PREEMPTIONS: AtomicU64 = AtomicU64::new(0);

enum Next {
    Yield,
    Sleep(u64),
    Exit,

}

/// Per-boot random value stored at the lowest word of every kernel stack.
/// A stack that grows into it (but not yet into the guard page) is detected
/// at the next context switch.
static STACK_CANARY: AtomicU64 = AtomicU64::new(0);

fn stack_canary() -> u64 {
    let known = STACK_CANARY.load(Ordering::Relaxed);
    if known != 0 {
        return known;
    }
    let mut bytes = [0u8; 8];
    crate::syscall::fill_urandom(&mut bytes);
    let fresh = u64::from_le_bytes(bytes) | 1;
    match STACK_CANARY.compare_exchange(0, fresh, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => fresh,
        Err(existing) => existing,
    }
}

fn canary_address(slot: usize) -> *mut u64 {
    (slot_base(slot) + PAGE_SIZE) as *mut u64
}

fn check_canary(thread: &Thread) {
    let Some(slot) = thread.stack_slot else {
        return;
    };
    let value = unsafe { canary_address(slot).read_volatile() };
    if value != STACK_CANARY.load(Ordering::Relaxed) {
        panic!(
            "kernel stack corrupted: canary of thread {} ({}) was overwritten (stack slot {}, found {:#018x})",
            thread.id, thread.name, slot, value
        );
    }
}

/// If `addr` lies in a guard page of a kernel stack, or just past the end of
/// one (where an overflowing stack ends up), returns that stack's slot.
pub fn stack_overflow_slot(addr: u64) -> Option<usize> {
    let end = STACK_REGION + MAX_SLOTS as u64 * SLOT_SIZE;
    if addr < STACK_REGION || addr >= end {
        return None;
    }
    let offset = (addr - STACK_REGION) % SLOT_SIZE;
    let slot = ((addr - STACK_REGION) / SLOT_SIZE) as usize;
    if offset < PAGE_SIZE {
        Some(slot)
    } else if offset >= (1 + STACK_PAGES) * PAGE_SIZE {
        // Unmapped tail of this slot: the stack of the next slot ran over.
        Some(slot + 1)
    } else {
        None
    }
}

fn slot_base(slot: usize) -> u64 {
    STACK_REGION + slot as u64 * SLOT_SIZE
}

fn unmap_stack(base: u64, pages: u64) {
    for i in 0..pages {
        let virt = base + (1 + i) * PAGE_SIZE;
        if let Some(phys) = vmm::unmap_page(virt) {
            pmm::free_frame(phys);
        }
    }
}

fn create_thread(name: &'static str, entry: fn(), is_idle: bool) -> Option<Box<Thread>> {
    let (slot, id) = {
        let mut guard = SCHED.lock();
        let s = &mut *guard;
        let slot = if let Some(i) = s.free_slots.pop() {
            i
        } else if s.next_slot < MAX_SLOTS {
            let i = s.next_slot;
            s.next_slot += 1;
            i
        } else {
            return None;
        };
        let id = s.next_id;
        s.next_id += 1;
        s.live_threads.push((id, id, alloc::sync::Arc::new(AtomicBool::new(false))));
        (slot, id)
    };

    let base = slot_base(slot);
    for i in 0..STACK_PAGES {
        let Some(phys) = pmm::alloc_frame() else {
            unmap_stack(base, i);
            let mut s = SCHED.lock();
            s.live_threads.retain(|&(_, tid, _)| tid != id);
            s.free_slots.push(slot);
            return None;
        };
        vmm::map_page(base + (1 + i) * PAGE_SIZE, phys, vmm::KERNEL_RW);
    }

    let stack_top = base + (1 + STACK_PAGES) * PAGE_SIZE;
    let rsp = stack_top - 7 * 8;
    unsafe {
        canary_address(slot).write_volatile(stack_canary());
        let frame = rsp as *mut u64;
        for k in 0..7 {
            frame.add(k).write(0);
        }
        frame.add(3).write(entry as usize as u64); 
        frame
            .add(6)
            .write(thread_trampoline as *const () as usize as u64); 
    }

    Some(Box::new(Thread {
        id,
        pid: id,
        name,
        rsp,
        stack_slot: Some(slot),
        wake_at: 0,
        is_idle,
        aspace: None,
        user_entry: 0,
        user_rsp: 0,
        fpu: crate::fpu::default_state(),
        fs_base: 0,
        clear_tid: 0,
        fork_regs: None,
    }))
}

fn free_thread(t: Box<Thread>) {
    if let Some(slot) = t.stack_slot {
        unmap_stack(slot_base(slot), STACK_PAGES);
        SCHED.lock().free_slots.push(slot);
    }
    SCHED.lock().live_threads.retain(|&(_, tid, _)| tid != t.id);
    drop(t);
}

fn finish_switch() {
    let dead = {
        let mut guard = SCHED.lock();
        core::mem::take(&mut guard.zombies)
    };
    for t in dead {
        free_thread(t);
    }
}

fn wake_sleepers(s: &mut Scheduler) {
    if s.sleeping.is_empty() {
        return;
    }
    let now = pit::uptime_ms();
    let mut i = 0;
    while i < s.sleeping.len() {
        if s.sleeping[i].wake_at <= now {
            let t = s.sleeping.swap_remove(i);
            s.ready.push_back(t);
        } else {
            i += 1;
        }
    }
}

fn reschedule(how: Next) {
    let saved = sync::irq_save();

    SLICE_TICKS.store(0, Ordering::Relaxed);
    NEED_RESCHED.store(false, Ordering::Relaxed);

    let switch = {
        let mut guard = SCHED.lock();
        let s = &mut *guard;
        wake_sleepers(s);

        let mut cur = s.current.take().expect("scheduler: no current thread");
        check_canary(&cur);
        let cur_ptr: *mut Thread = &mut *cur;
        let cur_is_idle = cur.is_idle;

        match how {
            Next::Yield => {
                if cur_is_idle {
                    s.idle = Some(cur);
                } else {
                    s.ready.push_back(cur);
                }
            }
            Next::Sleep(wake_at) => {
                cur.wake_at = wake_at;
                s.sleeping.push(cur);
            }
            Next::Exit => s.zombies.push(cur),
        }

        let mut next = match s.ready.pop_front() {
            Some(t) => t,
            None => s.idle.take().expect("scheduler: no idle thread"),
        };
        let next_ptr: *mut Thread = &mut *next;
        let next_rsp = next.rsp;

        if let Some(slot) = next.stack_slot {
            crate::gdt::set_kernel_stack(slot_base(slot) + (1 + STACK_PAGES) * PAGE_SIZE);
        }

        let want_cr3 = match next.aspace.as_ref() {
            Some(a) => a.phys(),
            None => vmm::kernel_cr3(),
        };
        if want_cr3 != 0 && want_cr3 != vmm::current_cr3() {
            unsafe { vmm::write_cr3(want_cr3) };
        }
        // Each thread has its own FS base; the kernel never uses FS itself.
        write_fs_base(next.fs_base);
        s.current = Some(next);

        if cur_ptr == next_ptr {

            None
        } else {
            Some((
                unsafe { core::ptr::addr_of_mut!((*cur_ptr).rsp) },
                next_rsp,
                unsafe { core::ptr::addr_of_mut!((*cur_ptr).fpu) },
                unsafe { core::ptr::addr_of!((*next_ptr).fpu) },
            ))
        }
    };

    if let Some((old_rsp, new_rsp, old_fpu, new_fpu)) = switch {
        unsafe { switch_context(old_rsp, new_rsp, old_fpu, new_fpu) };

        finish_switch();
    }

    sync::irq_restore(saved);
}

#[no_mangle]
extern "C" fn thread_start(entry: usize) -> ! {
    finish_switch();

    idt::enable_interrupts();
    let f: fn() = unsafe { core::mem::transmute(entry) };
    f();
    exit()
}

fn idle_main() {
    loop {

        unsafe { core::arch::asm!("sti", "hlt", options(nomem, nostack)) };
        yield_now();
    }
}

pub fn init() {
    let Some(idle) = create_thread("idle", idle_main, true) else {
        log_fail!("Scheduler", "Init", "Could not create the idle thread");
        return;
    };
    let boot = Box::new(Thread {
        id: 0,
        pid: 0,
        name: "boot",
        rsp: 0,
        stack_slot: None,
        wake_at: 0,
        is_idle: false,
        aspace: None,
        user_entry: 0,
        user_rsp: 0,
        fpu: crate::fpu::default_state(),
        fs_base: 0,
        clear_tid: 0,
        fork_regs: None,
    });
    {
        let mut guard = SCHED.lock();
        guard.current = Some(boot);
        guard.idle = Some(idle);
    }
    READY.store(true, Ordering::SeqCst);

    log_ok!(
        "Scheduler",
        "Init",
        "Preemptive round-robin scheduler online ({} ms time slice, {} KiB stacks with guard pages, idle thread ready)",
        TIME_SLICE_MS,
        STACK_PAGES * PAGE_SIZE / 1024
    );
}

pub fn spawn(name: &'static str, entry: fn()) -> Option<u64> {
    let t = create_thread(name, entry, false)?;
    let id = t.id;
    SCHED.lock().ready.push_back(t);
    Some(id)
}

fn user_thread_main() {
    let (entry, rsp, regs) = {
        let mut s = SCHED.lock();
        let t = s.current.as_mut().expect("scheduler: no current thread");
        (t.user_entry, t.user_rsp, t.fork_regs.take())
    };

    if let Some(boxed) = regs {
        // Copy to the stack so the Box is freed before we leave the kernel.
        let regs = *boxed;
        drop(boxed);
        crate::syscall::enter_user_forked(&regs)
    }
    crate::syscall::enter_user_mode(entry, rsp)
}

/// Creates a user thread that resumes at `regs` (rax = 0) in `aspace`, as the
/// child of a `fork`. The FPU state is copied from the running thread.
pub fn spawn_forked(aspace: Arc<vmm::AddressSpace>, regs: UserRegs) -> Option<u64> {
    let mut t = create_thread("user", user_thread_main, false)?;
    t.aspace = Some(aspace);
    t.fs_base = regs.fs_base;
    t.fpu = crate::fpu::save_current();
    t.fork_regs = Some(Box::new(regs));
    let id = t.id;
    SCHED.lock().ready.push_back(t);
    Some(id)
}

/// Starts another userspace thread in an existing thread group. The caller
/// supplies the Linux clone register image; only the instruction pointer and
/// stack differ from a fork return frame.
pub fn spawn_cloned(pid: u64, aspace: Arc<vmm::AddressSpace>, regs: UserRegs) -> Option<u64> {
    let mut t = create_thread("user", user_thread_main, false)?;
    t.pid = pid;
    if let Some(entry) = SCHED.lock().live_threads.iter_mut().find(|entry| entry.1 == t.id) {
        entry.0 = pid;
    }
    t.aspace = Some(aspace);
    t.fs_base = regs.fs_base;
    t.fpu = crate::fpu::save_current();
    t.fork_regs = Some(Box::new(regs));
    let id = t.id;
    SCHED.lock().ready.push_back(t);
    Some(id)
}

/// Installs `new` as the current thread's address space (for `execve`),
/// switches to it immediately and returns the old one for the caller to drop.
pub fn replace_current_aspace(new: Arc<vmm::AddressSpace>) -> Option<Arc<vmm::AddressSpace>> {
    let saved = sync::irq_save();
    let phys = new.phys();
    let old = {
        let mut guard = SCHED.lock();
        let t = guard.current.as_mut().expect("scheduler: no current thread");
        t.aspace.replace(new)
    };
    unsafe { vmm::write_cr3(phys) };
    sync::irq_restore(saved);
    old
}

pub fn current_aspace() -> Option<Arc<vmm::AddressSpace>> {
    SCHED.lock().current.as_ref()?.aspace.clone()
}

pub fn spawn_user(
    name: &'static str,
    aspace: Arc<vmm::AddressSpace>,
    entry: u64,
    user_rsp: u64,
) -> Option<u64> {
    let mut t = create_thread(name, user_thread_main, false)?;
    t.aspace = Some(aspace);
    t.user_entry = entry;
    t.user_rsp = user_rsp;
    let id = t.id;
    SCHED.lock().ready.push_back(t);
    Some(id)
}

pub fn kill_user(id: u64) -> bool {
    kill_group(id)
}

/// Discards a not-yet-running clone thread after a setup fault.
pub fn kill_thread(tid: u64) -> bool {
    let saved = sync::irq_save();
    let removed = {
        let mut s = SCHED.lock();
        if let Some(entry) = s.live_threads.iter().find(|entry| entry.1 == tid) {
            entry.2.store(true, Ordering::Release);
        }
        if let Some(i) = s.ready.iter().position(|t| t.id == tid) {
            let dead = s.ready.remove(i).unwrap();
            s.zombies.push(dead);
            true
        } else if let Some(i) = s.sleeping.iter().position(|t| t.id == tid) {
            let dead = s.sleeping.swap_remove(i);
            s.zombies.push(dead);
            true
        } else { false }
    };
    sync::irq_restore(saved);
    removed
}

/// Stops all queued userspace threads belonging to a process. The currently
/// running thread exits through its normal syscall path.
pub fn kill_group(pid: u64) -> bool {
    kill_group_except(pid, None)
}

/// Stops the other threads during exec while keeping the calling thread alive.
pub fn kill_siblings(pid: u64) {
    let tid = current_tid();
    let _ = kill_group_except(pid, Some(tid));
}

fn kill_group_except(pid: u64, except: Option<u64>) -> bool {
    let saved = sync::irq_save();
    let (killed_count, cleared) = {
        let mut scheduler = SCHED.lock();
        let mut cleared = Vec::new();
        for entry in scheduler.live_threads.iter().filter(|entry| entry.0 == pid && Some(entry.1) != except) {
            entry.2.store(true, Ordering::Release);
        }
        let mut removed = 0;
        let mut i = 0;
        while i < scheduler.ready.len() {
            if scheduler.ready[i].pid == pid && scheduler.ready[i].aspace.is_some()
                && Some(scheduler.ready[i].id) != except {
                let dead = scheduler.ready.remove(i).unwrap();
                cleared.push((dead.id, dead.clear_tid));
                scheduler.zombies.push(dead);
                removed += 1;
            } else { i += 1; }
        }
        let mut i = 0;
        while i < scheduler.sleeping.len() {
            if scheduler.sleeping[i].pid == pid && scheduler.sleeping[i].aspace.is_some()
                && Some(scheduler.sleeping[i].id) != except {
                let dead = scheduler.sleeping.swap_remove(i);
                cleared.push((dead.id, dead.clear_tid));
                scheduler.zombies.push(dead);
                removed += 1;
            } else { i += 1; }
        }
        (removed, cleared)
    };
    if current_id() == pid {
        for (tid, address) in cleared {
            crate::syscall::clear_tid_word(address);
            crate::signal::thread_exit(tid);
        }
    }
    sync::irq_restore(saved);
    killed_count != 0 || SCHED.lock().current.as_ref().is_some_and(|t| t.pid == pid)
}

pub fn yield_now() {
    if READY.load(Ordering::SeqCst) {
        reschedule(Next::Yield);
    }
}

pub fn sleep_ms(ms: u64) {
    if !READY.load(Ordering::SeqCst) {
        return;
    }
    reschedule(Next::Sleep(pit::uptime_ms() + ms));
}

pub fn exit() -> ! {
    if READY.load(Ordering::SeqCst) {
        reschedule(Next::Exit);
    }

    loop {
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}

pub fn tick() {
    if !READY.load(Ordering::Relaxed) {
        return;
    }
    let used = SLICE_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    let slice_ticks = (pit::frequency_hz() * TIME_SLICE_MS / 1000).max(1);

    let Some(s) = SCHED.try_lock() else { return };
    let now = pit::uptime_ms();
    let sleeper_due = s.sleeping.iter().any(|t| t.wake_at <= now);
    let slice_over = used >= slice_ticks && !s.ready.is_empty();
    drop(s);

    if sleeper_due || slice_over {
        NEED_RESCHED.store(true, Ordering::Relaxed);
    }
}

pub fn preempt_if_needed() {
    if NEED_RESCHED.swap(false, Ordering::Relaxed) {
        PREEMPTIONS.fetch_add(1, Ordering::Relaxed);
        reschedule(Next::Yield);
    }
}

pub fn preemption_count() -> u64 {
    PREEMPTIONS.load(Ordering::Relaxed)
}

const MSR_FS_BASE: u32 = 0xC000_0100;

fn write_fs_base(value: u64) {
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") MSR_FS_BASE,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Sets the current thread's FS base and applies it immediately.
pub fn set_fs_base(value: u64) {
    let mut guard = SCHED.lock();
    if let Some(thread) = guard.current.as_mut() {
        thread.fs_base = value;
    }
    write_fs_base(value);
}

pub fn fs_base() -> u64 {
    SCHED.lock().current.as_ref().map(|t| t.fs_base).unwrap_or(0)
}

pub fn current_id() -> u64 {
    SCHED.lock().current.as_ref().map(|t| t.pid).unwrap_or(0)
}

/// Linux gettid identity of the currently scheduled thread.
pub fn current_tid() -> u64 {
    SCHED.lock().current.as_ref().map(|t| t.id).unwrap_or(0)
}

pub fn process_for_tid(tid: u64) -> Option<u64> {
    let s = SCHED.lock();
    s.live_threads.iter().find(|entry| entry.1 == tid).map(|entry| entry.0)
}

pub fn set_current_clear_tid(addr: u64) {
    if let Some(t) = SCHED.lock().current.as_mut() { t.clear_tid = addr; }
}

pub fn thread_count(pid: u64) -> usize {
    let s = SCHED.lock();
    s.live_threads.iter().filter(|entry| entry.0 == pid).count()
}

pub fn current_cancelled() -> bool {
    let tid = current_tid();
    SCHED.lock().live_threads.iter().find(|entry| entry.1 == tid)
        .is_some_and(|entry| entry.2.load(Ordering::Acquire))
}

fn cancelled(tid: u64) -> bool {
    SCHED.lock().live_threads.iter().find(|entry| entry.1 == tid)
        .is_none_or(|entry| entry.2.load(Ordering::Acquire))
}

pub fn clear_current_tid_address() -> u64 {
    let mut s = SCHED.lock();
    let Some(t) = s.current.as_mut() else { return 0 };
    core::mem::replace(&mut t.clear_tid, 0)
}

pub fn set_clear_tid(tid: u64, addr: u64) {
    let mut s = SCHED.lock();
    if let Some(t) = s.ready.iter_mut().find(|t| t.id == tid) {
        t.clear_tid = addr;
        return;
    }
    if let Some(t) = s.sleeping.iter_mut().find(|t| t.id == tid) {
        t.clear_tid = addr;
    }
}

pub fn current_name() -> &'static str {
    SCHED.lock().current.as_ref().map(|t| t.name).unwrap_or("?")
}

pub fn try_crash_context() -> Option<CrashContext> {
    let scheduler = SCHED.try_lock()?;
    let thread = scheduler.current.as_ref()?;
    let (stack_low, stack_high) = thread.stack_slot.map_or((0, 0), |slot| {
        let base = slot_base(slot);
        (base + PAGE_SIZE, base + (1 + STACK_PAGES) * PAGE_SIZE)
    });
    Some(CrashContext {
        id: thread.id,
        thread_name: thread.name,
        user_process: thread.aspace.is_some(),
        stack_low,
        stack_high,
    })
}

pub fn stack_slots_in_use() -> usize {
    let s = SCHED.lock();
    s.next_slot - s.free_slots.len()
}

pub struct WaitQueue {
    waiters: IrqMutex<VecDeque<u64>>,
    woken: IrqMutex<VecDeque<u64>>,
}

impl WaitQueue {
    pub const fn new() -> Self {
        WaitQueue {
            waiters: IrqMutex::new(VecDeque::new()),
            woken: IrqMutex::new(VecDeque::new()),
        }
    }

    pub fn wait_until<F: FnMut() -> bool>(&self, mut cond: F) {
        let tid = current_tid();
        self.enqueue(tid);
        loop {
            if cond() {
                self.remove_waiter(tid);
                return;
            }
            if self.take_woken(tid) {
                self.enqueue(tid);
                continue;
            }
            sleep_ms(1);
            if current_cancelled() { self.remove_waiter(tid); exit(); }
        }
    }

    pub fn wait(&self) {
        let tid = current_tid();
        self.enqueue(tid);
        loop {
            if self.take_woken(tid) {
                self.remove_waiter(tid);
                return;
            }
            if current_cancelled() { self.remove_waiter(tid); exit(); }
            sleep_ms(1);
        }
    }

    pub fn wake_one(&self) -> bool {
        loop {
            let tid = self.waiters.lock().pop_front();
            let Some(tid) = tid else { return false };
            if !cancelled(tid) {
                self.woken.lock().push_back(tid);
                return true;
            }
        }
    }

    pub fn wake_all(&self) {
        let all: Vec<u64> = self.waiters.lock().drain(..).filter(|&tid| !cancelled(tid)).collect();
        self.woken.lock().extend(all);
    }

    pub fn len(&self) -> usize {
        let mut waiters = self.waiters.lock();
        waiters.retain(|&tid| !cancelled(tid));
        waiters.len()
    }

    fn enqueue(&self, tid: u64) {
        let mut waiters = self.waiters.lock();
        if !waiters.contains(&tid) { waiters.push_back(tid); }
    }

    fn remove_waiter(&self, tid: u64) {
        self.waiters.lock().retain(|&waiting| waiting != tid);
        self.woken.lock().retain(|&waiting| waiting != tid);
    }

    fn take_woken(&self, tid: u64) -> bool {
        let mut woken = self.woken.lock();
        if let Some(index) = woken.iter().position(|&waiting| waiting == tid) {
            woken.remove(index);
            true
        } else { false }
    }
}

static DONE: AtomicUsize = AtomicUsize::new(0);
static ORDER_LEN: AtomicUsize = AtomicUsize::new(0);
static ORDER: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static SLEEP_ELAPSED: AtomicU64 = AtomicU64::new(0);

static STOP: AtomicBool = AtomicBool::new(false);
static SPIN_A: AtomicU64 = AtomicU64::new(0);
static SPIN_B: AtomicU64 = AtomicU64::new(0);
static SPIN_DONE: AtomicUsize = AtomicUsize::new(0);

const WORKERS: usize = 3;
const ROUNDS: usize = 4;

fn worker() {
    let id = current_id();
    for _ in 0..ROUNDS {
        let i = ORDER_LEN.fetch_add(1, Ordering::SeqCst);
        if i < ORDER.len() {
            ORDER[i].store(id, Ordering::SeqCst);
        }
        yield_now();
    }
    DONE.fetch_add(1, Ordering::SeqCst);
}

fn sleeper() {
    let start = pit::uptime_ms();
    sleep_ms(50);
    SLEEP_ELAPSED.store(pit::uptime_ms() - start, Ordering::SeqCst);
    DONE.fetch_add(1, Ordering::SeqCst);
}

fn spinner_a() {
    while !STOP.load(Ordering::Relaxed) {
        SPIN_A.fetch_add(1, Ordering::Relaxed);
        core::hint::spin_loop();
    }
    SPIN_DONE.fetch_add(1, Ordering::SeqCst);
}

fn spinner_b() {
    while !STOP.load(Ordering::Relaxed) {
        SPIN_B.fetch_add(1, Ordering::Relaxed);
        core::hint::spin_loop();
    }
    SPIN_DONE.fetch_add(1, Ordering::SeqCst);
}

fn wait_for(counter: &AtomicUsize, target: usize) -> bool {
    let deadline = pit::uptime_ms() + 2000;
    while counter.load(Ordering::SeqCst) < target {
        if pit::uptime_ms() > deadline {
            return false;
        }
        yield_now();
    }
    true
}

pub fn self_test() {
    if !READY.load(Ordering::SeqCst) {
        log_fail!("Scheduler", "SelfTest", "Scheduler not initialized");
        return;
    }

    DONE.store(0, Ordering::SeqCst);
    ORDER_LEN.store(0, Ordering::SeqCst);
    let slots_before = stack_slots_in_use();

    for _ in 0..WORKERS {
        if spawn("worker", worker).is_none() {
            log_fail!("Scheduler", "SelfTest", "Could not spawn a worker thread");
            return;
        }
    }
    if spawn("sleeper", sleeper).is_none() {
        log_fail!(
            "Scheduler",
            "SelfTest",
            "Could not spawn the sleeper thread"
        );
        return;
    }

    if !wait_for(&DONE, WORKERS + 1) {
        log_fail!(
            "Scheduler",
            "SelfTest",
            "Timed out: only {} of {} threads finished",
            DONE.load(Ordering::SeqCst),
            WORKERS + 1
        );
        return;
    }

    sleep_ms(20);

    let total = ORDER_LEN.load(Ordering::SeqCst);
    if total != WORKERS * ROUNDS {
        log_fail!(
            "Scheduler",
            "SelfTest",
            "Workers made {} steps, expected {}",
            total,
            WORKERS * ROUNDS
        );
        return;
    }

    let order: [u64; 16] = core::array::from_fn(|i| ORDER[i].load(Ordering::SeqCst));
    for i in 0..total {
        let n = order[..total].iter().filter(|&&x| x == order[i]).count();
        if n != ROUNDS {
            log_fail!(
                "Scheduler",
                "SelfTest",
                "Thread {} took {} steps, expected {}",
                order[i],
                n,
                ROUNDS
            );
            return;
        }
    }
    if order[0] == order[1] && order[1] == order[2] {
        log_fail!("Scheduler", "SelfTest", "Threads did not interleave");
        return;
    }

    let slept = SLEEP_ELAPSED.load(Ordering::SeqCst);
    if slept < 50 || slept > 500 {
        log_fail!("Scheduler", "SelfTest", "sleep_ms(50) took {} ms", slept);
        return;
    }

    STOP.store(false, Ordering::SeqCst);
    SPIN_A.store(0, Ordering::SeqCst);
    SPIN_B.store(0, Ordering::SeqCst);
    SPIN_DONE.store(0, Ordering::SeqCst);
    let preempt_before = preemption_count();

    if spawn("spin-a", spinner_a).is_none() || spawn("spin-b", spinner_b).is_none() {
        log_fail!("Scheduler", "SelfTest", "Could not spawn the busy threads");
        return;
    }

    let start = pit::uptime_ms();
    sleep_ms(100);
    let woke_after = pit::uptime_ms() - start;

    let a = SPIN_A.load(Ordering::Relaxed);
    let b = SPIN_B.load(Ordering::Relaxed);
    STOP.store(true, Ordering::SeqCst);

    if !wait_for(&SPIN_DONE, 2) {
        log_fail!("Scheduler", "SelfTest", "Busy threads did not stop");
        return;
    }
    sleep_ms(20); 

    let preemptions = preemption_count() - preempt_before;
    if a == 0 || b == 0 {
        log_fail!(
            "Scheduler",
            "SelfTest",
            "Busy threads did not share the CPU (a={}, b={})",
            a,
            b
        );
        return;
    }
    if preemptions < 2 {
        log_fail!(
            "Scheduler",
            "SelfTest",
            "Only {} preemptions during a 100 ms busy period",
            preemptions
        );
        return;
    }
    if woke_after > 100 + 100 {
        log_fail!(
            "Scheduler",
            "SelfTest",
            "Sleeping thread woke {} ms late behind busy threads",
            woke_after - 100
        );
        return;
    }

    let slots_after = stack_slots_in_use();
    if slots_after != slots_before {
        log_fail!(
            "Scheduler",
            "SelfTest",
            "Stack slots leaked: {} in use before, {} after",
            slots_before,
            slots_after
        );
        return;
    }

    log_ok!(
        "Scheduler",
        "SelfTest",
        "cooperative + preemptive verified: sleep_ms(50) took {} ms, 2 busy threads shared the CPU ({} preemptions in 100 ms, boot woke after {} ms), stacks reclaimed",
        slept,
        preemptions,
        woke_after
    );
}
