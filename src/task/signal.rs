#![allow(dead_code)]

//! POSIX-style signals: `kill`, `rt_sigaction`, `rt_sigprocmask`,
//! `rt_sigreturn`, `pause`, `rt_sigsuspend`, and SIGSEGV/SIGFPE/SIGILL/SIGBUS
//! delivery for faults in user mode.
//!
//! Linux x86-64 ABI: the handler is entered with `rdi = signo`,
//! `rsi = siginfo*`, `rdx = 0`, and returns into the program's
//! `sa_restorer`, which must issue `rt_sigreturn` (musl and glibc do; we have
//! no vDSO, so `SA_RESTORER` is required).
//!
//! Limits, by design:
//! * Handlers run when the process next returns from a system call, or at
//!   once for a fault. A process that never makes a system call does not see
//!   a caught signal until it does (uncaught terminating signals still kill
//!   it at the next timer tick).
//! * Blocking reads from pipes, sleeps, futexes, `pause`, `rt_sigsuspend`,
//!   `poll` and related waits return `EINTR` for caught unblocked signals.
//! * Stopping (SIGSTOP/SIGTSTP) is not implemented; those signals are
//!   ignored by default.
//! * `ucontext` is not provided (`rdx = 0`).

use alloc::vec::Vec;

use crate::sync::IrqMutex;
use crate::{process, scheduler, vmm};

pub const SIGKILL: u64 = 9;
pub const SIGSTOP: u64 = 19;
const SIGILL: u64 = 4;
const SIGBUS: u64 = 7;
const SIGFPE: u64 = 8;
const SIGSEGV: u64 = 11;
const SIGCHLD: u64 = 17;
const SIGCONT: u64 = 18;
const SIGTSTP: u64 = 20;
const SIGTTIN: u64 = 21;
const SIGTTOU: u64 = 22;
const SIGURG: u64 = 23;
const SIGWINCH: u64 = 28;

const NSIG: u64 = 64;

const SIG_DFL: u64 = 0;
const SIG_IGN: u64 = 1;

const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;
const SA_RESTORER: u64 = 0x0400_0000;
const SA_ONSTACK: u64 = 0x0800_0000;

const SS_ONSTACK: u32 = 1;
const SS_DISABLE: u32 = 2;
const MINSIGSTKSZ: u64 = 2048;

const SIG_BLOCK: u64 = 0;
const SIG_UNBLOCK: u64 = 1;
const SIG_SETMASK: u64 = 2;

const EPERM: i64 = 1;
const ESRCH: i64 = 3;
const EINTR: i64 = 4;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;
const ENOMEM: i64 = 12;

const FRAME_MAGIC: u64 = 0x5349_4752_4554_5521; // "SIGRETU!"
/// Registers that may be modified by user-controlled data at sigreturn.
const USER_FLAGS_MASK: u64 = 0x0000_0CD5; // CF PF AF ZF SF DF OF

#[derive(Clone, Copy)]
struct Action {
    handler: u64,
    flags: u64,
    restorer: u64,
    mask: u64,
}

const DEFAULT_ACTION: Action = Action { handler: SIG_DFL, flags: 0, restorer: 0, mask: 0 };

struct State {
    pid: u64,
    pending: u64,
    actions: [Action; NSIG as usize],
}

struct ThreadMask {
    pid: u64,
    tid: u64,
    blocked: u64,
    restore_mask: Option<u64>,
    altstack: AltStack,
}

#[derive(Clone, Copy)]
struct AltStack {
    sp: u64,
    size: u64,
    disabled: bool,
}

const NO_ALTSTACK: AltStack = AltStack { sp: 0, size: 0, disabled: true };

static STATES: IrqMutex<Vec<State>> = IrqMutex::new(Vec::new());
static THREAD_MASKS: IrqMutex<Vec<ThreadMask>> = IrqMutex::new(Vec::new());
/// Signals sent with tgkill are associated with one Linux TID.
static THREAD_PENDING: IrqMutex<Vec<(u64, u64)>> = IrqMutex::new(Vec::new());

/// Registers saved for a signal handler and restored by `rt_sigreturn`.
#[derive(Clone, Copy, Default)]
pub struct Context {
    pub rax: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r10: u64,
    pub r8: u64,
    pub r9: u64,
    pub rip: u64,
    pub rflags: u64,
    pub rsp: u64,
}

/// What sits on the user stack while a handler runs. `restorer` is the
/// handler's return address; the rest follows it.
#[repr(C)]
struct Frame {
    restorer: u64,
    magic: u64,
    signo: u64,
    old_mask: u64,
    context: [u64; 10],
    siginfo: [u8; 128],
}

const FRAME_SIZE: usize = core::mem::size_of::<Frame>();

fn bit(sig: u64) -> u64 {
    1u64 << (sig - 1)
}

fn state_index(states: &mut Vec<State>, pid: u64) -> usize {
    match states.iter().position(|s| s.pid == pid) {
        Some(i) => i,
        None => {
            states.push(State {
                pid,
                pending: 0,
                actions: [DEFAULT_ACTION; NSIG as usize],
            });
            states.len() - 1
        }
    }
}

fn mask_index(masks: &mut Vec<ThreadMask>, pid: u64, tid: u64) -> usize {
    match masks.iter().position(|m| m.tid == tid) {
        Some(i) => i,
        None => {
            masks.push(ThreadMask { pid, tid, blocked: 0, restore_mask: None, altstack: NO_ALTSTACK });
            masks.len() - 1
        }
    }
}

/// `fork`: the child inherits handlers and the blocked mask; nothing is pending.
pub fn fork_process(parent: u64, child: u64) {
    let mut states = STATES.lock();
    let Some(p) = states.iter().find(|s| s.pid == parent) else { return };
    let actions = p.actions;
    states.retain(|s| s.pid != child);
    states.push(State { pid: child, pending: 0, actions });
    let parent_tid = scheduler::current_tid();
    let (inherited, parent_stack) = THREAD_MASKS.lock().iter().find(|m| m.tid == parent_tid)
        .map(|m| (m.blocked, m.altstack)).unwrap_or((0, NO_ALTSTACK));
    THREAD_MASKS.lock().retain(|m| m.pid != child);
    THREAD_MASKS.lock().push(ThreadMask { pid: child, tid: child, blocked: inherited, restore_mask: None, altstack: parent_stack });
}

pub fn clone_thread(pid: u64, parent_tid: u64, child_tid: u64) {
    let inherited = THREAD_MASKS.lock().iter().find(|m| m.tid == parent_tid).map(|m| m.blocked).unwrap_or(0);
    let mut masks = THREAD_MASKS.lock();
    masks.retain(|m| m.tid != child_tid);
    masks.push(ThreadMask { pid, tid: child_tid, blocked: inherited, restore_mask: None, altstack: NO_ALTSTACK });
}

/// `execve`: caught signals go back to the default action; ignored ones stay ignored.
pub fn exec_reset(pid: u64) {
    let mut states = STATES.lock();
    if let Some(s) = states.iter_mut().find(|s| s.pid == pid) {
        for a in s.actions.iter_mut() {
            if a.handler != SIG_IGN {
                *a = DEFAULT_ACTION;
            }
        }
    }
    let tid = scheduler::current_tid();
    if let Some(mask) = THREAD_MASKS.lock().iter_mut().find(|m| m.tid == tid) {
        mask.altstack = NO_ALTSTACK;
        mask.restore_mask = None;
    }
}

pub fn process_exit(pid: u64) {
    STATES.lock().retain(|s| s.pid != pid);
    let tids: Vec<u64> = THREAD_MASKS.lock().iter().filter(|m| m.pid == pid).map(|m| m.tid).collect();
    THREAD_MASKS.lock().retain(|m| m.pid != pid);
    THREAD_PENDING.lock().retain(|(tid, _)| {
        !tids.contains(tid) && scheduler::process_for_tid(*tid) != Some(pid)
    });
}

pub fn thread_exit(tid: u64) {
    THREAD_MASKS.lock().retain(|m| m.tid != tid);
    THREAD_PENDING.lock().retain(|(target, _)| *target != tid);
}

/// Linux sigaltstack syscall. The alternate stack and active status belong to
/// one thread; fork inherits its parent's setup, clone starts disabled, exec
/// resets it.
pub fn sys_sigaltstack(new: u64, old: u64, user_rsp: u64) -> Result<u64, i64> {
    let pid = scheduler::current_id();
    let tid = scheduler::current_tid();
    let current = THREAD_MASKS.lock().iter().find(|m| m.tid == tid)
        .map(|m| m.altstack).unwrap_or(NO_ALTSTACK);
    let active = !current.disabled && user_rsp >= current.sp
        && user_rsp < current.sp.saturating_add(current.size);
    if old != 0 {
        let flags = if current.disabled { SS_DISABLE } else if active { SS_ONSTACK } else { 0 };
        let mut bytes = [0u8; 24];
        bytes[..8].copy_from_slice(&current.sp.to_ne_bytes());
        bytes[8..12].copy_from_slice(&(flags as i32).to_ne_bytes());
        bytes[16..24].copy_from_slice(&current.size.to_ne_bytes());
        if !vmm::copy_to_user(old, &bytes) { return Err(EFAULT); }
    }
    if new == 0 { return Ok(0); }
    if active { return Err(EPERM); }
    let mut bytes = [0u8; 24];
    if !vmm::copy_from_user(&mut bytes, new) { return Err(EFAULT); }
    let sp = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
    let flags = i32::from_ne_bytes(bytes[8..12].try_into().unwrap()) as u32;
    let size = u64::from_ne_bytes(bytes[16..24].try_into().unwrap());
    let next = if flags == SS_DISABLE {
        NO_ALTSTACK
    } else {
        if flags != 0 { return Err(EINVAL); }
        if size < MINSIGSTKSZ { return Err(ENOMEM); }
        let Some(end) = sp.checked_add(size) else { return Err(ENOMEM) };
        if sp == 0 || end > vmm::USER_SPACE_END || !vmm::validate_user_range(sp, size as usize, true) {
            return Err(EFAULT);
        }
        AltStack { sp, size, disabled: false }
    };
    let mut masks = THREAD_MASKS.lock();
    let index = mask_index(&mut masks, pid, tid);
    masks[index].altstack = next;
    Ok(0)
}

fn default_ignored(sig: u64) -> bool {
    matches!(sig, SIGCHLD | SIGCONT | SIGURG | SIGWINCH | SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU)
}

// ---------------------------------------------------------------- syscalls

/// kill(2): pid > 0 one process, 0 the caller's group, < -1 group -pid.
/// (pid == -1, "everyone", is not supported.)
pub fn sys_kill(pid: u64, sig: u64) -> Result<u64, i64> {
    let signed = pid as i32 as i64;
    if signed == -1 {
        return Err(EPERM);
    }
    if signed > 0 {
        return kill_one(signed as u64, sig);
    }
    if sig > NSIG {
        return Err(EINVAL);
    }
    let current = scheduler::current_id();
    let group = if signed == 0 {
        process::pgid(current).unwrap_or(current)
    } else {
        (-signed) as u64
    };
    let members = process::group_members(group);
    if members.is_empty() {
        return Err(ESRCH);
    }
    // The caller goes last: a fatal signal to itself must not cut the loop short.
    for &member in members.iter().filter(|&&m| m != current) {
        let _ = kill_one(member, sig);
    }
    if members.contains(&current) {
        kill_one(current, sig)?;
    }
    Ok(0)
}

/// Linux tgkill: queue a signal for one thread in the named thread group.
pub fn sys_tgkill(tgid: u64, tid: u64, sig: u64) -> Result<u64, i64> {
    if sig > NSIG { return Err(EINVAL); }
    if scheduler::process_for_tid(tid) != Some(tgid) { return Err(ESRCH); }
    if sig == 0 { return Ok(0); }
    if sig == SIGKILL {
        if tgid == scheduler::current_id() { process::exit_current(128 + sig as i64); }
        return if process::terminate_pid(tgid, 128 + sig as i64) { Ok(0) } else { Err(ESRCH) };
    }
    let action = {
        let mut states = STATES.lock();
        let index = state_index(&mut states, tgid);
        states[index].actions[sig as usize - 1]
    };
    if action.handler == SIG_IGN || (action.handler == SIG_DFL && default_ignored(sig)) { return Ok(0); }
    if action.handler == SIG_DFL {
        let blocked = THREAD_MASKS.lock().iter().find(|m| m.tid == tid)
            .is_some_and(|m| m.blocked & bit(sig) != 0);
        if !blocked {
            if tgid == scheduler::current_id() { process::exit_current(128 + sig as i64); }
            return if process::terminate_pid(tgid, 128 + sig as i64) { Ok(0) } else { Err(ESRCH) };
        }
    }
    THREAD_PENDING.lock().push((tid, sig));
    Ok(0)
}

/// Tell `parent` that one of its children changed state. SIGCHLD is ignored by
/// default, so it is only queued when the parent installed a handler.
pub fn notify_child_exit(parent: u64) {
    if parent == 0 || !process::exists(parent) {
        return;
    }
    let mut states = STATES.lock();
    let index = state_index(&mut states, parent);
    let state = &mut states[index];
    let action = state.actions[SIGCHLD as usize - 1];
    if action.handler != SIG_DFL && action.handler != SIG_IGN {
        state.pending |= bit(SIGCHLD);
    }
}

fn kill_one(pid: u64, sig: u64) -> Result<u64, i64> {
    if sig > NSIG {
        return Err(EINVAL);
    }
    let current = scheduler::current_id();
    if pid != current && !process::exists(pid) {
        return Err(ESRCH);
    }
    if sig == 0 {
        return Ok(0);
    }
    if sig == SIGKILL {
        if pid == current {
            process::exit_current(128 + sig as i64);
        }
        return if process::terminate_pid(pid, 128 + sig as i64) {
            scheduler::yield_now();
            Ok(0)
        } else {
            Err(ESRCH)
        };
    }

    // Decide what to do with it under the lock, act after releasing it.
    enum Plan {
        Queued,
        Ignored,
        Terminate,
    }
    let plan = {
        let mut states = STATES.lock();
        let index = state_index(&mut states, pid);
        let state = &mut states[index];
        let action = state.actions[sig as usize - 1];
        if action.handler == SIG_IGN || (action.handler == SIG_DFL && default_ignored(sig)) {
            Plan::Ignored
        } else if action.handler == SIG_DFL && {
            let masks = THREAD_MASKS.lock();
            let group: Vec<&ThreadMask> = masks.iter().filter(|m| m.pid == pid).collect();
            group.is_empty() || group.iter().any(|m| m.blocked & bit(sig) == 0)
        } {
            Plan::Terminate
        } else {
            state.pending |= bit(sig);
            Plan::Queued
        }
    };
    match plan {
        Plan::Ignored | Plan::Queued => Ok(0),
        Plan::Terminate => {
            if pid == current {
                process::exit_current(128 + sig as i64);
            }
            if process::terminate_pid(pid, 128 + sig as i64) {
                scheduler::yield_now();
                Ok(0)
            } else {
                Err(ESRCH)
            }
        }
    }
}

pub fn sys_sigaction(sig: u64, new: u64, old: u64, size: u64) -> Result<u64, i64> {
    if size != 8 || sig == 0 || sig > NSIG {
        return Err(EINVAL);
    }
    if new != 0 && (sig == SIGKILL || sig == SIGSTOP) {
        return Err(EINVAL);
    }
    let pid = scheduler::current_id();
    let incoming = if new != 0 {
        let mut raw = [0u8; 32];
        if !vmm::copy_from_user(&mut raw, new) {
            return Err(EFAULT);
        }
        let word = |i: usize| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
        let action = Action { handler: word(0), flags: word(1), restorer: word(2), mask: word(3) };
        if action.handler > SIG_IGN
            && (action.flags & SA_RESTORER == 0
                || action.handler >= vmm::USER_SPACE_END
                || action.restorer >= vmm::USER_SPACE_END)
        {
            return Err(EINVAL);
        }
        Some(action)
    } else {
        None
    };
    let previous = {
        let mut states = STATES.lock();
        let index = state_index(&mut states, pid);
        let state = &mut states[index];
        let previous = state.actions[sig as usize - 1];
        if let Some(action) = incoming {
            state.actions[sig as usize - 1] = action;
            if action.handler == SIG_IGN {
                state.pending &= !bit(sig);
            }
        }
        previous
    };
    if old != 0 {
        let mut raw = [0u8; 32];
        for (i, word) in [previous.handler, previous.flags, previous.restorer, previous.mask]
            .iter()
            .enumerate()
        {
            raw[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        if !vmm::copy_to_user(old, &raw) {
            return Err(EFAULT);
        }
    }
    Ok(0)
}

pub fn sys_sigprocmask(how: u64, set: u64, old: u64, size: u64) -> Result<u64, i64> {
    if size != 8 {
        return Err(EINVAL);
    }
    let pid = scheduler::current_id();
    let tid = scheduler::current_tid();
    let incoming = if set != 0 {
        let mut raw = [0u8; 8];
        if !vmm::copy_from_user(&mut raw, set) {
            return Err(EFAULT);
        }
        Some(u64::from_le_bytes(raw))
    } else {
        None
    };
    if incoming.is_some() && how > SIG_SETMASK {
        return Err(EINVAL);
    }
    let previous = {
        let mut masks = THREAD_MASKS.lock();
        let index = mask_index(&mut masks, pid, tid);
        let state = &mut masks[index];
        let previous = state.blocked;
        if let Some(mask) = incoming {
            let unblockable = bit(SIGKILL) | bit(SIGSTOP);
            state.blocked = match how {
                SIG_BLOCK => previous | mask,
                SIG_UNBLOCK => previous & !mask,
                _ => mask,
            } & !unblockable;
        }
        previous
    };
    if old != 0 && !vmm::copy_to_user(old, &previous.to_le_bytes()) {
        return Err(EFAULT);
    }
    Ok(0)
}

fn has_deliverable(pid: u64) -> bool {
    let tid = scheduler::current_tid();
    let mut states = STATES.lock();
    let index = state_index(&mut states, pid);
    let state = &states[index];
    let blocked = THREAD_MASKS.lock().iter().find(|m| m.tid == tid).map(|m| m.blocked).unwrap_or(0);
    state.pending & !blocked != 0
        || THREAD_PENDING.lock().iter().any(|&(target, sig)| target == tid && blocked & bit(sig) == 0)
}

/// True if the current process has a signal ready to run (used by blocking
/// calls to return `EINTR`).
pub fn interrupted() -> bool {
    has_deliverable(scheduler::current_id())
}

fn wait_for_signal(pid: u64) -> Result<u64, i64> {
    while !has_deliverable(pid) {
        scheduler::sleep_ms(5);
    }
    Err(EINTR)
}

pub fn sys_pause() -> Result<u64, i64> {
    wait_for_signal(scheduler::current_id())
}

pub fn sys_sigsuspend(set: u64, size: u64) -> Result<u64, i64> {
    if size != 8 {
        return Err(EINVAL);
    }
    let mut raw = [0u8; 8];
    if !vmm::copy_from_user(&mut raw, set) {
        return Err(EFAULT);
    }
    let temporary = u64::from_le_bytes(raw) & !(bit(SIGKILL) | bit(SIGSTOP));
    let pid = scheduler::current_id();
    let tid = scheduler::current_tid();
    {
        let mut masks = THREAD_MASKS.lock();
        let index = mask_index(&mut masks, pid, tid);
        let state = &mut masks[index];
        state.restore_mask = Some(state.blocked);
        state.blocked = temporary;
    }
    // The old mask comes back when the signal is delivered (handler return)
    // or found to be ignored; see `decide`.
    wait_for_signal(pid)
}

// ---------------------------------------------------------------- delivery

enum Decision {
    Nothing,
    Terminate(u64),
    Catch { signo: u64, action: Action, old_mask: u64 },
}

fn decide(pid: u64) -> Decision {
    let mut states = STATES.lock();
    let index = state_index(&mut states, pid);
    let state = &mut states[index];
    let tid = scheduler::current_tid();
    let mut masks = THREAD_MASKS.lock();
    let mask_index = mask_index(&mut masks, pid, tid);
    let thread_mask = &mut masks[mask_index];
    loop {
        let targeted = {
            let mut pending = THREAD_PENDING.lock();
            let pos = pending.iter().position(|&(target, sig)| target == tid && thread_mask.blocked & bit(sig) == 0);
            pos.map(|p| pending.swap_remove(p).1)
        };
        if let Some(signo) = targeted {
            let action = state.actions[signo as usize - 1];
            match action.handler {
                SIG_IGN => continue,
                SIG_DFL if default_ignored(signo) => continue,
                SIG_DFL => return Decision::Terminate(signo),
                _ => {
                    let old_mask = thread_mask.restore_mask.take().unwrap_or(thread_mask.blocked);
                    thread_mask.blocked |= action.mask;
                    if action.flags & SA_NODEFER == 0 { thread_mask.blocked |= bit(signo); }
                    thread_mask.blocked &= !(bit(SIGKILL) | bit(SIGSTOP));
                    if action.flags & SA_RESETHAND != 0 { state.actions[signo as usize - 1] = DEFAULT_ACTION; }
                    return Decision::Catch { signo, action, old_mask };
                }
            }
        }
        let ready = state.pending & !thread_mask.blocked;
        if ready == 0 {
            if let Some(mask) = thread_mask.restore_mask.take() {
                thread_mask.blocked = mask; // sigsuspend woke for an ignored signal
            }
            return Decision::Nothing;
        }
        let signo = ready.trailing_zeros() as u64 + 1;
        state.pending &= !bit(signo);
        let action = state.actions[signo as usize - 1];
        match action.handler {
            SIG_IGN => continue,
            SIG_DFL if default_ignored(signo) => continue,
            SIG_DFL => return Decision::Terminate(signo),
            _ => {
                let old_mask = thread_mask.restore_mask.take().unwrap_or(thread_mask.blocked);
                thread_mask.blocked |= action.mask;
                if action.flags & SA_NODEFER == 0 {
                    thread_mask.blocked |= bit(signo);
                }
                thread_mask.blocked &= !(bit(SIGKILL) | bit(SIGSTOP));
                if action.flags & SA_RESETHAND != 0 {
                    state.actions[signo as usize - 1] = DEFAULT_ACTION;
                }
                return Decision::Catch { signo, action, old_mask };
            }
        }
    }
}

/// Builds the handler frame on the user stack and redirects `context` to the
/// handler. Returns false if the stack is not writable.
fn push_frame(
    context: &mut Context,
    signo: u64,
    action: Action,
    old_mask: u64,
    fault_address: u64,
) -> bool {
    let altstack = THREAD_MASKS.lock().iter().find(|m| m.tid == scheduler::current_tid())
        .map(|m| m.altstack).unwrap_or(NO_ALTSTACK);
    let on_altstack = !altstack.disabled && context.rsp >= altstack.sp
        && context.rsp < altstack.sp.saturating_add(altstack.size);
    let stack_top = if action.flags & SA_ONSTACK != 0 && !on_altstack && !altstack.disabled {
        altstack.sp.saturating_add(altstack.size)
    } else { context.rsp };
    let top = stack_top.wrapping_sub(128); // keep the red zone intact
    if top >= vmm::USER_SPACE_END || top < FRAME_SIZE as u64 {
        return false;
    }
    // At handler entry rsp + 8 must be 16-byte aligned (as after a `call`).
    let frame_address = (top - FRAME_SIZE as u64) & !0xF;
    let frame_address = frame_address - 8;

    let mut siginfo = [0u8; 128];
    siginfo[0..4].copy_from_slice(&(signo as i32).to_le_bytes());
    let code: i32 = if fault_address != 0 { 1 } else { 0 }; // SEGV_MAPERR / SI_USER
    siginfo[8..12].copy_from_slice(&code.to_le_bytes());
    siginfo[16..24].copy_from_slice(&fault_address.to_le_bytes());

    let frame = Frame {
        restorer: action.restorer,
        magic: FRAME_MAGIC,
        signo,
        old_mask,
        context: [
            context.rax, context.rdi, context.rsi, context.rdx, context.r10,
            context.r8, context.r9, context.rip, context.rflags, context.rsp,
        ],
        siginfo,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(&frame as *const Frame as *const u8, FRAME_SIZE)
    };
    if !vmm::copy_to_user(frame_address, bytes) {
        return false;
    }
    context.rsp = frame_address;
    context.rip = action.handler;
    context.rdi = signo;
    context.rsi = frame_address + core::mem::offset_of!(Frame, siginfo) as u64;
    context.rdx = 0;
    context.rax = 0;
    context.rflags &= !(0x400 | 0x100); // DF and TF clear at handler entry
    true
}

/// Runs a pending signal (if any) as the process returns to user mode from a
/// system call.
pub fn deliver_on_syscall_return(context: &mut Context) {
    let pid = scheduler::current_id();
    if !has_deliverable(pid) {
        return;
    }
    match decide(pid) {
        Decision::Nothing => {}
        Decision::Terminate(signo) => process::exit_current(128 + signo as i64),
        Decision::Catch { signo, action, old_mask } => {
            if !push_frame(context, signo, action, old_mask, 0) {
                process::exit_current(128 + SIGSEGV as i64);
            }
        }
    }
}

/// Timer-tick check for a process running in user mode: only signals that
/// terminate it are acted on here (see the module notes).
pub fn deliver_terminating_from_interrupt() {
    let pid = scheduler::current_id();
    let tid = scheduler::current_tid();
    if !has_deliverable(pid) {
        return;
    }
    let victim = {
        let mut states = STATES.lock();
        let index = state_index(&mut states, pid);
        let state = &mut states[index];
        let blocked = THREAD_MASKS.lock().iter().find(|m| m.tid == tid).map(|m| m.blocked).unwrap_or(0);
        let ready = state.pending & !blocked;
        let mut found = (1..=NSIG).find(|&signo| {
            ready & bit(signo) != 0
                && state.actions[signo as usize - 1].handler == SIG_DFL
                && !default_ignored(signo)
        });
        if let Some(signo) = found {
            state.pending &= !bit(signo);
        }
        if found.is_none() {
            let mut targeted = THREAD_PENDING.lock();
            if let Some(pos) = targeted.iter().position(|&(target, sig)| target == tid
                && blocked & bit(sig) == 0
                && state.actions[sig as usize - 1].handler == SIG_DFL
                && !default_ignored(sig)) {
                found = Some(targeted.swap_remove(pos).1);
            }
        }
        found
    };
    if let Some(signo) = victim {
        process::exit_current(128 + signo as i64);
    }
}

/// Maps a CPU exception vector to the signal Linux sends for it.
pub fn signal_for_vector(vector: u64) -> u64 {
    match vector {
        0 | 16 | 19 => SIGFPE,
        6 | 7 | 9 | 10 => SIGILL,
        17 => SIGBUS,
        _ => SIGSEGV,
    }
}

/// A fault in user mode: if the program installed a handler (and has not
/// blocked the signal, which would make the retry loop forever), redirect
/// `context` to it. Otherwise returns false and the caller kills the process.
pub fn deliver_fault(signo: u64, context: &mut Context, fault_address: u64) -> bool {
    let pid = scheduler::current_id();
    let tid = scheduler::current_tid();
    let (action, old_mask) = {
        let mut states = STATES.lock();
        let index = state_index(&mut states, pid);
        let state = &mut states[index];
        let action = state.actions[signo as usize - 1];
        let mut masks = THREAD_MASKS.lock();
        let index = mask_index(&mut masks, pid, tid);
        let thread_mask = &mut masks[index];
        if action.handler <= SIG_IGN || thread_mask.blocked & bit(signo) != 0 {
            return false;
        }
        let old_mask = thread_mask.restore_mask.take().unwrap_or(thread_mask.blocked);
        thread_mask.blocked |= action.mask;
        if action.flags & SA_NODEFER == 0 {
            thread_mask.blocked |= bit(signo);
        }
        if action.flags & SA_RESETHAND != 0 {
            state.actions[signo as usize - 1] = DEFAULT_ACTION;
        }
        (action, old_mask)
    };
    // `fault_address` of 0 would look like SI_USER; use 1 for a null access.
    push_frame(context, signo, action, old_mask, fault_address.max(1))
}

/// `rt_sigreturn`: restores the context saved when the handler was entered.
pub fn sigreturn(context: &mut Context) -> Result<(), i64> {
    // The handler's `ret` popped `restorer`, so rsp points at `magic`.
    let base = context.rsp.wrapping_sub(core::mem::offset_of!(Frame, magic) as u64);
    let mut bytes = [0u8; FRAME_SIZE];
    if !vmm::copy_from_user(&mut bytes, base) {
        return Err(EFAULT);
    }
    let frame = unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Frame) };
    if frame.magic != FRAME_MAGIC {
        return Err(EFAULT);
    }
    let [rax, rdi, rsi, rdx, r10, r8, r9, rip, rflags, rsp] = frame.context;
    // The frame is user-writable, so nothing in it can be trusted: a
    // non-canonical rip would fault `sysret` in kernel mode.
    if rip >= vmm::USER_SPACE_END || rsp >= vmm::USER_SPACE_END {
        process::exit_current(128 + SIGSEGV as i64);
    }
    *context = Context {
        rax, rdi, rsi, rdx, r10, r8, r9, rip,
        rflags: (rflags & USER_FLAGS_MASK) | 0x202,
        rsp,
    };
    let pid = scheduler::current_id();
    let tid = scheduler::current_tid();
    let mut masks = THREAD_MASKS.lock();
    let index = mask_index(&mut masks, pid, tid);
    masks[index].blocked = frame.old_mask & !(bit(SIGKILL) | bit(SIGSTOP));
    Ok(())
}
