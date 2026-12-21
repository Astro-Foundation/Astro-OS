#![allow(dead_code)]

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use alloc::sync::Arc;

use crate::{gdt, pit, pmm, process, scheduler, sync, vmm};
use crate::{log_busy, log_fail, log_ok};

const MSR_EFER: u32 = 0xC000_0080;
const MSR_STAR: u32 = 0xC000_0081;
const MSR_LSTAR: u32 = 0xC000_0082;
const MSR_SFMASK: u32 = 0xC000_0084;
const EFER_SCE: u64 = 1 << 0;

unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    core::arch::asm!(
        "rdmsr",
        in("ecx") msr, out("eax") lo, out("edx") hi,
        options(nomem, nostack, preserves_flags),
    );
    ((hi as u64) << 32) | lo as u64
}

unsafe fn wrmsr(msr: u32, value: u64) {
    let lo = value as u32;
    let hi = (value >> 32) as u32;
    core::arch::asm!(
        "wrmsr",
        in("ecx") msr, in("eax") lo, in("edx") hi,
        options(nomem, nostack, preserves_flags),
    );
}

#[repr(C)]
pub struct SyscallFrame {
    // Callee-saved user registers (lowest addresses = pushed last). `fork`
    // needs them for the child and `execve` clears them.
    pub rbx: u64,
    pub rbp: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,

    pub rax: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,

    pub r10: u64,
    pub r8: u64,
    pub r9: u64,

    pub rip: u64,

    pub rflags: u64,
    pub user_rsp: u64,
}

extern "C" {
    fn syscall_entry();
    fn enter_user_mode_asm(entry: u64, user_rsp: u64, user_cs: u64, user_ds: u64) -> !;
    fn enter_user_forked_asm(regs: *const scheduler::UserRegs, user_cs: u64, user_ds: u64) -> !;
}

core::arch::global_asm!(
    r#"
.section .bss
.balign 8
syscall_scratch_rsp:
    .skip 8

.section .text

.global syscall_entry
syscall_entry:
    # On entry: RIP is in RCX, RFLAGS is in R11, CS/SS are already the
    # kernel selectors (from STAR) -- but RSP is still the user thread's
    # own stack, exactly as `syscall` left it. Get off it before doing
    # anything else.
    mov [rip + syscall_scratch_rsp], rsp
    mov rsp, [rip + TSS_RSP0]
    push qword ptr [rip + syscall_scratch_rsp] # user_rsp
    push r11                               # rflags
    push rcx                               # rip
    push r9
    push r8
    push r10
    push rdx
    push rsi
    push rdi
    push rax
    push r15
    push r14
    push r13
    push r12
    push rbp
    push rbx
    mov rdi, rsp
    cld
    call syscall_dispatch
    # The dispatcher runs with interrupts enabled. Turn them off again
    # before RSP is pointed back at the *user* stack below: an interrupt
    # taken in ring 0 on a user-controlled stack would be a disaster.
    # SYSRET restores IF from the saved RFLAGS (R11).
    cli
    pop rbx
    pop rbp
    pop r12
    pop r13
    pop r14
    pop r15
    pop rax
    pop rdi
    pop rsi
    pop rdx
    pop r10
    pop r8
    pop r9
    pop rcx
    pop r11
    pop rsp
    sysretq

.global enter_user_forked_asm
enter_user_forked_asm:
    # rdi = *const UserRegs, rsi = user_cs (RPL 3), rdx = user_ds (RPL 3).
    # Offsets: rbx 0, rbp 8, r12 16, r13 24, r14 32, r15 40, rdi 48, rsi 56,
    # rdx 64, r10 72, r8 80, r9 88, rip 96, rflags 104, rsp 112, fs_base 120.
    mov r11, rdi
    mov r10, rsi
    mov r9, rdx
    mov ax, r9w
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    # Loading FS may reset its base: restore the thread's TLS pointer.
    mov ecx, 0xC0000100
    mov eax, [r11 + 120]
    mov edx, [r11 + 124]
    wrmsr
    push r9                     # SS
    push qword ptr [r11 + 112]  # RSP
    mov rax, [r11 + 104]
    or rax, 0x200
    push rax                    # RFLAGS
    push r10                    # CS
    push qword ptr [r11 + 96]   # RIP
    mov rbx, [r11 + 0]
    mov rbp, [r11 + 8]
    mov r12, [r11 + 16]
    mov r13, [r11 + 24]
    mov r14, [r11 + 32]
    mov r15, [r11 + 40]
    mov rdi, [r11 + 48]
    mov rsi, [r11 + 56]
    mov rdx, [r11 + 64]
    mov r10, [r11 + 72]
    mov r8,  [r11 + 80]
    mov r9,  [r11 + 88]
    xor eax, eax                # fork returns 0 in the child
    xor ecx, ecx
    xor r11d, r11d
    iretq

.global enter_user_mode_asm
enter_user_mode_asm:
    # rdi = entry, rsi = user_rsp, rdx = user_cs (RPL 3), rcx = user_ds (RPL 3)
    mov ax, cx
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    push rcx        # SS
    push rsi        # RSP
    pushfq
    pop rax
    or rax, 0x200   # force IF, so the new thread is interruptible
    push rax        # RFLAGS
    push rdx        # CS
    push rdi        # RIP
    # Don't leak kernel register contents into the new program.
    xor eax, eax
    xor ebx, ebx
    xor ecx, ecx
    xor edx, edx
    xor esi, esi
    xor edi, edi
    xor ebp, ebp
    xor r8d, r8d
    xor r9d, r9d
    xor r10d, r10d
    xor r11d, r11d
    xor r12d, r12d
    xor r13d, r13d
    xor r14d, r14d
    xor r15d, r15d
    iretq
"#
);

pub fn init() {
    unsafe {
        let efer = rdmsr(MSR_EFER);
        wrmsr(MSR_EFER, efer | EFER_SCE);

        let syscall_base = gdt::KERNEL_CS as u64;
        let sysret_base = gdt::USER_DS as u64 - 8;
        wrmsr(MSR_STAR, (sysret_base << 48) | (syscall_base << 32));

        wrmsr(MSR_LSTAR, syscall_entry as *const () as usize as u64);

        // Clear TF, IF, DF and AC on entry. AC matters: with SMAP on, a user
        // program that set RFLAGS.AC would otherwise get kernel access to user pages.
        wrmsr(MSR_SFMASK, (1 << 8) | (1 << 9) | (1 << 10) | (1 << 18));
    }

    log_ok!(
        "Syscall",
        "Init",
        "SYSCALL/SYSRET enabled (entry={:#018x}, user_cs={:#04x}, user_ds={:#04x})",
        syscall_entry as *const () as usize,
        gdt::USER_CS | 3,
        gdt::USER_DS | 3
    );
}

pub const SYS_READ: u64 = 0;
pub const SYS_WRITE: u64 = 1;
pub const SYS_SCHED_YIELD: u64 = 24;
pub const SYS_GETPID: u64 = 39;
pub const SYS_WRITEV: u64 = 20;
pub const SYS_SIGALTSTACK: u64 = 131;
pub const SYS_SET_TID_ADDRESS: u64 = 218;
pub const SYS_EXIT_GROUP: u64 = 231;
pub const SYS_GETRANDOM: u64 = 318;
pub const SYS_PREAD64: u64 = 17;
pub const SYS_PWRITE64: u64 = 18;
pub const SYS_READV: u64 = 19;
pub const SYS_FTRUNCATE: u64 = 77;
pub const SYS_RENAME: u64 = 82;
pub const SYS_RMDIR: u64 = 84;
pub const SYS_UNLINK: u64 = 87;
pub const SYS_UMASK: u64 = 95;
pub const SYS_GETTIMEOFDAY: u64 = 96;
pub const SYS_GETRLIMIT: u64 = 97;
pub const SYS_SYSINFO: u64 = 99;
pub const SYS_GETUID: u64 = 102;
pub const SYS_GETGID: u64 = 104;
pub const SYS_GETEUID: u64 = 107;
pub const SYS_GETEGID: u64 = 108;
pub const SYS_GETPGRP: u64 = 111;
pub const SYS_SETPGID: u64 = 109;
pub const SYS_SETSID: u64 = 112;
pub const SYS_GETPGID: u64 = 121;
pub const SYS_GETSID: u64 = 124;
pub const SYS_GETTID: u64 = 186;
pub const SYS_SET_ROBUST_LIST: u64 = 273;
pub const SYS_GET_ROBUST_LIST: u64 = 274;
pub const SYS_CLOCK_GETRES: u64 = 229;
pub const SYS_CLOCK_NANOSLEEP: u64 = 230;
pub const SYS_UNLINKAT: u64 = 263;
pub const SYS_RENAMEAT: u64 = 264;
pub const SYS_DUP3: u64 = 292;
pub const SYS_PRLIMIT64: u64 = 302;
pub const SYS_EXIT: u64 = 60;
pub const SYS_PIPE_LINUX: u64 = 22;
/// Linux `sync()` and `syncfs(fd)`; the older AstroOS-private `SYS_SYNC` stays valid.
pub const SYS_SYNC_LINUX: u64 = 162;
pub const SYS_SYNCFS: u64 = 306;
pub const SYS_CLONE: u64 = 56;
pub const SYS_FORK: u64 = 57;
pub const SYS_VFORK: u64 = 58;
pub const SYS_EXECVE: u64 = 59;
pub const SYS_WAIT4: u64 = 61;
pub const SYS_OPEN: u64 = 2;
pub const SYS_LSTAT: u64 = 6;
pub const SYS_OPENAT: u64 = 257;
pub const SYS_NEWFSTATAT: u64 = 262;
pub const SYS_STATX: u64 = 332;
pub const SYS_CLONE3: u64 = 435;
pub const SYS_OPEN_LEGACY: u64 = 9048;
pub const SYS_STAT_LEGACY: u64 = 9049;
pub const SYS_FSTAT_LEGACY: u64 = 9050;
pub const SYS_CLOSE: u64 = 3;
pub const SYS_STAT: u64 = 4;
pub const SYS_FSTAT: u64 = 5;
pub const SYS_BRK: u64 = 12;
pub const SYS_IOCTL: u64 = 16;
pub const SYS_DUP: u64 = 32;
pub const SYS_DUP2: u64 = 33;
pub const SYS_LSEEK: u64 = 8;
pub const SYS_NANOSLEEP: u64 = 35;
pub const SYS_UNAME: u64 = 63;
pub const SYS_SYSLOG: u64 = 103;
pub const SYS_GETPPID: u64 = 110;
pub const SYS_ARCH_PRCTL: u64 = 158;
pub const SYS_GETDENTS64: u64 = 217;
pub const SYS_PIPE2: u64 = 293;
pub const SYS_CLOCK_GETTIME: u64 = 228;
pub const SYS_KILL: u64 = 62;
pub const SYS_MREMAP: u64 = 25;
pub const SYS_TKILL: u64 = 200;
pub const SYS_PRCTL: u64 = 157;
pub const SYS_TGKILL: u64 = 234;
pub const SYS_POLL: u64 = 7;
pub const SYS_MMAP: u64 = 9;
pub const SYS_MPROTECT: u64 = 10;
pub const SYS_MUNMAP: u64 = 11;
pub const SYS_RT_SIGACTION: u64 = 13;
pub const SYS_RT_SIGPROCMASK: u64 = 14;
pub const SYS_RT_SIGRETURN: u64 = 15;
pub const SYS_SELECT: u64 = 23;
pub const SYS_MADVISE: u64 = 28;
pub const SYS_PAUSE: u64 = 34;
pub const SYS_RT_SIGSUSPEND: u64 = 130;
pub const SYS_EPOLL_CREATE: u64 = 213;
pub const SYS_EPOLL_WAIT: u64 = 232;
pub const SYS_EPOLL_CTL: u64 = 233;
pub const SYS_PSELECT6: u64 = 270;
pub const SYS_PPOLL: u64 = 271;
pub const SYS_EPOLL_PWAIT: u64 = 281;
pub const SYS_EPOLL_CREATE1: u64 = 291;
pub const SYS_FCNTL: u64 = 72;
pub const SYS_GETCWD_LINUX: u64 = 79;
pub const SYS_CHDIR_LINUX: u64 = 80;
pub const SYS_MKDIR_LINUX: u64 = 83;
pub const SYS_READLINK: u64 = 89;
pub const SYS_ACCESS: u64 = 21;
pub const SYS_FACCESSAT: u64 = 269;
pub const SYS_FACCESSAT2: u64 = 439;
pub const SYS_FLOCK: u64 = 73;
pub const SYS_LINK: u64 = 86;
pub const SYS_PREADV: u64 = 295;
pub const SYS_PWRITEV: u64 = 296;
pub const SYS_PREADV2: u64 = 327;
pub const SYS_PWRITEV2: u64 = 328;
pub const SYS_CHOWN: u64 = 92;
pub const SYS_FCHOWN: u64 = 93;
pub const SYS_LCHOWN: u64 = 94;
pub const SYS_FCHOWNAT: u64 = 260;
pub const SYS_GETITIMER: u64 = 36;
pub const SYS_ALARM: u64 = 37;
pub const SYS_SETITIMER: u64 = 38;
pub const SYS_SOCKET: u64 = 41;
pub const SYS_CONNECT: u64 = 42;
pub const SYS_ACCEPT: u64 = 43;
pub const SYS_SENDTO: u64 = 44;
pub const SYS_RECVFROM: u64 = 45;
pub const SYS_SENDMSG: u64 = 46;
pub const SYS_RECVMSG: u64 = 47;
pub const SYS_SHUTDOWN: u64 = 48;
pub const SYS_BIND: u64 = 49;
pub const SYS_LISTEN: u64 = 50;
pub const SYS_GETSOCKNAME: u64 = 51;
pub const SYS_GETPEERNAME: u64 = 52;
pub const SYS_SOCKETPAIR: u64 = 53;
pub const SYS_SETSOCKOPT: u64 = 54;
pub const SYS_GETSOCKOPT: u64 = 55;
pub const SYS_MSYNC: u64 = 26;
pub const SYS_FUTEX: u64 = 202;
pub const SYS_EVENTFD: u64 = 284;
pub const SYS_ACCEPT4: u64 = 288;
pub const SYS_EVENTFD2: u64 = 290;
pub const SYS_INOTIFY_INIT1: u64 = 294;
pub const SYS_INOTIFY_ADD_WATCH: u64 = 254;
pub const SYS_INOTIFY_RM_WATCH: u64 = 255;
pub const SYS_IO_URING_SETUP: u64 = 425;
pub const SYS_IO_URING_ENTER: u64 = 426;
pub const SYS_IO_URING_REGISTER: u64 = 427;
pub const SYS_LINKAT: u64 = 265;
pub const SYS_GETRUSAGE: u64 = 98;
pub const SYS_TIMES: u64 = 100;
pub const SYS_STATFS: u64 = 137;
pub const SYS_FSTATFS: u64 = 138;
pub const SYS_SCHED_GETAFFINITY: u64 = 204;
pub const SYS_FSYNC: u64 = 74;
pub const SYS_FDATASYNC: u64 = 75;
pub const SYS_CHMOD: u64 = 90;
pub const SYS_FCHMOD: u64 = 91;
pub const SYS_GETGROUPS: u64 = 115;
pub const SYS_UTIMES: u64 = 235;
pub const SYS_FUTIMESAT: u64 = 261;
pub const SYS_FCHMODAT: u64 = 268;
pub const SYS_UTIMENSAT: u64 = 280;
pub const SYS_SYMLINK: u64 = 88;

pub const SYS_LIST_FILES: u64 = 9001;
pub const SYS_READ_FILE: u64 = 9002;

pub const SYS_UPTIME_MS: u64 = 9003;

pub const SYS_WALL_TIME: u64 = 9045;
pub const SYS_SLEEP_MS: u64 = 9004;
pub const SYS_EXEC: u64 = 9005;
pub const SYS_LIST_PROCESSES: u64 = 9006;
pub const SYS_MKDIR: u64 = 9007;
pub const SYS_REMOVE: u64 = 9008;
pub const SYS_SYNC: u64 = 9009;
pub const SYS_LIST_BLOCK_DEVICES: u64 = 9010;

pub const SYS_PANIC: u64 = 9011;

pub const SYS_MOUNT: u64 = 9012;

pub const SYS_ALLOC_PAGES: u64 = 9013;
pub const SYS_FREE_PAGES: u64 = 9014;
pub const SYS_CHDIR: u64 = 9015;
pub const SYS_GETCWD: u64 = 9016;
pub const SYS_LIST_DIRECTORY: u64 = 9017;
pub const SYS_EXEC_IO: u64 = 9018;
pub const SYS_PIPE: u64 = 9019;
pub const SYS_MOUSE_STATE: u64 = 9020;

pub const SYS_GRAPHICS: u64 = 9021;

pub const SYS_MEMORY_INFO: u64 = 9022;

pub const SYS_POWER_CONTROL: u64 = 9023;
pub const SYS_IS_MOUNTPOINT: u64 = 9024;
pub const SYS_NET_INFO: u64 = 9025;
pub const SYS_NET_SEND: u64 = 9026;
pub const SYS_NET_RECEIVE: u64 = 9027;

pub const SYS_LIST_MOUNTS: u64 = 9028;
pub const SYS_NET_DHCP: u64 = 9029;
pub const SYS_NET_CONFIG: u64 = 9030;
pub const SYS_UDP_SEND: u64 = 9031;
pub const SYS_UDP_RECEIVE: u64 = 9032;
pub const SYS_NET_PING: u64 = 9033;
pub const SYS_DNS_LOOKUP: u64 = 9034;
pub const SYS_TCP_CONNECT: u64 = 9041;
pub const SYS_TCP_SEND: u64 = 9042;
pub const SYS_TCP_RECEIVE: u64 = 9043;
pub const SYS_TCP_CLOSE: u64 = 9044;
pub const SYS_SECURE_RANDOM: u64 = 9046;

pub const SYS_KEYBOARD_EVENT: u64 = 9035;

pub const SYS_KEYBOARD_FOCUS: u64 = 9036;
pub const SYS_KEYBOARD_LAYOUT: u64 = 9047;

pub const SYS_SEEK: u64 = 9037;

pub const SYS_PIPE_READ_AVAILABLE: u64 = 9038;
pub const SYS_PIPE_WRITE_AVAILABLE: u64 = 9039;

const GRAPHICS_ENTER: u64 = 0;
const GRAPHICS_FILL_RECT: u64 = 1;
const GRAPHICS_TEXT: u64 = 2;
const GRAPHICS_PRESENT: u64 = 3;
const GRAPHICS_EXIT: u64 = 4;
const GRAPHICS_IMAGE: u64 = 5;
const GRAPHICS_BLIT_SCALED: u64 = 6;
/// a1 = width, a2 = height (32 bpp). Needs a display driver; refused with
/// EBUSY while a program holds the screen (GRAPHICS_ENTER) and ENODEV if the
/// display has no mode-setting driver.
const GRAPHICS_SET_MODE: u64 = 7;
const GRAPHICS_MAX_TEXT_BYTES: usize = 512;
const GRAPHICS_MAX_IMAGE_PIXELS: usize = 2_097_152;

const USER_HEAP_BASE: u64 = 0x0000_7000_0000_0000;
const USER_HEAP_END: u64 = 0x0000_7000_1000_0000;
const MAX_USER_HEAP_PAGES: usize = 64 * 1024;
const MAX_USER_ALLOCATION_PAGES: usize = 16 * 1024;

struct UserBrk {
    pid: u64,
    base: u64,
    current: u64,
    mapped_end: u64,
}

static USER_BRKS: sync::IrqMutex<alloc::vec::Vec<UserBrk>> =
    sync::IrqMutex::new(alloc::vec::Vec::new());

struct UserPageAllocation {
    pid: u64,
    base: u64,
    pages: usize,
}

static USER_PAGE_ALLOCATIONS: sync::IrqMutex<alloc::vec::Vec<UserPageAllocation>> =
    sync::IrqMutex::new(alloc::vec::Vec::new());

#[derive(Clone, Copy, PartialEq, Eq)]
enum FdKind {
    Stdin,
    Stdout,
    Stderr,
    Console,
    Null,
    Zero,
    Full,
    Urandom,
    File,
    Dir,
    PipeRead(u64),
    PipeWrite(u64),
    Epoll(u64),
    Event(u64),
    Inotify(u64),
    IoUring(u64),
    Socket(u64),
}

mod eventfd;
mod futex;
mod inotify;
mod io_uring;

pub(crate) fn clear_tid_word(address: u64) {
    futex::clear_child_tid(address);
}
mod itimer;
mod poll;
mod socket;

#[derive(Clone)]
struct OpenFile {
    cloexec: bool,
    pid: u64,
    fd: u64,
    kind: FdKind,
    path: alloc::string::String,
    offset: Arc<AtomicUsize>,
    readable: bool,
    writable: bool,
    append: bool,
    /// For tmpfs files and directories: the open inode, which stays valid when
    /// the file is renamed or unlinked. `path` is then only a hint.
    handle: Option<crate::vfs::Handle>,
}

impl OpenFile {
    /// What I/O on this descriptor goes through.
    fn file_ref(&self) -> crate::vfs::FileRef {
        match &self.handle {
            Some(handle) => crate::vfs::FileRef::Inode(handle.clone()),
            None => crate::vfs::FileRef::Path(self.path.clone()),
        }
    }
}

static OPEN_FILES: sync::IrqMutex<alloc::vec::Vec<OpenFile>> =
    sync::IrqMutex::new(alloc::vec::Vec::new());
struct PipeState {
    id: u64,
    bytes: alloc::collections::VecDeque<u8>,
    readers: usize,
    writers: usize,
}
static PIPES: sync::IrqMutex<alloc::vec::Vec<PipeState>> =
    sync::IrqMutex::new(alloc::vec::Vec::new());
static NEXT_PIPE_ID: AtomicU64 = AtomicU64::new(1);
const PIPE_CAPACITY: usize = 16 * 1024;

const EBADF: i64 = 9;
const EINTR: i64 = 4;
const EFAULT: i64 = 14;
const ENOENT: i64 = 2;
const ENOSYS: i64 = 38;
const ENAMETOOLONG: i64 = 36;
const ERANGE: i64 = 34;
const ESRCH: i64 = 3;
const EROFS: i64 = 30;
const ENOSPC: i64 = 28;
const EINVAL: i64 = 22;
const EIO: i64 = 5;
const EPERM: i64 = 1;
const ENOMEM: i64 = 12;
const EEXIST: i64 = 17;
const EACCES: i64 = 13;
const ENOTDIR: i64 = 20;
const EISDIR: i64 = 21;
const ENOTEMPTY: i64 = 39;
const ECHILD: i64 = 10;
const E2BIG: i64 = 7;
const ENOEXEC: i64 = 8;
const EAGAIN: i64 = 11;
const ENODEV: i64 = 19;
const EADDRNOTAVAIL: i64 = 99;
const ENETDOWN: i64 = 100;
const EHOSTUNREACH: i64 = 113;
const ENOBUFS: i64 = 105;
const ETIMEDOUT: i64 = 110;
const ECONNRESET: i64 = 104;
const ENOTCONN: i64 = 107;
const ENOTSUP: i64 = 95;
const EPIPE: i64 = 32;
const ESPIPE: i64 = 29;
const ENOTTY: i64 = 25;

const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0x40;
const O_TRUNC: u64 = 0x200;
const O_APPEND: u64 = 0x400;
const O_EXCL: u64 = 0x80;
const O_DIRECTORY: u64 = 0x10000;
const AT_FDCWD: i32 = -100;
const AT_EMPTY_PATH: u64 = 0x1000;

pub fn init_process_files(pid: u64, parent: u64, stdin_fd: Option<u64>, stdout_fd: Option<u64>) {
    let mut files = OPEN_FILES.lock();
    files.retain(|file| file.pid != pid);
    let input = stdin_fd.and_then(|fd| {
        files
            .iter()
            .find(|file| file.pid == parent && file.fd == fd && file.readable)
    });
    let output = stdout_fd.and_then(|fd| {
        files
            .iter()
            .find(|file| file.pid == parent && file.fd == fd && file.writable)
    });
    let input = input.map(|file| {
        (
            file.kind,
            file.path.clone(),
            file.offset.clone(),
            file.readable,
            file.writable,
            file.append,
            file.handle.clone(),
        )
    });
    let output = output.map(|file| {
        (
            file.kind,
            file.path.clone(),
            file.offset.clone(),
            file.readable,
            file.writable,
            file.append,
            file.handle.clone(),
        )
    });
    for (fd, source, kind, readable, writable) in [
        (0, input, FdKind::Stdin, true, false),
        (1, output, FdKind::Stdout, false, true),
        (2, None, FdKind::Stderr, false, true),
    ] {
        let (kind, path, offset, readable, writable, append, handle) = source
            .map(|(kind, path, offset, readable, writable, append, handle)| {
                (kind, path, offset, readable, writable, append, handle)
            })
            .unwrap_or((
                kind,
                alloc::string::String::new(),
                Arc::new(AtomicUsize::new(0)),
                readable,
                writable,
                false,
                None,
            ));
        if is_refcounted(kind) {
            add_pipe_ref(kind);
        }
        files.push(OpenFile {
            cloexec: false,
            pid,
            fd,
            kind,
            path,
            offset,
            readable,
            writable,
            append,
            handle,
        });
    }
}

const fn errno(e: i64) -> u64 {
    (-e) as u64
}

const MAX_WRITE: usize = 4096;

fn console_write(bytes: &[u8]) {
    let text = alloc::string::String::from_utf8_lossy(bytes);
    {
        let mut serial = crate::serial::SERIAL1.lock();
        let _ = serial.write_str(&text);
    }
    if let Some(console) = crate::console::CONSOLE.lock().as_mut() {
        let _ = console.write_str(&text);
    }
}

const HISTORY_CAP: usize = 32;

static HISTORY: sync::IrqMutex<alloc::collections::VecDeque<alloc::vec::Vec<u8>>> =
    sync::IrqMutex::new(alloc::collections::VecDeque::new());
static DEFERRED_INPUT: sync::IrqMutex<alloc::collections::VecDeque<u8>> =
    sync::IrqMutex::new(alloc::collections::VecDeque::new());
static FOREGROUND_CHILD: AtomicU64 = AtomicU64::new(0);
static CTRL_C_PENDING: AtomicBool = AtomicBool::new(false);
static TERMINAL_READER: AtomicBool = AtomicBool::new(false);
static URANDOM_STATE: AtomicU64 = AtomicU64::new(0);

fn urandom_word() -> u64 {
    if core::arch::x86_64::__cpuid(1).ecx & (1 << 30) != 0 {
        for _ in 0..10 {
            let value: u64;
            let ready: u8;
            unsafe {
                core::arch::asm!("rdrand {value}", "setc {ready}",
                    value = lateout(reg) value, ready = lateout(reg_byte) ready,
                    options(nomem, nostack));
            }
            if ready != 0 {
                return value;
            }
        }
    }
    let mut old = URANDOM_STATE.load(Ordering::Relaxed);
    loop {
        let mut value = if old == 0 {
            0x9E37_79B9_7F4A_7C15 ^ pit::uptime_ms().rotate_left(19) ^ scheduler::current_id()
        } else {
            old
        };
        let tsc_low: u32;
        let tsc_high: u32;
        unsafe {
            core::arch::asm!("rdtsc", out("eax") tsc_low, out("edx") tsc_high, options(nomem, nostack));
        }
        value ^= ((tsc_high as u64) << 32) | tsc_low as u64;
        value ^= value >> 12;
        value ^= value << 25;
        value ^= value >> 27;
        if value == 0 {
            value = 0xA076_1D64_78BD_642F;
        }
        match URANDOM_STATE.compare_exchange_weak(old, value, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return value.wrapping_mul(0x2545_F491_4F6C_DD1D),
            Err(actual) => old = actual,
        }
    }
}

pub fn fill_urandom(out: &mut [u8]) {
    let from_device = crate::drivers::virtio_rng::fill(out);
    for chunk in out[from_device..].chunks_mut(8) {
        let bytes = urandom_word().to_ne_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

fn next_byte() -> u8 {
    loop {
        if let Some(byte) = DEFERRED_INPUT.lock().pop_front() {
            return byte;
        }
        crate::drivers::usb::xhci::poll();
        if let Some(b) = crate::drivers::virtio_input::try_read_byte() {
            return b;
        }
        if let Some(b) = crate::drivers::virtio_console::try_read_byte() {
            return b;
        }
        if let Some(b) = crate::drivers::ps2::try_read_byte() {
            return b;
        }
        if let Some(b) = crate::drivers::usb::xhci::try_read_byte() {
            return b;
        }
        if let Some(b) = crate::serial::SERIAL1.lock().try_read_byte() {
            return b;
        }
        scheduler::yield_now();
    }
}

enum EditAction {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    Unknown,
}

fn decode_escape() -> EditAction {
    if next_byte() != b'[' {
        return EditAction::Unknown;
    }
    match next_byte() {
        b'A' => EditAction::Up,
        b'B' => EditAction::Down,
        b'C' => EditAction::Right,
        b'D' => EditAction::Left,
        b'H' => EditAction::Home,
        b'F' => EditAction::End,
        b'3' => {

            let _ = next_byte(); 
            EditAction::Delete
        }
        _ => EditAction::Unknown,
    }
}

fn replace_line(line: &mut alloc::vec::Vec<u8>, cursor: &mut usize, new_line: alloc::vec::Vec<u8>) {
    cursor_left(*cursor);
    for _ in 0..line.len() {
        console_write(b" ");
    }
    cursor_left(line.len());
    console_write(&new_line);
    *line = new_line;
    *cursor = line.len();
}

fn cursor_left(n: usize) {
    if n == 0 {
        return;
    }
    let mut seq = alloc::vec::Vec::new();
    seq.extend_from_slice(b"\x1b[");
    seq.extend_from_slice(itoa(n).as_bytes());
    seq.push(b'D');
    console_write(&seq);
}

fn itoa(mut n: usize) -> alloc::string::String {
    if n == 0 {
        return alloc::string::String::from("0");
    }
    let mut digits = alloc::vec::Vec::new();
    while n > 0 {
        digits.push(b'0' + (n % 10) as u8);
        n /= 10;
    }
    digits.reverse();
    alloc::string::String::from_utf8(digits).unwrap()
}

fn redraw_tail(line: &[u8], from: usize, cursor: usize) {
    console_write(&line[from..]);
    console_write(b" "); 
    cursor_left(line.len() - cursor + 1);
}

fn complete_line(line: &mut alloc::vec::Vec<u8>, cursor: &mut usize, max: usize) {
    let start = line[..*cursor]
        .iter()
        .rposition(|byte| byte.is_ascii_whitespace())
        .map_or(0, |index| index + 1);
    let Ok(prefix) = core::str::from_utf8(&line[start..*cursor]) else {
        console_write(b"\x07");
        return;
    };
    let mut candidates = alloc::vec::Vec::<alloc::string::String>::new();
    {
        fn walk(
            path: &str,
            prefix: &str,
            out: &mut alloc::vec::Vec<alloc::string::String>,
            depth: usize,
        ) {
            if depth >= 32 || out.len() >= 1024 {
                return;
            }
            let Ok(entries) = crate::vfs::list(path) else {
                return;
            };
            for entry in entries {
                let child = if path == "/" {
                    alloc::format!("/{}", entry.name)
                } else {
                    alloc::format!("{}/{}", path.trim_end_matches('/'), entry.name)
                };
                let candidate = if entry.is_dir {
                    alloc::format!("{}/", child.trim_end_matches('/'))
                } else {
                    child.clone()
                };
                if candidate.starts_with(prefix) {
                    out.push(candidate);
                }
                if entry.is_dir {
                    walk(&child, prefix, out, depth + 1);
                }
            }
        }
        walk("/", prefix, &mut candidates, 0);
    }
    candidates.sort();
    candidates.dedup();
    if candidates.is_empty() {
        console_write(b"\x07");
        return;
    }

    let replacement = if candidates.len() == 1 {
        candidates[0].clone()
    } else {
        let mut common = candidates[0].as_bytes().to_vec();
        for candidate in candidates.iter().skip(1) {
            let shared = common
                .iter()
                .zip(candidate.as_bytes())
                .take_while(|(left, right)| left == right)
                .count();
            common.truncate(shared);
        }
        alloc::string::String::from_utf8(common).unwrap_or_default()
    };
    let suffix_len = line.len().saturating_sub(*cursor);
    let capacity = max.saturating_sub(1 + suffix_len + start);
    let mut bytes = replacement.as_bytes()[..replacement.len().min(capacity)].to_vec();
    if candidates.len() == 1
        && suffix_len == 0
        && !replacement.ends_with('/')
        && start + bytes.len() < max - 1
    {
        bytes.push(b' ');
    }
    if bytes.len() > prefix.len() {
        line.splice(start..*cursor, bytes.iter().copied());
        cursor_left(*cursor - start);
        *cursor = start + bytes.len();
        redraw_tail(line, start, *cursor);
        return;
    }

    if candidates.len() > 1 {
        console_write(b"\n");
        for candidate in candidates.iter().take(16) {
            console_write(candidate.as_bytes());
            console_write(b"  ");
        }
        if candidates.len() > 16 {
            console_write(b"...");
        }
        console_write(b"\n");
        console_write(line);
        cursor_left(line.len().saturating_sub(*cursor));
    } else {
        console_write(b"\x07");
    }
}

fn read_line(max: usize) -> alloc::vec::Vec<u8> {
    let mut line: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if max == 0 {
        return line;
    }
    let mut cursor = 0usize; 
    let mut history_pos: Option<usize> = None; 

    loop {
        let byte = next_byte();

        match byte {
            0x03 => {
                if FOREGROUND_CHILD.load(Ordering::Acquire) == scheduler::current_id() {
                    CTRL_C_PENDING.store(true, Ordering::Release);
                    TERMINAL_READER.store(false, Ordering::Release);
                    loop {
                        scheduler::yield_now();
                    }
                }
                console_write(b"^C\n");
                line.clear();
                line.push(b'\n');
                break;
            }
            b'\r' | b'\n' => {
                console_write(b"\n");
                if line.len() < max {
                    line.push(b'\n');
                }
                break;
            }
            0x1B => {
                match decode_escape() {
                    EditAction::Left => {
                        if cursor > 0 {
                            cursor -= 1;
                            cursor_left(1);
                        }
                    }
                    EditAction::Right => {
                        if cursor < line.len() {
                            console_write(&line[cursor..cursor + 1]);
                            cursor += 1;
                        }
                    }
                    EditAction::Home => {
                        cursor_left(cursor);
                        cursor = 0;
                    }
                    EditAction::End => {
                        console_write(&line[cursor..]);
                        cursor = line.len();
                    }
                    EditAction::Delete => {
                        if cursor < line.len() {
                            line.remove(cursor);
                            redraw_tail(&line, cursor, cursor);
                        }
                    }
                    EditAction::Up => {
                        let history = HISTORY.lock();
                        if history.is_empty() {
                            continue;
                        }
                        let next_pos = match history_pos {
                            None => history.len() - 1,
                            Some(0) => 0,
                            Some(p) => p - 1,
                        };
                        history_pos = Some(next_pos);
                        let entry = history[next_pos].clone();
                        drop(history);
                        replace_line(&mut line, &mut cursor, entry);
                    }
                    EditAction::Down => {
                        let history = HISTORY.lock();
                        match history_pos {
                            None => {} 
                            Some(p) if p + 1 < history.len() => {
                                let next_pos = p + 1;
                                history_pos = Some(next_pos);
                                let entry = history[next_pos].clone();
                                drop(history);
                                replace_line(&mut line, &mut cursor, entry);
                            }
                            Some(_) => {
                                history_pos = None;
                                drop(history);
                                replace_line(&mut line, &mut cursor, alloc::vec::Vec::new());
                            }
                        }
                    }
                    EditAction::Unknown => {}
                }
            }
            b'\t' => complete_line(&mut line, &mut cursor, max),
            0x08 | 0x7F => {

                if cursor > 0 {
                    cursor -= 1;
                    line.remove(cursor);
                    console_write(b"\x08");
                    redraw_tail(&line, cursor, cursor);
                }
            }
            b => {
                if line.len() + 1 < max {
                    if cursor == line.len() {
                        line.push(b);
                        console_write(&[b]);
                        cursor += 1;
                    } else {
                        line.insert(cursor, b);
                        cursor += 1;

                        console_write(&line[cursor - 1..]);
                        for _ in 0..(line.len() - cursor) {
                            console_write(b"\x08");
                        }
                    }
                }
            }
        }
    }

    if line.len() > 1 {
        let mut h = HISTORY.lock();
        let stored = line[..line.len() - 1].to_vec();
        if h.back() != Some(&stored) {
            if h.len() == HISTORY_CAP {
                h.pop_front();
            }
            h.push_back(stored);
        }
    }

    line
}

fn sys_read(fd: u64, buf: u64, len: u64) -> u64 {
    let n = (len as usize).min(MAX_WRITE);
    if n == 0 {
        return 0;
    }
    let pid = scheduler::current_id();
    let kind = {
        let files = OPEN_FILES.lock();
        let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else {
            return errno(EBADF);
        };
        if !file.readable {
            return errno(EBADF);
        }
        file.kind
    };

    if !vmm::validate_user_range(buf, n, true) {
        return errno(EFAULT);
    }
    if let FdKind::PipeRead(pipe_id) = kind {
        return read_pipe(pipe_id, buf, n);
    }
    if let FdKind::Socket(id) = kind {
        return socket::read_fd(id, buf, n);
    }
    if let FdKind::Event(id) = kind {
        return eventfd::read(id, buf, len);
    }
    if let FdKind::Inotify(id) = kind { return inotify::read(id, buf, n); }
    if matches!(kind,FdKind::IoUring(_)){return errno(EBADF)}
    if kind == FdKind::Null {
        return 0;
    }
    if kind == FdKind::Zero || kind == FdKind::Full {
        let data = alloc::vec![0; n];
        if !vmm::copy_to_user(buf, &data) {
            return errno(EFAULT);
        }
        return n as u64;
    }
    if kind == FdKind::Urandom {
        let mut data = alloc::vec![0; n];
        fill_urandom(&mut data);
        if !vmm::copy_to_user(buf, &data) {
            return errno(EFAULT);
        }
        return n as u64;
    }
    if matches!(kind, FdKind::Stdin | FdKind::Console) {
        return match crate::tty::read(n) {
            Ok(data) => {
                if !vmm::copy_to_user(buf, &data) {
                    errno(EFAULT)
                } else {
                    data.len() as u64
                }
            }
            Err(error) => errno(error),
        };
    }
    if kind == FdKind::Dir {
        return errno(EISDIR);
    }
    if kind != FdKind::File {
        return errno(EBADF);
    }
    let mut files = OPEN_FILES.lock();
    let Some(file) = files.iter_mut().find(|f| f.pid == pid && f.fd == fd) else {
        return errno(EBADF);
    };
    let mut data = alloc::vec![0; n];
    let offset = file.offset.load(Ordering::Relaxed);
    let read = match file.file_ref().read_at(offset, &mut data) {
        Ok(n) => n,
        Err(error) => return fs_errno(error),
    };
    if !vmm::copy_to_user(buf, &data[..read]) {
        return errno(EFAULT);
    }
    file.offset.store(offset + read, Ordering::Relaxed);
    read as u64
}

/// Original AstroOS `open`: length-delimited path, strict flag set. Number 9048.
fn sys_open_legacy(path_ptr: u64, path_len: u64, flags: u64) -> u64 {
    let access = flags & 3;
    let allowed = O_WRONLY | O_RDWR | O_CREAT | O_TRUNC | O_APPEND;
    if flags & !allowed != 0
        || access == (O_WRONLY | O_RDWR)
        || flags & (O_TRUNC | O_APPEND) != 0 && access == 0
    {
        return errno(EINVAL);
    }
    let n = path_len as usize;
    if n > MAX_NAME {
        return errno(ENAMETOOLONG);
    }
    let mut path = alloc::vec![0; n];
    if !vmm::copy_from_user(&mut path, path_ptr) {
        return errno(EFAULT);
    }
    let Ok(path) = core::str::from_utf8(&path) else {
        return errno(ENOENT);
    };
    let path = match crate::vfs::resolve_path(path, &process::cwd(scheduler::current_id())) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    open_resolved(path, flags, false, false, false)
}

/// Shared open logic once the path is resolved. `flags` holds only the access mode
/// and O_CREAT/O_TRUNC/O_APPEND; `linux` relaxes the legacy device-flag rules.
fn open_resolved(path: alloc::string::String, flags: u64, linux: bool, excl: bool, must_dir: bool) -> u64 {
    let access = flags & 3;
    let stdfd = match path.as_str() {
        "/dev/stdin" => Some(0),
        "/dev/stdout" => Some(1),
        "/dev/stderr" => Some(2),
        _ => None,
    };
    if let Some(target_fd) = stdfd {
        let pid = scheduler::current_id();
        let mut files = OPEN_FILES.lock();
        let Some(source) = files.iter().find(|f| f.pid == pid && f.fd == target_fd) else {
            return errno(EBADF);
        };
        let kind = source.kind;
        let source_path = source.path.clone();
        let offset = source.offset.clone();
        let readable = source.readable;
        let writable = source.writable;
        let append = source.append;
        let handle = source.handle.clone();
        let fd = (3..).find(|fd| !files.iter().any(|f| f.pid == pid && f.fd == *fd)).unwrap_or(3);
        if is_refcounted(kind) { add_pipe_ref(kind); }
        files.push(OpenFile { cloexec: flags & O_CLOEXEC != 0, pid, fd, kind,
            path: source_path, offset, readable, writable, append, handle });
        return fd;
    }
    let device = match path.as_str() {
        "/device/console" | "/dev/console" | "/dev/tty" => Some(FdKind::Console),
        "/device/null" | "/dev/null" => Some(FdKind::Null),
        "/device/zero" | "/dev/zero" => Some(FdKind::Zero),
        "/dev/full" => Some(FdKind::Full),
        "/device/urandom" | "/dev/urandom" | "/dev/random" => Some(FdKind::Urandom),
        _ => None,
    };
    if let Some(kind) = device {
        if must_dir {
            return errno(ENOTDIR);
        }
        // Linux ignores O_CREAT/O_TRUNC/O_APPEND on character devices
        // (`> /dev/null` opens with O_CREAT|O_TRUNC); the legacy call rejected them.
        if !linux && flags & (O_CREAT | O_TRUNC | O_APPEND) != 0 {
            return errno(EINVAL);
        }
        if linux && excl && flags & O_CREAT != 0 {
            return errno(EEXIST);
        }
        let pid = scheduler::current_id();
        let mut files = OPEN_FILES.lock();
        let fd = (3..)
            .find(|fd| !files.iter().any(|f| f.pid == pid && f.fd == *fd))
            .unwrap_or(3);
        files.push(OpenFile {
            cloexec: flags & O_CLOEXEC != 0,
            pid,
            fd,
            kind,
            path: alloc::string::String::new(),
            offset: Arc::new(AtomicUsize::new(0)),
            readable: access == 0 || access == O_RDWR,
            writable: access == O_WRONLY || access == O_RDWR,
            append: false,
            handle: None,
        });
        return fd;
    }
    if excl && flags & O_CREAT != 0 && crate::vfs::stat(&path).is_ok() {
        return errno(EEXIST);
    }
    if let Ok(info) = crate::vfs::stat(&path) {
        if info.is_dir {
            if access != 0 || flags & (O_CREAT | O_TRUNC | O_APPEND) != 0 {
                return errno(EISDIR);
            }
            let handle = crate::vfs::open_handle(&path);
            let pid = scheduler::current_id();
            let mut files = OPEN_FILES.lock();
            let fd = (3..)
                .find(|fd| !files.iter().any(|f| f.pid == pid && f.fd == *fd))
                .unwrap_or(3);
            files.push(OpenFile {
                cloexec: flags & O_CLOEXEC != 0,
                pid,
                fd,
                kind: FdKind::Dir,
                path,
                offset: Arc::new(AtomicUsize::new(0)),
                readable: true,
                writable: false,
                append: false,
                handle,
            });
            return fd;
        }
    }
    if must_dir && crate::vfs::stat(&path).is_ok() {
        return errno(ENOTDIR);
    }
    let size = match crate::vfs::file_size(&path) {
        Ok(size) => size,
        Err(_) if flags & O_CREAT != 0 => {
            if let Err(error) = crate::vfs::create_file(&path) {
                return fs_errno(error);
            }
            inotify::notify(&path, 0x100);
            0
        }
        Err(_) => return errno(ENOENT),
    };
    if flags & O_TRUNC != 0 {
        if let Err(error) = crate::vfs::truncate(&path) {
            return fs_errno(error);
        }
    }
    let handle = crate::vfs::open_handle(&path);
    let pid = scheduler::current_id();
    let mut files = OPEN_FILES.lock();
    let fd = (3..)
        .find(|fd| !files.iter().any(|f| f.pid == pid && f.fd == *fd))
        .unwrap_or(3);
    let offset = if flags & O_APPEND != 0 && flags & O_TRUNC == 0 {
        size
    } else {
        0
    };
    files.push(OpenFile {
        cloexec: flags & O_CLOEXEC != 0,
        pid,
        fd,
        path,
        offset: Arc::new(AtomicUsize::new(offset)),
        kind: FdKind::File,
        readable: access == 0 || access == O_RDWR,
        writable: access == O_WRONLY || access == O_RDWR,
        append: flags & O_APPEND != 0,
        handle,
    });
    fd
}


/// Resolve a path relative to `dirfd` (AT_FDCWD or an open directory).
fn at_path(dirfd: u64, path: &str) -> Result<alloc::string::String, u64> {
    if path.starts_with('/') || dirfd as i32 == AT_FDCWD {
        return Ok(alloc::string::String::from(path));
    }
    let fd = dirfd & 0xFFFF_FFFF;
    let pid = scheduler::current_id();
    let files = OPEN_FILES.lock();
    let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else {
        return Err(errno(EBADF));
    };
    if !matches!(file.kind, FdKind::Dir) {
        return Err(errno(ENOTDIR));
    }
    // Relative to the directory itself, wherever it has been moved to.
    let base = match &file.handle {
        Some(handle) => handle.current_path().ok_or(errno(ENOENT))?,
        None => file.path.clone(),
    };
    Ok(alloc::format!("{}/{}", base.trim_end_matches('/'), path))
}

/// Linux `open` semantics. O_NOCTTY, O_NONBLOCK, O_CLOEXEC, O_NOFOLLOW,
/// O_LARGEFILE, O_SYNC and similar flags are accepted and ignored.
fn open_linux(path: &str, flags: u64) -> u64 {
    let access = flags & 3;
    if access == 3 {
        return errno(EINVAL);
    }
    let mut kept = access | (flags & (O_CREAT | O_TRUNC));
    if access != 0 {
        kept |= flags & O_APPEND;
    }
    let resolved = match crate::vfs::resolve_path(path, &process::cwd(scheduler::current_id())) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    open_resolved(resolved, kept, true, flags & O_EXCL != 0, flags & O_DIRECTORY != 0)
}

/// Linux `open(path, flags, mode)`: NUL-terminated path; mode is ignored.
fn sys_open(path_ptr: u64, flags: u64, mode: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    open_with_mode(&path, flags, mode)
}

/// `open_linux`, then gives a file this call just created the permissions
/// `mode & ~umask` (only tmpfs keeps them).
fn open_with_mode(path: &str, flags: u64, mode: u64) -> u64 {
    if flags & O_CREAT == 0 {
        return open_linux(path, flags);
    }
    let resolved = crate::vfs::resolve_path(path, &process::cwd(scheduler::current_id())).ok();
    let existed = resolved.as_ref().map_or(true, |p| crate::vfs::stat(p).is_ok());
    let result = open_linux(path, flags);
    if !existed && (result as i64) >= 0 {
        if let Some(created) = resolved {
            let _ = crate::vfs::chmod(&created, (mode & !UMASK.load(Ordering::Relaxed) & 0o7777) as u32);
        }
    }
    result
}

/// Linux `openat(dirfd, path, flags, mode)`.
fn sys_openat(dirfd: u64, path_ptr: u64, flags: u64, mode: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    let path = match at_path(dirfd, &path) { Ok(p) => p, Err(e) => return e };
    open_with_mode(&path, flags, mode)
}

fn read_pipe(id: u64, user_buffer: u64, length: usize) -> u64 {
    loop {
        let (data, eof) = {
            let mut pipes = PIPES.lock();
            let Some(pipe) = pipes.iter_mut().find(|pipe| pipe.id == id) else {
                return errno(EBADF);
            };
            if !pipe.bytes.is_empty() {
                let count = length.min(pipe.bytes.len());
                let data = pipe.bytes.drain(..count).collect::<alloc::vec::Vec<_>>();
                (Some(data), false)
            } else {
                (None, pipe.writers == 0)
            }
        };
        if let Some(data) = data {
            let count = data.len();
            if !vmm::copy_to_user(user_buffer, &data) {
                return errno(EFAULT);
            }
            return count as u64;
        }
        if eof {
            return 0;
        }
        if crate::signal::interrupted() {
            return errno(EINTR);
        }
        scheduler::yield_now();
    }
}

fn sys_pipe_read_available(fd: u64, user_buffer: u64, length: usize) -> u64 {
    if length == 0 { return 0; }
    if length > PIPE_CAPACITY || !vmm::validate_user_range(user_buffer, length, true) {
        return errno(EINVAL);
    }
    let pid = scheduler::current_id();
    let pipe_id = {
        let files = OPEN_FILES.lock();
        let Some(file) = files.iter().find(|file| file.pid == pid && file.fd == fd && file.readable) else {
            return errno(EBADF);
        };
        match file.kind {
            FdKind::PipeRead(id) => id,
            _ => return errno(EINVAL),
        }
    };
    let data = {
        let mut pipes = PIPES.lock();
        let Some(pipe) = pipes.iter_mut().find(|pipe| pipe.id == pipe_id) else {
            return errno(EBADF);
        };
        let count = length.min(pipe.bytes.len());
        pipe.bytes.drain(..count).collect::<alloc::vec::Vec<_>>()
    };
    if !vmm::copy_to_user(user_buffer, &data) { return errno(EFAULT); }
    data.len() as u64
}

fn sys_pipe_write_available(fd: u64, user_buffer: u64, length: usize) -> u64 {
    if length == 0 { return 0; }
    if length > PIPE_CAPACITY || !vmm::validate_user_range(user_buffer, length, false) {
        return errno(EINVAL);
    }
    let pid = scheduler::current_id();
    let pipe_id = {
        let files = OPEN_FILES.lock();
        let Some(file) = files.iter().find(|file| file.pid == pid && file.fd == fd && file.writable) else {
            return errno(EBADF);
        };
        match file.kind { FdKind::PipeWrite(id) => id, _ => return errno(EINVAL) }
    };
    let mut data = alloc::vec![0; length];
    if !vmm::copy_from_user(&mut data, user_buffer) { return errno(EFAULT); }
    let mut pipes = PIPES.lock();
    let Some(pipe) = pipes.iter_mut().find(|pipe| pipe.id == pipe_id) else { return errno(EBADF); };
    if pipe.readers == 0 { return errno(EPIPE); }
    let count = length.min(PIPE_CAPACITY.saturating_sub(pipe.bytes.len()));
    pipe.bytes.extend(data[..count].iter().copied());
    count as u64
}

fn write_pipe(id: u64, data: &[u8]) -> u64 {
    loop {
        let mut pipes = PIPES.lock();
        let Some(pipe) = pipes.iter_mut().find(|pipe| pipe.id == id) else {
            return errno(EPIPE);
        };
        if pipe.readers == 0 {
            return errno(EPIPE);
        }
        let available = PIPE_CAPACITY.saturating_sub(pipe.bytes.len());
        if available > 0 {
            let count = available.min(data.len());
            pipe.bytes.extend(data[..count].iter().copied());
            return count as u64;
        }
        drop(pipes);
        scheduler::yield_now();
    }
}

fn sys_close(fd: u64) -> u64 {
    let pid = scheduler::current_id();
    let kind = {
        let mut files = OPEN_FILES.lock();
        let Some(i) = files.iter().position(|f| f.pid == pid && f.fd == fd) else {
            return errno(EBADF);
        };
        files.swap_remove(i).kind
    };
    if let FdKind::Epoll(id) = kind {
        poll::epoll_close(id);
    }
    drop_pipe_ref(kind);
    0
}

pub fn close_process_files(pid: u64) {
    let mut pipe_refs = alloc::vec::Vec::new();
    OPEN_FILES.lock().retain(|file| {
        if file.pid == pid {
            if is_refcounted(file.kind) {
                pipe_refs.push(file.kind);
            }
            false
        } else {
            true
        }
    });
    for kind in pipe_refs {
        drop_pipe_ref(kind);
    }
    USER_PAGE_ALLOCATIONS
        .lock()
        .retain(|allocation| allocation.pid != pid);
    USER_BRKS.lock().retain(|brk| brk.pid != pid);
    crate::mm::process_exit(pid);
    crate::signal::process_exit(pid);
    poll::process_exit(pid);
    futex::process_exit(pid);
    itimer::process_exit(pid);
}

/// True for descriptors whose object is shared and reference counted.
fn is_refcounted(kind: FdKind) -> bool {
    matches!(
        kind,
        FdKind::PipeRead(_) | FdKind::PipeWrite(_) | FdKind::Event(_) | FdKind::Socket(_) | FdKind::Inotify(_) | FdKind::IoUring(_)
    )
}

const EMFILE: i64 = 24;

/// Adds a descriptor for the calling process on the lowest free number.
fn install_fd(kind: FdKind, readable: bool, writable: bool, cloexec: bool) -> Result<u64, u64> {
    let pid = scheduler::current_id();
    let mut files = OPEN_FILES.lock();
    let fd = (0..MAX_FD)
        .find(|fd| !files.iter().any(|f| f.pid == pid && f.fd == *fd))
        .ok_or(errno(EMFILE))?;
    files.push(OpenFile {
        cloexec,
        pid,
        fd,
        kind,
        path: alloc::string::String::new(),
        offset: Arc::new(AtomicUsize::new(0)),
        readable,
        writable,
        append: false,
        handle: None,
    });
    Ok(fd)
}

fn install_transferred(mut source: OpenFile, cloexec: bool) -> Result<u64,u64> {
    let pid=scheduler::current_id();
    let mut files=OPEN_FILES.lock();
    let fd=(0..MAX_FD).find(|fd|!files.iter().any(|f|f.pid==pid&&f.fd==*fd)).ok_or(errno(EMFILE))?;
    source.pid=pid; source.fd=fd; source.cloexec=cloexec;
    add_pipe_ref(source.kind);
    files.push(source);
    Ok(fd)
}

/// For `mmap`: the path and access of the regular file open on `fd`.
pub fn mmap_file_info(fd: u64) -> Result<(crate::vfs::FileRef, bool, bool), i64> {
    let pid = scheduler::current_id();
    let files = OPEN_FILES.lock();
    let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else { return Err(EBADF); };
    if file.kind != FdKind::File { return Err(19); } // ENODEV
    if !file.readable { return Err(13); } // EACCES
    Ok((file.file_ref(), file.readable, file.writable))
}

fn add_pipe_ref(kind: FdKind) {
    match kind {
        FdKind::Event(id) => return eventfd::add_ref(id),
        FdKind::Inotify(id) => return inotify::add_ref(id),
        FdKind::IoUring(id) => return io_uring::add_ref(id),
        FdKind::Socket(id) => return socket::add_ref(id),
        _ => {}
    }
    let mut pipes = PIPES.lock();
    if let Some(pipe) = pipes.iter_mut().find(|pipe| match kind {
        FdKind::PipeRead(id) | FdKind::PipeWrite(id) => pipe.id == id,
        _ => false,
    }) {
        match kind {
            FdKind::PipeRead(_) => pipe.readers += 1,
            FdKind::PipeWrite(_) => pipe.writers += 1,
            _ => {}
        }
    }
}

fn drop_pipe_ref(kind: FdKind) {
    match kind {
        FdKind::Event(id) => return eventfd::drop_ref(id),
        FdKind::Inotify(id) => return inotify::drop_ref(id),
        FdKind::IoUring(id) => return io_uring::drop_ref(id),
        FdKind::Socket(id) => return socket::drop_ref(id),
        _ => {}
    }
    let id = match kind {
        FdKind::PipeRead(id) | FdKind::PipeWrite(id) => id,
        _ => return,
    };
    let mut pipes = PIPES.lock();
    if let Some(pipe) = pipes.iter_mut().find(|pipe| pipe.id == id) {
        match kind {
            FdKind::PipeRead(_) => pipe.readers = pipe.readers.saturating_sub(1),
            FdKind::PipeWrite(_) => pipe.writers = pipe.writers.saturating_sub(1),
            _ => {}
        }
    }
    pipes.retain(|pipe| pipe.id != id || pipe.readers != 0 || pipe.writers != 0);
}

fn sys_pipe(pointer: u64) -> u64 {
    sys_pipe_sized(pointer, true, false)
}

const O_CLOEXEC: u64 = 0o2000000;
const O_NONBLOCK: u64 = 0o4000;

/// Linux `pipe2`: writes two 32-bit descriptors. Only O_CLOEXEC is accepted
/// (and ignored, since descriptors are not inherited across exec).
fn sys_pipe2(pointer: u64, flags: u64) -> u64 {
    if flags & !O_CLOEXEC != 0 {
        return errno(EINVAL);
    }
    sys_pipe_sized(pointer, false, flags & O_CLOEXEC != 0)
}

/// Creates a pipe. `wide` writes two 64-bit descriptors (native ABI);
/// otherwise two 32-bit ones (Linux `int fds[2]` layout).
fn sys_pipe_sized(pointer: u64, wide: bool, cloexec: bool) -> u64 {
    let element = if wide { 8 } else { 4 };
    if !vmm::validate_user_range(pointer, 2 * element, true) {
        return errno(EFAULT);
    }
    let pid = scheduler::current_id();
    let id = NEXT_PIPE_ID.fetch_add(1, Ordering::Relaxed);
    PIPES.lock().push(PipeState {
        id,
        bytes: alloc::collections::VecDeque::new(),
        readers: 1,
        writers: 1,
    });
    let mut files = OPEN_FILES.lock();
    let read_fd = (3..)
        .find(|fd| !files.iter().any(|file| file.pid == pid && file.fd == *fd))
        .unwrap_or(3);
    let write_fd = (read_fd + 1..)
        .find(|fd| !files.iter().any(|file| file.pid == pid && file.fd == *fd))
        .unwrap_or(read_fd + 1);
    files.push(OpenFile {
        cloexec,
        pid,
        fd: read_fd,
        kind: FdKind::PipeRead(id),
        path: alloc::string::String::new(),
        offset: Arc::new(AtomicUsize::new(0)),
        readable: true,
        writable: false,
        append: false,
        handle: None,
    });
    files.push(OpenFile {
        cloexec,
        pid,
        fd: write_fd,
        kind: FdKind::PipeWrite(id),
        path: alloc::string::String::new(),
        offset: Arc::new(AtomicUsize::new(0)),
        readable: false,
        writable: true,
        append: false,
        handle: None,
    });
    drop(files);
    let mut bytes = [0u8; 16];
    if wide {
        bytes[..8].copy_from_slice(&read_fd.to_le_bytes());
        bytes[8..].copy_from_slice(&write_fd.to_le_bytes());
    } else {
        bytes[..4].copy_from_slice(&(read_fd as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&(write_fd as u32).to_le_bytes());
    }
    if !vmm::copy_to_user(pointer, &bytes[..2 * element]) {
        let _ = sys_close(read_fd);
        let _ = sys_close(write_fd);
        return errno(EFAULT);
    }
    0
}

fn sys_mouse_state(pointer: u64) -> u64 {
    let state = crate::drivers::usb::mouse::state();
    let size = core::mem::size_of_val(&state);
    if !vmm::validate_user_range(pointer, size, true) {
        return errno(EFAULT);
    }
    if !vmm::copy_to_user(pointer, unsafe {
        core::slice::from_raw_parts((&state as *const _) as *const u8, size)
    }) {
        return errno(EFAULT);
    }
    0
}

fn net_errno(error: crate::drivers::e1000::Error) -> u64 {
    use crate::drivers::e1000::Error as N;
    errno(match error {
        N::NoDevice => ENODEV,
        N::LinkDown => ENETDOWN,
        N::Busy => EAGAIN,
        N::TxBusy => ENOBUFS,
        N::Timeout => ETIMEDOUT,
        N::ArpTimeout => EHOSTUNREACH,
        N::InvalidFrame => EINVAL,
        N::TcpReset => ECONNRESET,
        N::TcpNotConnected => ENOTCONN,
    })
}

fn sys_net_info(pointer: u64) -> u64 {
    let info = match crate::drivers::net::info() {
        Ok(info) => info,
        Err(error) => return net_errno(error),
    };
    let bytes = unsafe {
        core::slice::from_raw_parts((&info as *const _) as *const u8, core::mem::size_of_val(&info))
    };
    if !vmm::copy_to_user(pointer, bytes) { return errno(EFAULT); }
    0
}

fn sys_net_send(pointer: u64, length: u64) -> u64 {
    let length = length as usize;
    if !(14..=1518).contains(&length) { return errno(EINVAL); }
    let mut frame = alloc::vec![0u8; length];
    if !vmm::copy_from_user(&mut frame, pointer) { return errno(EFAULT); }
    match crate::drivers::net::transmit(&frame) {
        Ok(()) => length as u64,
        Err(error) => net_errno(error),
    }
}

fn sys_net_receive(pointer: u64, capacity: u64) -> u64 {
    let capacity = (capacity as usize).min(1518);
    if capacity < 14 { return errno(EINVAL); }
    if !vmm::validate_user_range(pointer, capacity, true) { return errno(EFAULT); }
    let mut frame = alloc::vec![0u8; capacity];
    match crate::drivers::net::receive(&mut frame) {
        Ok(Some(length)) => {
            if !vmm::copy_to_user(pointer, &frame[..length]) { return errno(EFAULT); }
            length as u64
        }
        Ok(None) => errno(EAGAIN),
        Err(error) => net_errno(error),
    }
}

fn sys_net_dhcp() -> u64 {
    match crate::network::dhcp() {
        Ok(_) => 0,
        Err(error) => net_errno(error),
    }
}

fn sys_net_config(pointer: u64) -> u64 {
    let config = crate::network::config();
    let bytes = unsafe {
        core::slice::from_raw_parts((&config as *const _) as *const u8, core::mem::size_of_val(&config))
    };
    if !vmm::copy_to_user(pointer, bytes) { return errno(EFAULT); }
    0
}

fn sys_udp_send(destination_ptr: u64, destination_port: u64, payload_ptr: u64, length: u64, source_port: u64) -> u64 {
    let length = length as usize;
    if length > 1472 || destination_port == 0 || destination_port > u16::MAX as u64
        || source_port == 0 || source_port > u16::MAX as u64 { return errno(EINVAL); }
    if crate::network::config().configured == 0 { return errno(EADDRNOTAVAIL); }
    let mut destination = [0u8; 4];
    if !vmm::copy_from_user(&mut destination, destination_ptr) { return errno(EFAULT); }
    let mut payload = alloc::vec![0u8; length];
    if !vmm::copy_from_user(&mut payload, payload_ptr) { return errno(EFAULT); }
    match crate::network::udp_send(destination, destination_port as u16, source_port as u16, &payload) {
        Ok(sent) => sent as u64,
        Err(error) => net_errno(error),
    }
}

fn sys_udp_receive(info_ptr: u64, payload_ptr: u64, capacity: u64) -> u64 {
    let capacity = (capacity as usize).min(1472);
    if !vmm::validate_user_range(info_ptr, 8, true)
        || (capacity != 0 && !vmm::validate_user_range(payload_ptr, capacity, true)) {
        return errno(EFAULT);
    }
    let mut payload = alloc::vec![0u8; capacity];
    match crate::network::udp_receive(&mut payload) {
        Ok(Some((source_ip, source_port, length))) => {
            let mut info = [0u8; 8];
            info[..4].copy_from_slice(&source_ip);
            info[4..6].copy_from_slice(&source_port.to_ne_bytes());
            info[6..8].copy_from_slice(&(length as u16).to_ne_bytes());
            if !vmm::copy_to_user(info_ptr, &info) || !vmm::copy_to_user(payload_ptr, &payload[..length]) { return errno(EFAULT); }
            length as u64
        }
        Ok(None) => errno(EAGAIN),
        Err(error) => net_errno(error),
    }
}

fn sys_net_ping(address_ptr: u64, timeout_ms: u64) -> u64 {
    if timeout_ms == 0 || timeout_ms > 10_000 { return errno(EINVAL); }
    if crate::network::config().configured == 0 { return errno(EADDRNOTAVAIL); }
    let mut address = [0u8; 4];
    if !vmm::copy_from_user(&mut address, address_ptr) { return errno(EFAULT); }
    match crate::network::ping(address, timeout_ms) {
        Ok(Some(elapsed)) => elapsed.saturating_add(1),
        Ok(None) => 0,
        Err(error) => net_errno(error),
    }
}

fn sys_tcp_connect(address_ptr: u64, port: u64) -> u64 {
    if port == 0 || port > u16::MAX as u64 { return errno(EINVAL); }
    if crate::network::config().configured == 0 { return errno(EADDRNOTAVAIL); }
    let mut address = [0u8; 4];
    if !vmm::copy_from_user(&mut address, address_ptr) { return errno(EFAULT); }
    match crate::network::tcp_connect(address, port as u16) {
        Ok(()) => 0,
        Err(error) => net_errno(error),
    }
}

fn sys_tcp_send(pointer: u64, length: u64) -> u64 {
    let length = length as usize;
    if length > 64 * 1024 { return errno(EINVAL); }
    if length == 0 { return 0; }
    if !vmm::validate_user_range(pointer, length, false) { return errno(EFAULT); }
    let mut payload = alloc::vec![0u8; length];
    if !vmm::copy_from_user(&mut payload, pointer) { return errno(EFAULT); }
    match crate::network::tcp_send(&payload) {
        Ok(sent) => sent as u64,
        Err(error) => net_errno(error),
    }
}

fn sys_tcp_receive(pointer: u64, capacity: u64, timeout_ms: u64) -> u64 {
    let capacity = capacity as usize;
    if capacity > 8192 || timeout_ms == 0 || timeout_ms > 30_000 { return errno(EINVAL); }
    if capacity != 0 && !vmm::validate_user_range(pointer, capacity, true) { return errno(EFAULT); }
    let mut payload = alloc::vec![0u8; capacity];
    match crate::network::tcp_receive(&mut payload, timeout_ms) {
        Ok(length) => {
            if length != 0 && !vmm::copy_to_user(pointer, &payload[..length]) { return errno(EFAULT); }
            length as u64
        }
        Err(error) => net_errno(error),
    }
}

fn sys_tcp_close() -> u64 {
    match crate::network::tcp_close() {
        Ok(()) => 0,
        Err(error) => net_errno(error),
    }
}

fn sys_secure_random(pointer: u64, length: u64) -> u64 {
    let length = length as usize;
    if length > 4096 { return errno(EINVAL); }
    if length == 0 { return 0; }
    if !vmm::validate_user_range(pointer, length, true) { return errno(EFAULT); }
    if core::arch::x86_64::__cpuid(1).ecx & (1 << 30) == 0 { return errno(ENOTSUP); }
    let mut output = alloc::vec![0u8; length];
    for chunk in output.chunks_mut(8) {
        let mut ready = false;
        let mut value = 0u64;
        for _ in 0..10 {
            let carry: u8;
            unsafe {
                core::arch::asm!("rdrand {value}", "setc {carry}",
                    value = lateout(reg) value, carry = lateout(reg_byte) carry,
                    options(nomem, nostack));
            }
            if carry != 0 { ready = true; break; }
        }
        if !ready { return errno(EAGAIN); }
        chunk.copy_from_slice(&value.to_ne_bytes()[..chunk.len()]);
    }
    if !vmm::copy_to_user(pointer, &output) { return errno(EFAULT); }
    length as u64
}

fn sys_dns_lookup(name_ptr: u64, name_len: u64, output_ptr: u64) -> u64 {
    let name_len = name_len as usize;
    if name_len == 0 || name_len > 253 { return errno(EINVAL); }
    let mut name = alloc::vec![0u8; name_len];
    if !vmm::copy_from_user(&mut name, name_ptr) { return errno(EFAULT); }
    let name = match core::str::from_utf8(&name) {
        Ok(name) => name,
        Err(_) => return errno(EINVAL),
    };
    match crate::network::resolve_ipv4(name) {
        Ok(Some(address)) => {
            if !vmm::copy_to_user(output_ptr, &address) { return errno(EFAULT); }
            0
        }
        Ok(None) => errno(ENOENT),
        Err(error) => net_errno(error),
    }
}

fn sys_keyboard_event(pointer: u64) -> u64 {
    if !vmm::validate_user_range(pointer, core::mem::size_of::<crate::input::KeyEvent>(), true) {
        return errno(EFAULT);
    }
    let Some(event) = crate::input::pop(scheduler::current_id()) else { return 0; };
    let bytes = unsafe {
        core::slice::from_raw_parts((&event as *const crate::input::KeyEvent) as *const u8,
            core::mem::size_of::<crate::input::KeyEvent>())
    };
    if !vmm::copy_to_user(pointer, bytes) { return errno(EFAULT); }
    1
}

fn sys_keyboard_focus(operation: u64) -> u64 {
    let pid = scheduler::current_id();
    match operation {
        1 => if crate::input::claim(pid) { 0 } else { errno(16) },
        0 => { crate::input::release(pid); 0 },
        _ => errno(EINVAL),
    }
}

fn sys_keyboard_layout(operation: u64) -> u64 {
    match operation {
        0 => crate::input::keyboard_layout() as u64,
        1..=3 => { crate::input::set_keyboard_layout((operation - 1) as u8); 0 }
        _ => errno(EINVAL),
    }
}

fn sys_seek(fd: u64, offset: i64, whence: u64) -> u64 {
    let pid = scheduler::current_id();
    let mut files = OPEN_FILES.lock();
    let Some(file) = files.iter_mut().find(|file| file.pid == pid && file.fd == fd) else {
        return errno(EBADF);
    };
    if file.kind == FdKind::Dir {
        if whence == 0 && offset == 0 {
            file.offset.store(0, Ordering::Relaxed);
            return 0;
        }
        return errno(EINVAL);
    }
    if file.kind != FdKind::File { return errno(ESPIPE); }
    let base = match whence {
        0 => 0usize,
        1 => file.offset.load(Ordering::Relaxed),
        2 => match file.file_ref().size() {
            Ok(size) => size,
            Err(error) => return fs_errno(error),
        },
        _ => return errno(EINVAL),
    };
    let Ok(base) = i64::try_from(base) else { return errno(EINVAL); };
    let Some(next) = base.checked_add(offset).filter(|value| *value >= 0) else {
        return errno(EINVAL);
    };
    file.offset.store(next as usize, Ordering::Relaxed);
    next as u64
}

fn sys_graphics(operation: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> u64 {
    let pid = scheduler::current_id();
    match operation {
        GRAPHICS_ENTER => {
            if !vmm::validate_user_range(a1, 2 * core::mem::size_of::<u32>(), true) {
                return errno(EFAULT);
            }
            let dimensions = {
                let mut guard = crate::console::CONSOLE.lock();
                let Some(console) = guard.as_mut() else {
                    return errno(ENODEV);
                };
                match console.graphics_enter(pid) {
                    Ok((width, height)) => [width as u32, height as u32],
                    Err(crate::console::GraphicsError::Busy) => return errno(16),
                    Err(crate::console::GraphicsError::OutOfMemory) => return errno(ENOMEM),
                }
            };
            if !vmm::copy_to_user(a1, unsafe {
                core::slice::from_raw_parts(
                    dimensions.as_ptr() as *const u8,
                    core::mem::size_of_val(&dimensions),
                )
            }) {
                if let Some(console) = crate::console::CONSOLE.lock().as_mut() {
                    console.graphics_exit(pid);
                }
                return errno(EFAULT);
            }
            0
        }
        GRAPHICS_FILL_RECT => {
            let mut guard = crate::console::CONSOLE.lock();
            let Some(console) = guard.as_mut() else {
                return errno(ENODEV);
            };
            if console.graphics_fill_rect(
                pid,
                a1 as i64,
                a2 as i64,
                a3 as usize,
                a4 as usize,
                a5 as u32,
            ) {
                0
            } else {
                errno(13)
            }
        }
        GRAPHICS_TEXT => {
            let length = a5 as usize;
            if length > GRAPHICS_MAX_TEXT_BYTES {
                return errno(EINVAL);
            }
            let mut buffer = [0u8; GRAPHICS_MAX_TEXT_BYTES];
            if !vmm::copy_from_user(&mut buffer[..length], a4) {
                return errno(EFAULT);
            }
            let Ok(text) = core::str::from_utf8(&buffer[..length]) else {
                return errno(EINVAL);
            };
            let mut guard = crate::console::CONSOLE.lock();
            let Some(console) = guard.as_mut() else {
                return errno(ENODEV);
            };
            if console.graphics_text(pid, a1 as i64, a2 as i64, a3 as u32, text) {
                0
            } else {
                errno(13)
            }
        }
        GRAPHICS_IMAGE => {
            let width = a3 as usize;
            let byte_len = a5 as usize;
            if width == 0 || byte_len == 0 || byte_len % 4 != 0
                || byte_len / 4 > GRAPHICS_MAX_IMAGE_PIXELS || byte_len / 4 < width {
                return errno(EINVAL);
            }
            let mut bytes = alloc::vec::Vec::new();
            if bytes.try_reserve_exact(byte_len).is_err() { return errno(ENOMEM); }
            bytes.resize(byte_len, 0);
            if !vmm::copy_from_user(&mut bytes, a4) { return errno(EFAULT); }
            let mut pixels = alloc::vec::Vec::new();
            if pixels.try_reserve_exact(byte_len / 4).is_err() { return errno(ENOMEM); }
            pixels.extend(bytes.chunks_exact(4).map(|p| u32::from_ne_bytes([p[0], p[1], p[2], p[3]])));
            let mut guard = crate::console::CONSOLE.lock();
            let Some(console) = guard.as_mut() else { return errno(ENODEV); };
            if console.graphics_image(pid, a1 as i64, a2 as i64, width, &pixels) { 0 } else { errno(13) }
        }
        GRAPHICS_BLIT_SCALED => {
            let width = a1 as usize;
            let height = a2 as usize;
            let byte_len = a4 as usize;
            let Some(pixel_count) = width.checked_mul(height) else { return errno(EINVAL); };
            if width == 0 || height == 0 || pixel_count > GRAPHICS_MAX_IMAGE_PIXELS
                || pixel_count.checked_mul(4) != Some(byte_len) {
                return errno(EINVAL);
            }
            let mut pixels = alloc::vec::Vec::new();
            if pixels.try_reserve_exact(pixel_count).is_err() { return errno(ENOMEM); }
            pixels.resize(pixel_count, 0);

            let pixel_bytes = unsafe {
                core::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), byte_len)
            };
            if !vmm::copy_from_user(pixel_bytes, a3) { return errno(EFAULT); }
            let mut guard = crate::console::CONSOLE.lock();
            let Some(console) = guard.as_mut() else { return errno(ENODEV); };
            if console.graphics_blit_scaled(pid, width, height, &pixels) { 0 } else { errno(13) }
        }
        GRAPHICS_PRESENT => {
            let mouse = crate::drivers::usb::mouse::state();
            let mut guard = crate::console::CONSOLE.lock();
            let Some(console) = guard.as_mut() else {
                return errno(ENODEV);
            };
            let cursor = if a1 == 1 { (-32, -32) } else { (mouse.x, mouse.y) };
            if console.graphics_present(pid, cursor) {
                0
            } else {
                errno(13)
            }
        }
        GRAPHICS_EXIT => {
            let mut guard = crate::console::CONSOLE.lock();
            let Some(console) = guard.as_mut() else {
                return errno(ENODEV);
            };
            if console.graphics_exit(pid) {
                0
            } else {
                errno(13)
            }
        }
        GRAPHICS_SET_MODE => {
            use crate::framebuffer::ModeError;
            if a1 > u32::MAX as u64 || a2 > u32::MAX as u64 {
                return errno(EINVAL);
            }
            match crate::framebuffer::set_mode(a1 as u32, a2 as u32) {
                Ok(_) => 0,
                Err(ModeError::NoDriver) => errno(ENODEV),
                Err(ModeError::Invalid) => errno(EINVAL),
                Err(ModeError::Busy) => errno(16),
                Err(ModeError::NoMemory) => errno(ENOMEM),
                Err(ModeError::Rejected) => errno(5),
            }
        }
        _ => errno(EINVAL),
    }
}

fn unmap_user_pages(base: u64, pages: usize) {
    for index in 0..pages {
        let address = base + index as u64 * pmm::PAGE_SIZE;
        if let Some(phys) = vmm::unmap_current_user_page(address) {
            pmm::free_frame(phys);
        }
    }
}

const S_IFREG: u64 = 0o100000;
const S_IFDIR: u64 = 0o040000;
const S_IFCHR: u64 = 0o020000;
const S_IFIFO: u64 = 0o010000;
const S_IFSOCK: u64 = 0o140000;
const S_IFLNK: u64 = 0o120000;
const MAX_FD: u64 = 1024;

const CLOCK_REALTIME: u64 = 0;
const CLOCK_MONOTONIC: u64 = 1;

/// Writes `struct stat { mode: u64, size: u64 }` (16 bytes) to user memory.
fn write_stat(out: u64, mode: u64, size: u64) -> u64 {
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&mode.to_le_bytes());
    bytes[8..].copy_from_slice(&size.to_le_bytes());
    if !vmm::copy_to_user(out, &bytes) {
        return errno(EFAULT);
    }
    0
}

/// (file type bits, size) for a resolved path.
fn stat_lookup(path: &str) -> Result<(u64, u64), u64> {
    if matches!(
        path,
        "/device/console"
            | "/device/null"
            | "/device/zero"
            | "/device/urandom"
            | "/dev/console"
            | "/dev/tty"
            | "/dev/null"
            | "/dev/zero"
            | "/dev/full"
            | "/dev/urandom"
            | "/dev/random"
            | "/dev/stdin"
            | "/dev/stdout"
            | "/dev/stderr"
    ) {
        return Ok((S_IFCHR, 0));
    }
    match crate::vfs::stat(path) {
        Ok(info) if info.is_dir => Ok((S_IFDIR, 0)),
        Ok(info) => Ok((S_IFREG, info.size as u64)),
        Err(error) => Err(fs_errno(error)),
    }
}

/// (file type bits, size, identity string used for st_ino) for an open descriptor.
fn fstat_lookup(fd: u64) -> Result<(u64, u64, alloc::string::String), u64> {
    let pid = scheduler::current_id();
    let (kind, path, fref) = {
        let files = OPEN_FILES.lock();
        let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else {
            return Err(errno(EBADF));
        };
        (file.kind, file.path.clone(), file.file_ref())
    };
    let identity = if path.is_empty() { alloc::format!("<fd{}>", fd) } else { path.clone() };
    match kind {
        FdKind::File => match fref.size() {
            Ok(size) => Ok((S_IFREG, size as u64, identity)),
            Err(error) => Err(fs_errno(error)),
        },
        FdKind::Dir => Ok((S_IFDIR, 0, identity)),
        FdKind::PipeRead(_) | FdKind::PipeWrite(_) => Ok((S_IFIFO, 0, identity)),
        FdKind::Socket(_) => Ok((S_IFSOCK, 0, identity)),
        FdKind::Event(_) => Ok((S_IFREG, 0, identity)),
        _ => Ok((S_IFCHR, 0, identity)),
    }
}

/// Original AstroOS `stat`: length-delimited path, 16-byte result. Number 9049.
fn sys_stat_legacy(path_ptr: u64, path_len: u64, out: u64) -> u64 {
    let n = path_len as usize;
    if n > MAX_NAME {
        return errno(ENAMETOOLONG);
    }
    let mut path = alloc::vec![0; n];
    if !vmm::copy_from_user(&mut path, path_ptr) {
        return errno(EFAULT);
    }
    let Ok(path) = core::str::from_utf8(&path) else {
        return errno(ENOENT);
    };
    let path = match crate::vfs::resolve_path(path, &process::cwd(scheduler::current_id())) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    match stat_lookup(&path) {
        Ok((mode, size)) => write_stat(out, mode, size),
        Err(error) => error,
    }
}

/// Original AstroOS `fstat`: 16-byte result. Number 9050.
fn sys_fstat_legacy(fd: u64, out: u64) -> u64 {
    match fstat_lookup(fd) {
        Ok((mode, size, _)) => write_stat(out, mode, size),
        Err(error) => error,
    }
}

/// Writes a Linux x86_64 `struct stat` (144 bytes). Ownership is always root,
/// timestamps are zero, and permission bits are permissive because permissions
/// are not modeled. st_ino is a hash of the path so distinct files differ.
fn write_linux_stat(out: u64, file_type: u64, size: u64, identity: &str) -> u64 {
    let permissions: u64 = match file_type {
        S_IFCHR => 0o666,
        S_IFIFO => 0o600,
        _ => 0o755,
    };
    let mut inode: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in identity.bytes() {
        inode ^= byte as u64;
        inode = inode.wrapping_mul(0x0000_0100_0000_01b3);
    }
    inode |= 1;
    let nlink: u64 = if file_type == S_IFDIR { 2 } else { 1 };
    let mut st = [0u8; 144];
    let dev = if identity.starts_with('/') { crate::vfs::dev_of(identity) } else { 1 };
    st[0..8].copy_from_slice(&dev.to_le_bytes()); // st_dev (one number per mount)
    st[8..16].copy_from_slice(&inode.to_le_bytes()); // st_ino
    st[16..24].copy_from_slice(&nlink.to_le_bytes()); // st_nlink
    st[24..28].copy_from_slice(&((file_type | permissions) as u32).to_le_bytes()); // st_mode
    // st_uid (28), st_gid (32), padding (36), st_rdev (40..48): zero
    st[48..56].copy_from_slice(&size.to_le_bytes()); // st_size
    st[56..64].copy_from_slice(&4096u64.to_le_bytes()); // st_blksize
    st[64..72].copy_from_slice(&size.div_ceil(512).to_le_bytes()); // st_blocks (512-byte units)
    // st_atime/mtime/ctime (72..120) and reserved (120..144): zero
    if !vmm::copy_to_user(out, &st) {
        return errno(EFAULT);
    }
    0
}

/// Writes a `struct stat` from real inode metadata (tmpfs and symbolic links).
fn write_meta_stat(out: u64, meta: &crate::vfs::Meta) -> u64 {
    use crate::vfs::FileKind;
    let file_type = match meta.kind {
        FileKind::File => S_IFREG,
        FileKind::Dir => S_IFDIR,
        FileKind::Symlink => S_IFLNK,
    };
    let size = meta.size as u64;
    let mut st = [0u8; 144];
    st[0..8].copy_from_slice(&meta.dev.to_le_bytes()); // st_dev
    st[8..16].copy_from_slice(&meta.ino.to_le_bytes()); // st_ino
    st[16..24].copy_from_slice(&(meta.nlink as u64).to_le_bytes()); // st_nlink
    st[24..28].copy_from_slice(&((file_type | (meta.mode & 0o7777) as u64) as u32).to_le_bytes()); // st_mode
    st[28..32].copy_from_slice(&meta.uid.to_le_bytes()); // st_uid
    st[32..36].copy_from_slice(&meta.gid.to_le_bytes()); // st_gid
    st[48..56].copy_from_slice(&size.to_le_bytes()); // st_size
    st[56..64].copy_from_slice(&4096u64.to_le_bytes()); // st_blksize
    st[64..72].copy_from_slice(&size.div_ceil(512).to_le_bytes()); // st_blocks
    for (index, nanos) in [meta.atime_ns, meta.mtime_ns, meta.ctime_ns].into_iter().enumerate() {
        let at = 72 + index * 16; // st_atim, st_mtim, st_ctim
        st[at..at + 8].copy_from_slice(&(nanos / 1_000_000_000).to_le_bytes());
        st[at + 8..at + 16].copy_from_slice(&(nanos % 1_000_000_000).to_le_bytes());
    }
    if !vmm::copy_to_user(out, &st) {
        return errno(EFAULT);
    }
    0
}

/// `stat` (`follow`) and `lstat` (not `follow`): the last component, if it is a
/// symbolic link, is reported as a link by `lstat`.
fn stat_path_linux(path: &str, out: u64, follow: bool) -> u64 {
    let cwd = process::cwd(scheduler::current_id());
    let resolved = if follow {
        crate::vfs::resolve_path(path, &cwd)
    } else {
        crate::vfs::resolve_path_lstat(path, &cwd)
    };
    let path = match resolved {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    match crate::vfs::inode_meta(&path) {
        Ok(Some(meta)) => return write_meta_stat(out, &meta),
        Ok(None) => {}
        Err(error) => return fs_errno(error),
    }
    match stat_lookup(&path) {
        Ok((file_type, size)) => write_linux_stat(out, file_type, size, &path),
        Err(error) => error,
    }
}

/// Linux `stat(path, statbuf)` and `lstat` (symlinks are followed for both).
fn sys_stat(path_ptr: u64, out: u64, follow: bool) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    stat_path_linux(&path, out, follow)
}

/// Linux `fstat(fd, statbuf)`.
/// Inode metadata of the file or directory open on `fd`, read through the
/// open inode so it stays right after a rename or unlink.
fn fd_inode_meta(fd: u64) -> Option<crate::vfs::Meta> {
    let pid = scheduler::current_id();
    let fref = {
        let files = OPEN_FILES.lock();
        let file = files.iter().find(|f| f.pid == pid && f.fd == fd)?;
        if !matches!(file.kind, FdKind::File | FdKind::Dir) {
            return None;
        }
        file.file_ref()
    };
    fref.meta().ok().flatten()
}

fn sys_fstat(fd: u64, out: u64) -> u64 {
    if let Some(meta) = fd_inode_meta(fd) {
        return write_meta_stat(out, &meta);
    }
    match fstat_lookup(fd) {
        Ok((file_type, size, identity)) => write_linux_stat(out, file_type, size, &identity),
        Err(error) => error,
    }
}

/// Linux `newfstatat(dirfd, path, statbuf, flags)`. This is what musl's
/// `stat`/`lstat` and glibc's `fstat` use. Honors AT_FDCWD and AT_EMPTY_PATH.
fn sys_newfstatat(dirfd: u64, path_ptr: u64, out: u64, flags: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return errno(ENOENT);
        }
        return sys_fstat(dirfd & 0xFFFF_FFFF, out);
    }
    let path = match at_path(dirfd, &path) { Ok(p) => p, Err(e) => return e };
    stat_path_linux(&path, out, flags & 0x100 == 0) // AT_SYMLINK_NOFOLLOW
}

/// Linux x86-64 statx. This reports the metadata AstroOS currently stores;
/// birth time, mount id, and attributes remain zero and are omitted from mask.
fn sys_statx(dirfd: u64, path_ptr: u64, flags: u64, mask: u64, out: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    let path = match at_path(dirfd, &path) { Ok(p) => p, Err(e) => return e };
    let resolved = if flags & 0x100 != 0 {
        crate::vfs::resolve_path_lstat(&path, "/")
    } else {
        crate::vfs::resolve_path(&path, "/")
    };
    let path = match resolved { Ok(p) => p, Err(e) => return fs_errno(e) };
    let mut result = [0u8; 256];
    let (kind, mode, ino, nlink, uid, gid, size, atime, mtime, ctime, dev) =
        if let Ok(Some(meta)) = crate::vfs::inode_meta(&path) {
            use crate::vfs::FileKind;
            let ty = match meta.kind { FileKind::File => S_IFREG, FileKind::Dir => S_IFDIR, FileKind::Symlink => S_IFLNK };
            (ty, meta.mode, meta.ino, meta.nlink as u32, meta.uid, meta.gid, meta.size as u64, meta.atime_ns, meta.mtime_ns, meta.ctime_ns, meta.dev)
        } else {
            let (ty, size) = match stat_lookup(&path) { Ok(v) => v, Err(e) => return e };
            let mut ino = 0xcbf2_9ce4_8422_2325u64;
            for byte in path.bytes() { ino ^= byte as u64; ino = ino.wrapping_mul(0x0000_0100_0000_01b3); }
            (ty, if ty == S_IFDIR { 0o755 } else { 0o644 }, ino | 1, if ty == S_IFDIR { 2 } else { 1 }, 0, 0, size as u64, 0, 0, 0, crate::vfs::dev_of(&path))
        };
    let mode = (kind | ((mode as u64) & 0o7777)) as u16;
    result[0..4].copy_from_slice(&(0x07ffu32 & (mask as u32 | 0x7ff)).to_le_bytes());
    result[4..8].copy_from_slice(&4096u32.to_le_bytes());
    result[16..20].copy_from_slice(&nlink.to_le_bytes());
    result[20..24].copy_from_slice(&uid.to_le_bytes()); result[24..28].copy_from_slice(&gid.to_le_bytes());
    result[28..30].copy_from_slice(&mode.to_le_bytes()); result[32..40].copy_from_slice(&ino.to_le_bytes());
    result[40..48].copy_from_slice(&size.to_le_bytes()); result[48..56].copy_from_slice(&size.div_ceil(512).to_le_bytes());
    for (offset, ns) in [(64,atime),(96,ctime),(112,mtime)] {
        result[offset..offset+8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
        result[offset+8..offset+12].copy_from_slice(&((ns % 1_000_000_000) as u32).to_le_bytes());
    }
    result[136..140].copy_from_slice(&(dev as u32).to_le_bytes());
    if !vmm::copy_to_user(out, &result) { return errno(EFAULT); }
    0
}

/// Duplicated descriptors share their open-file offset, as on Linux.
fn duplicate_fd(pid: u64, old: u64, new: Option<u64>) -> Result<u64, u64> {
    let (new_fd, kind, closed) = {
        let mut files = OPEN_FILES.lock();
        let Some(source) = files.iter().find(|f| f.pid == pid && f.fd == old) else {
            return Err(errno(EBADF));
        };
        let copy = OpenFile {
            cloexec: false,
            pid,
            fd: 0,
            kind: source.kind,
            path: source.path.clone(),
            offset: source.offset.clone(),
            readable: source.readable,
            writable: source.writable,
            append: source.append,
            handle: source.handle.clone(),
        };
        let new_fd = match new {
            Some(fd) => fd,
            None => (0..MAX_FD)
                .find(|fd| !files.iter().any(|f| f.pid == pid && f.fd == *fd))
                .ok_or(errno(EBADF))?,
        };
        let closed = files
            .iter()
            .position(|f| f.pid == pid && f.fd == new_fd)
            .map(|index| files.swap_remove(index).kind);
        let kind = copy.kind;
        files.push(OpenFile { fd: new_fd, ..copy });
        (new_fd, kind, closed)
    };
    add_pipe_ref(kind);
    if let Some(closed) = closed {
        drop_pipe_ref(closed);
    }
    Ok(new_fd)
}

fn sys_dup(fd: u64) -> u64 {
    match duplicate_fd(scheduler::current_id(), fd, None) {
        Ok(new_fd) | Err(new_fd) => new_fd,
    }
}

fn sys_dup2(old: u64, new: u64) -> u64 {
    if new >= MAX_FD {
        return errno(EBADF);
    }
    let pid = scheduler::current_id();
    if old == new {
        let exists = OPEN_FILES
            .lock()
            .iter()
            .any(|f| f.pid == pid && f.fd == old);
        return if exists { new } else { errno(EBADF) };
    }
    match duplicate_fd(pid, old, Some(new)) {
        Ok(new_fd) | Err(new_fd) => new_fd,
    }
}

/// Linux-style brk: returns the new break on success and the current break on
/// failure. `brk(0)` queries the current break.
fn sys_brk(addr: u64) -> u64 {
    if vmm::current_cr3() == vmm::kernel_cr3() {
        return errno(ENOMEM);
    }
    let pid = scheduler::current_id();
    // Each process gets its own randomized heap start.
    let base = crate::mm::brk_base(pid);
    let mut brks = USER_BRKS.lock();
    let index = match brks.iter().position(|b| b.pid == pid) {
        Some(index) => index,
        None => {
            brks.push(UserBrk {
                pid,
                base,
                current: base,
                mapped_end: base,
            });
            brks.len() - 1
        }
    };
    let brk = &mut brks[index];
    if addr == 0 || addr < brk.base || addr > brk.base + crate::mm::BRK_SIZE {
        return brk.current;
    }
    let page = pmm::PAGE_SIZE;
    let new_end = (addr + page - 1) & !(page - 1);
    if new_end > brk.mapped_end {
        let first = brk.mapped_end;
        let count = ((new_end - first) / page) as usize;
        let mut mapped = 0usize;
        for i in 0..count {
            let address = first + i as u64 * page;
            let Some(phys) = pmm::alloc_frame_zeroed() else {
                unmap_user_pages(first, mapped);
                return brk.current;
            };
            if !vmm::map_current_user_page(address, phys) {
                pmm::free_frame(phys);
                unmap_user_pages(first, mapped);
                return brk.current;
            }
            mapped += 1;
        }
    } else if new_end < brk.mapped_end {
        unmap_user_pages(new_end, ((brk.mapped_end - new_end) / page) as usize);
    }
    brk.mapped_end = new_end;
    brk.current = addr;
    addr
}

static BOOT_REALTIME_NS: AtomicU64 = AtomicU64::new(0);

fn monotonic_ns() -> u64 {
    if crate::hpet::is_available() {
        crate::hpet::now_ns()
    } else {
        pit::uptime_ms().saturating_mul(1_000_000)
    }
}

pub fn realtime_ns() -> Option<u64> {
    let mono = monotonic_ns();
    let mut offset = BOOT_REALTIME_NS.load(Ordering::Relaxed);
    if offset == 0 {
        let seconds = crate::rtc::unix_seconds()?;
        offset = seconds
            .saturating_mul(1_000_000_000)
            .saturating_sub(mono)
            .max(1);
        BOOT_REALTIME_NS.store(offset, Ordering::Relaxed);
    }
    Some(offset.saturating_add(mono))
}

/// Writes `struct timespec { tv_sec: u64, tv_nsec: u64 }` for the clock.
fn sys_clock_gettime(clock_id: u64, out: u64) -> u64 {
    let ns = match clock_id {
        CLOCK_MONOTONIC => monotonic_ns(),
        CLOCK_REALTIME => match realtime_ns() {
            Some(ns) => ns,
            None => return errno(ENODEV),
        },
        _ => return errno(EINVAL),
    };
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
    bytes[8..].copy_from_slice(&(ns % 1_000_000_000).to_le_bytes());
    if !vmm::copy_to_user(out, &bytes) {
        return errno(EFAULT);
    }
    0
}

const DT_CHR: u8 = 2;
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;

/// Linux `getdents64`: fills `buf` with `struct linux_dirent64` records
/// (d_ino u64, d_off i64, d_reclen u16, d_type u8, NUL-terminated name,
/// padded to 8 bytes). Includes `.` and `..` first.
fn sys_getdents64(fd: u64, buf: u64, len: u64) -> u64 {
    let len = (len as usize).min(64 * 1024);
    if len < 32 {
        return errno(EINVAL);
    }
    let pid = scheduler::current_id();
    let (path, fref, start) = {
        let files = OPEN_FILES.lock();
        let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else {
            return errno(EBADF);
        };
        if file.kind != FdKind::Dir {
            return errno(ENOTDIR);
        }
        (file.path.clone(), file.file_ref(), file.offset.load(Ordering::Relaxed))
    };
    let listing = match fref.list() {
        Ok(listing) => listing,
        Err(error) => return fs_errno(error),
    };
    let mut entries: alloc::vec::Vec<(alloc::string::String, u8)> = alloc::vec![
        (alloc::string::String::from("."), DT_DIR),
        (alloc::string::String::from(".."), DT_DIR),
    ];
    for entry in listing {
        let kind = if entry.is_dir {
            DT_DIR
        } else if path == "/dev" || path.starts_with("/dev/") {
            DT_CHR
        } else {
            DT_REG
        };
        entries.push((entry.name, kind));
    }

    let mut out: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let mut index = start;
    while index < entries.len() {
        let (name, kind) = &entries[index];
        let reclen = (19 + name.len() + 1 + 7) & !7;
        if out.len() + reclen > len {
            break;
        }
        let record_start = out.len();
        out.extend_from_slice(&(index as u64 + 1).to_le_bytes());
        out.extend_from_slice(&(index as i64 + 1).to_le_bytes());
        out.extend_from_slice(&(reclen as u16).to_le_bytes());
        out.push(*kind);
        out.extend_from_slice(name.as_bytes());
        out.resize(record_start + reclen, 0);
        index += 1;
    }
    if out.is_empty() && index < entries.len() {
        return errno(EINVAL);
    }
    if !out.is_empty() && !vmm::copy_to_user(buf, &out) {
        return errno(EFAULT);
    }
    let mut files = OPEN_FILES.lock();
    if let Some(file) = files.iter_mut().find(|f| f.pid == pid && f.fd == fd) {
        file.offset.store(index, Ordering::Relaxed);
    }
    out.len() as u64
}

const SYSLOG_READ_ALL: u64 = 3;
const SYSLOG_READ_CLEAR: u64 = 4;
const SYSLOG_CLEAR: u64 = 5;
const SYSLOG_SIZE_UNREAD: u64 = 9;
const SYSLOG_SIZE_BUFFER: u64 = 10;

/// Linux `syslog`/`klogctl` subset for the kernel message buffer.
fn sys_syslog(kind: u64, buf: u64, len: u64) -> u64 {
    match kind {
        SYSLOG_READ_ALL | SYSLOG_READ_CLEAR => {
            let length = (len as usize).min(crate::kmsg::CAPACITY);
            if length == 0 {
                return 0;
            }
            let mut data = alloc::vec![0u8; length];
            let copied = crate::kmsg::copy_tail(&mut data);
            if !vmm::copy_to_user(buf, &data[..copied]) {
                return errno(EFAULT);
            }
            if kind == SYSLOG_READ_CLEAR {
                crate::kmsg::clear();
            }
            copied as u64
        }
        SYSLOG_CLEAR => {
            crate::kmsg::clear();
            0
        }
        SYSLOG_SIZE_UNREAD => crate::kmsg::len() as u64,
        SYSLOG_SIZE_BUFFER => crate::kmsg::CAPACITY as u64,
        _ => errno(EINVAL),
    }
}

fn sys_getppid() -> u64 {
    process::parent(scheduler::current_id())
}

/// Linux `nanosleep`: `req` points at `{ tv_sec: u64, tv_nsec: u64 }`.
fn sys_nanosleep(req: u64, rem: u64) -> u64 {
    let mut bytes = [0u8; 16];
    if !vmm::copy_from_user(&mut bytes, req) {
        return errno(EFAULT);
    }
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let nanos = i64::from_le_bytes(bytes[8..].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return errno(EINVAL);
    }
    sleep_relative_ns((seconds as u64).saturating_mul(1_000_000_000).saturating_add(nanos as u64), rem)
}

fn sleep_relative_ns(duration: u64, rem: u64) -> u64 {
    let deadline = monotonic_ns().saturating_add(duration);
    loop {
        let now = monotonic_ns();
        if now >= deadline { break; }
        if crate::signal::interrupted() {
            if rem != 0 {
                let left = deadline - now;
                let mut bytes = [0u8; 16];
                bytes[..8].copy_from_slice(&((left / 1_000_000_000) as i64).to_ne_bytes());
                bytes[8..].copy_from_slice(&((left % 1_000_000_000) as i64).to_ne_bytes());
                if !vmm::copy_to_user(rem, &bytes) { return errno(EFAULT); }
            }
            return errno(EINTR);
        }
        scheduler::sleep_ms(1);
    }
    if rem != 0 && !vmm::copy_to_user(rem, &[0u8; 16]) { return errno(EFAULT); }
    0
}

/// Linux `uname`: six 65-byte NUL-padded fields.
fn sys_uname(out: u64) -> u64 {
    let fields: [&str; 6] = [
        "AstroOS",
        "astro",
        env!("CARGO_PKG_VERSION"),
        "AstroOS Kernel",
        "x86_64",
        "(none)",
    ];
    let mut bytes = [0u8; 6 * 65];
    for (index, field) in fields.iter().enumerate() {
        let text = field.as_bytes();
        let length = text.len().min(64);
        bytes[index * 65..index * 65 + length].copy_from_slice(&text[..length]);
    }
    if !vmm::copy_to_user(out, &bytes) {
        return errno(EFAULT);
    }
    0
}

const ARCH_SET_FS: u64 = 0x1002;
const ARCH_GET_FS: u64 = 0x1003;

/// Linux `arch_prctl`: only the FS base (thread-local storage) is supported.
fn sys_arch_prctl(code: u64, value: u64) -> u64 {
    match code {
        ARCH_SET_FS => {
            // Must be a canonical user-space address.
            if value >= vmm::USER_SPACE_END {
                return errno(EPERM);
            }
            scheduler::set_fs_base(value);
            0
        }
        ARCH_GET_FS => {
            if !vmm::copy_to_user(value, &scheduler::fs_base().to_le_bytes()) {
                return errno(EFAULT);
            }
            0
        }
        _ => errno(EINVAL),
    }
}

const TCGETS: u64 = 0x5401;
const TCSETS: u64 = 0x5402;
const TCSETSW: u64 = 0x5403;
const TCSETSF: u64 = 0x5404;
const TIOCGPGRP: u64 = 0x540F;
const TIOCSPGRP: u64 = 0x5410;
const TIOCGWINSZ: u64 = 0x5413;
const TIOCSWINSZ: u64 = 0x5414;
const FIONREAD: u64 = 0x541B;
const FIONBIO: u64 = 0x5421;
const TERMIOS_SIZE: usize = 36;

/// Foreground process group of the console (0 = not set yet). Placeholder until
/// the TTY layer owns this.
static TTY_FOREGROUND_PGID: AtomicU64 = AtomicU64::new(0);

/// Linux `ioctl`. The console is a line-edited terminal owned by the kernel,
/// so terminal settings are reported with canonical defaults and writes are
/// accepted but not applied. Anything else answers ENOTTY.
fn sys_ioctl(fd: u64, request: u64, arg: u64) -> u64 {
    let pid = scheduler::current_id();
    let (kind, remaining) = {
        let files = OPEN_FILES.lock();
        let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else {
            return errno(EBADF);
        };
        let remaining = match file.kind {
            FdKind::File => file.file_ref().size()
                .map(|size| size.saturating_sub(file.offset.load(Ordering::Relaxed)))
                .unwrap_or(0),
            _ => 0,
        };
        (file.kind, remaining)
    };
    let is_tty = matches!(
        kind,
        FdKind::Stdin | FdKind::Stdout | FdKind::Stderr | FdKind::Console
    );

    if request == FIONREAD {
        let available = match kind {
            FdKind::PipeRead(id) => PIPES
                .lock()
                .iter()
                .find(|pipe| pipe.id == id)
                .map(|pipe| pipe.bytes.len())
                .unwrap_or(0),
            FdKind::File => remaining,
            FdKind::Socket(id) => socket::pending_bytes(id),
            _ if is_tty => crate::tty::input_available(),
            _ => return errno(ENOTTY),
        };
        return if vmm::copy_to_user(arg, &(available as u32).to_le_bytes()) {
            0
        } else {
            errno(EFAULT)
        };
    }
    if request == FIONBIO {
        let mut raw = [0u8; 4];
        if !vmm::copy_from_user(&mut raw, arg) {
            return errno(EFAULT);
        }
        let on = u32::from_le_bytes(raw) != 0;
        return match kind {
            FdKind::Socket(id) => { socket::set_nonblock(id, on); 0 }
            FdKind::Event(id) => { eventfd::set_nonblock(id, on); 0 }
            _ => errno(ENOTTY),
        };
    }
    if !is_tty {
        return errno(ENOTTY);
    }
    crate::tty::ioctl(pid, request, arg)
}

fn sys_alloc_pages(page_count: u64) -> u64 {
    let pages = page_count as usize;
    if page_count == 0 || pages > MAX_USER_ALLOCATION_PAGES {
        return errno(EINVAL);
    }
    if vmm::current_cr3() == vmm::kernel_cr3() {
        return errno(ENOMEM);
    }

    let pid = scheduler::current_id();
    let mut allocations = USER_PAGE_ALLOCATIONS.lock();
    let process_page_limit = MAX_USER_HEAP_PAGES;
    let current_pages: usize = allocations
        .iter()
        .filter(|allocation| allocation.pid == pid)
        .map(|allocation| allocation.pages)
        .sum();
    if current_pages > process_page_limit.saturating_sub(pages) {
        return errno(ENOMEM);
    }

    let bytes = pages as u64 * pmm::PAGE_SIZE;
    let mut base = USER_HEAP_BASE;
    let base = loop {
        let Some(end) = base.checked_add(bytes) else {
            return errno(ENOMEM);
        };
        if end > USER_HEAP_END {
            return errno(ENOMEM);
        }

        if let Some(overlap) = allocations.iter().find(|allocation| {
            allocation.pid == pid
                && allocation.base < end
                && allocation.base + allocation.pages as u64 * pmm::PAGE_SIZE > base
        }) {
            base = overlap.base + overlap.pages as u64 * pmm::PAGE_SIZE;
            continue;
        }

        let occupied = (0..pages)
            .find(|index| vmm::current_user_page_mapped(base + *index as u64 * pmm::PAGE_SIZE));
        if let Some(index) = occupied {
            base += (index as u64 + 1) * pmm::PAGE_SIZE;
            continue;
        }
        break base;
    };

    let mut mapped = 0usize;
    for index in 0..pages {
        let address = base + index as u64 * pmm::PAGE_SIZE;
        let Some(phys) = pmm::alloc_frame_zeroed() else {
            unmap_user_pages(base, mapped);
            return errno(ENOMEM);
        };
        if !vmm::map_current_user_page(address, phys) {
            pmm::free_frame(phys);
            unmap_user_pages(base, mapped);
            return errno(ENOMEM);
        }
        mapped += 1;
    }

    allocations.push(UserPageAllocation { pid, base, pages });
    base
}

fn sys_free_pages(base: u64, page_count: u64) -> u64 {
    let pages = page_count as usize;
    if base & (pmm::PAGE_SIZE - 1) != 0 || page_count == 0 || pages > MAX_USER_ALLOCATION_PAGES {
        return errno(EINVAL);
    }
    let pid = scheduler::current_id();
    let mut allocations = USER_PAGE_ALLOCATIONS.lock();
    let Some(index) = allocations.iter().position(|allocation| {
        allocation.pid == pid && allocation.base == base && allocation.pages == pages
    }) else {
        return errno(EINVAL);
    };

    if (0..pages)
        .any(|offset| !vmm::current_user_page_mapped(base + offset as u64 * pmm::PAGE_SIZE))
    {
        return errno(EINVAL);
    }
    allocations.swap_remove(index);
    unmap_user_pages(base, pages);
    0
}

fn sys_kill(pid: u64, signal: u64) -> u64 {
    match crate::signal::sys_kill(pid, signal) {
        Ok(value) => value,
        Err(error) => errno(error),
    }
}

fn sys_tkill(tid: u64, signo: u64) -> u64 {
    let Some(tgid) = scheduler::process_for_tid(tid) else { return errno(ESRCH) };
    signal_result(crate::signal::sys_tgkill(tgid, tid, signo))
}

fn signal_result(value: Result<u64, i64>) -> u64 {
    value.unwrap_or_else(errno)
}

fn signal_context(frame: &SyscallFrame) -> crate::signal::Context {
    crate::signal::Context {
        rax: frame.rax,
        rdi: frame.rdi,
        rsi: frame.rsi,
        rdx: frame.rdx,
        r10: frame.r10,
        r8: frame.r8,
        r9: frame.r9,
        rip: frame.rip,
        rflags: frame.rflags,
        rsp: frame.user_rsp,
    }
}

fn apply_signal_context(frame: &mut SyscallFrame, ctx: &crate::signal::Context) {
    frame.rax = ctx.rax;
    frame.rdi = ctx.rdi;
    frame.rsi = ctx.rsi;
    frame.rdx = ctx.rdx;
    frame.r10 = ctx.r10;
    frame.r8 = ctx.r8;
    frame.r9 = ctx.r9;
    frame.rip = ctx.rip;
    frame.rflags = ctx.rflags;
    frame.user_rsp = ctx.rsp;
}

fn deliver_signals(frame: &mut SyscallFrame) {
    if !crate::signal::interrupted() {
        return;
    }
    let mut ctx = signal_context(frame);
    crate::signal::deliver_on_syscall_return(&mut ctx);
    apply_signal_context(frame, &ctx);
}

fn sys_sigreturn(frame: &mut SyscallFrame) {
    let mut ctx = signal_context(frame);
    match crate::signal::sigreturn(&mut ctx) {
        Ok(()) => apply_signal_context(frame, &ctx),
        // A forged or damaged signal frame: Linux kills the process with SIGSEGV.
        Err(_) => process::exit_current(139),
    }
}

fn copy_user_string(ptr: u64) -> Result<alloc::string::String, u64> {
    let mut bytes = alloc::vec::Vec::new();
    for i in 0..=MAX_NAME {
        let mut byte = [0u8; 1];
        let address = ptr.checked_add(i as u64).ok_or(errno(EFAULT))?;
        if !vmm::copy_from_user(&mut byte, address) {
            return Err(errno(EFAULT));
        }
        if byte[0] == 0 {
            return core::str::from_utf8(&bytes)
                .map(alloc::string::String::from)
                .map_err(|_| errno(EINVAL));
        }
        if i == MAX_NAME {
            return Err(errno(ENAMETOOLONG));
        }
        bytes.push(byte[0]);
    }
    Err(errno(ENAMETOOLONG))
}

fn copy_user_vector(
    ptr: u64,
    fallback: Option<alloc::string::String>,
) -> Result<alloc::vec::Vec<alloc::string::String>, u64> {
    if ptr == 0 {
        return Ok(fallback.into_iter().collect());
    }
    let mut values = alloc::vec::Vec::new();
    for i in 0..32usize {
        let mut raw = [0u8; 8];
        let address = ptr.checked_add((i * 8) as u64).ok_or(errno(EFAULT))?;
        if !vmm::copy_from_user(&mut raw, address) {
            return Err(errno(EFAULT));
        }
        let string_ptr = u64::from_ne_bytes(raw);
        if string_ptr == 0 {
            return Ok(values);
        }
        values.push(copy_user_string(string_ptr)?);
    }
    Err(errno(E2BIG))
}

fn sys_exec(path_ptr: u64, path_len: u64, argv_ptr: u64, env_ptr: u64) -> u64 {
    sys_exec_with_io(path_ptr, path_len, argv_ptr, env_ptr, None, None)
}

fn sys_exec_io(
    path_ptr: u64,
    path_len: u64,
    argv_ptr: u64,
    env_ptr: u64,
    stdin_fd: u64,
    stdout_fd: u64,
) -> u64 {
    let input = (stdin_fd != u64::MAX).then_some(stdin_fd);
    let output = (stdout_fd != u64::MAX).then_some(stdout_fd);
    sys_exec_with_io(path_ptr, path_len, argv_ptr, env_ptr, input, output)
}

fn sys_exec_with_io(
    path_ptr: u64,
    path_len: u64,
    argv_ptr: u64,
    env_ptr: u64,
    stdin_fd: Option<u64>,
    stdout_fd: Option<u64>,
) -> u64 {
    let n = path_len as usize;
    if n > MAX_NAME {
        return errno(ENAMETOOLONG);
    }
    let mut path = alloc::vec![0; n];
    if !vmm::copy_from_user(&mut path, path_ptr) {
        return errno(EFAULT);
    }
    let Ok(path) = core::str::from_utf8(&path) else {
        return errno(ENOENT);
    };
    let path = match crate::vfs::resolve_path(path, &process::cwd(scheduler::current_id())) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    let argv = match copy_user_vector(argv_ptr, Some(path.clone())) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let env = match copy_user_vector(env_ptr, None) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let parent = scheduler::current_id();
    if let Some(fd) = stdin_fd {
        if !OPEN_FILES
            .lock()
            .iter()
            .any(|file| file.pid == parent && file.fd == fd && file.readable)
        {
            return errno(EBADF);
        }
    }
    if let Some(fd) = stdout_fd {
        if !OPEN_FILES
            .lock()
            .iter()
            .any(|file| file.pid == parent && file.fd == fd && file.writable)
        {
            return errno(EBADF);
        }
    }
    let spawned = process::spawn_with_io(&path, &argv, &env, stdin_fd, stdout_fd);
    match spawned {
        Ok(pid) => pid,
        Err(process::SpawnError::NotFound) => errno(ENOENT),
        Err(process::SpawnError::Elf(_)) => errno(ENOEXEC),
        Err(process::SpawnError::NoMemory) => errno(ENOMEM),
        Err(process::SpawnError::NoThread) => errno(EAGAIN),
        Err(process::SpawnError::ArgsTooBig) => errno(E2BIG),
    }
}

/// Reads a NUL-terminated user string of up to `max` bytes (no 255-byte cap).
fn copy_user_string_max(ptr: u64, max: usize) -> Result<alloc::string::String, u64> {
    let mut bytes = alloc::vec::Vec::new();
    loop {
        let mut byte = [0u8; 1];
        let address = ptr.checked_add(bytes.len() as u64).ok_or(errno(EFAULT))?;
        if !vmm::copy_from_user(&mut byte, address) {
            return Err(errno(EFAULT));
        }
        if byte[0] == 0 {
            return core::str::from_utf8(&bytes).map(alloc::string::String::from).map_err(|_| errno(EINVAL));
        }
        if bytes.len() >= max {
            return Err(errno(E2BIG));
        }
        bytes.push(byte[0]);
    }
}

/// Reads a NULL-terminated `char *[]` for `execve` (up to 1024 entries).
fn copy_exec_vector(ptr: u64) -> Result<alloc::vec::Vec<alloc::string::String>, u64> {
    let mut values = alloc::vec::Vec::new();
    if ptr == 0 {
        return Ok(values);
    }
    let mut total = 0usize;
    for i in 0..1024u64 {
        let mut raw = [0u8; 8];
        let address = ptr.checked_add(i * 8).ok_or(errno(EFAULT))?;
        if !vmm::copy_from_user(&mut raw, address) {
            return Err(errno(EFAULT));
        }
        let string_ptr = u64::from_ne_bytes(raw);
        if string_ptr == 0 {
            return Ok(values);
        }
        let value = copy_user_string_max(string_ptr, 32 * 1024)?;
        total += value.len() + 1;
        if total > 64 * 1024 {
            return Err(errno(E2BIG));
        }
        values.push(value);
    }
    Err(errno(E2BIG))
}

fn spawn_errno(error: process::SpawnError) -> u64 {
    match error {
        process::SpawnError::NotFound => errno(ENOENT),
        process::SpawnError::Elf(_) => errno(ENOEXEC),
        process::SpawnError::NoMemory => errno(ENOMEM),
        process::SpawnError::NoThread => errno(EAGAIN),
        process::SpawnError::ArgsTooBig => errno(E2BIG),
    }
}

/// execve(path, argv, envp): replaces the process image in place (same pid).
/// Everything fallible happens before the old image is touched.
fn sys_execve(frame: &mut SyscallFrame) -> u64 {
    let pid = scheduler::current_id();
    let path = match copy_user_string_max(frame.rdi, 4096) { Ok(p) => p, Err(e) => return e };
    if path.is_empty() {
        return errno(ENOENT);
    }
    let path = match crate::vfs::resolve_path(&path, &process::cwd(pid)) {
        Ok(p) => p,
        Err(e) => return fs_errno(e),
    };
    // A file without any execute bit (tmpfs keeps modes) cannot be run, so the
    // shell reports "Permission denied" instead of trying it as a script.
    if let Ok(Some(meta)) = crate::vfs::inode_meta(&path) {
        if meta.kind != crate::vfs::FileKind::File || meta.mode & 0o111 == 0 {
            return errno(EACCES);
        }
    }
    let mut argv = match copy_exec_vector(frame.rsi) { Ok(v) => v, Err(e) => return e };
    let env = match copy_exec_vector(frame.rdx) { Ok(v) => v, Err(e) => return e };
    if argv.is_empty() {
        argv.push(path.clone());
    }
    let image = match process::prepare_exec(&path, &argv, &env) {
        Ok(image) => image,
        Err(e) => return spawn_errno(e),
    };
    let (entry, rsp) = (image.entry, image.rsp);
    process::commit_exec(&path, image);

    // Return straight into the new program with a clean register file.
    frame.rbx = 0; frame.rbp = 0; frame.r12 = 0; frame.r13 = 0; frame.r14 = 0; frame.r15 = 0;
    frame.rdi = 0; frame.rsi = 0; frame.rdx = 0; frame.r10 = 0; frame.r8 = 0; frame.r9 = 0;
    frame.rip = entry;
    frame.user_rsp = rsp;
    frame.rflags = 0x202;
    0
}

/// fork/vfork/clone without threads: the child gets a full copy of the
/// address space (CLONE_VM/CLONE_VFORK are treated as plain fork).
fn do_fork(frame: &SyscallFrame, child_rsp: u64, tls: Option<u64>) -> u64 {
    let regs = scheduler::UserRegs {
        rbx: frame.rbx, rbp: frame.rbp, r12: frame.r12, r13: frame.r13, r14: frame.r14, r15: frame.r15,
        rdi: frame.rdi, rsi: frame.rsi, rdx: frame.rdx, r10: frame.r10, r8: frame.r8, r9: frame.r9,
        rip: frame.rip,
        rflags: frame.rflags,
        rsp: if child_rsp != 0 { child_rsp } else { frame.user_rsp },
        fs_base: tls.unwrap_or_else(scheduler::fs_base),
    };
    match process::fork_current(regs) {
        Ok(pid) => pid,
        Err(e) => errno(e),
    }
}

fn sys_clone(frame: &SyscallFrame) -> u64 {
    const CLONE_VM: u64 = 0x0000_0100;
    const CLONE_SIGHAND: u64 = 0x0000_0800;
    const CLONE_THREAD: u64 = 0x0001_0000;
    const CLONE_SETTLS: u64 = 0x0008_0000;
    const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
    const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
    const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
    let flags = frame.rdi;
    if flags & CLONE_THREAD != 0 {
        if flags & (CLONE_VM | CLONE_SIGHAND) != (CLONE_VM | CLONE_SIGHAND)
            || frame.rsi == 0
            || frame.rsi > vmm::USER_SPACE_END
            || !vmm::validate_user_range(frame.rsi - 1, 1, true)
        {
            return errno(EINVAL);
        }
        if (flags & CLONE_PARENT_SETTID != 0 && !vmm::validate_user_range(frame.rdx, 4, true))
            || (flags & CLONE_CHILD_SETTID != 0
                && (frame.r10 == 0 || !vmm::validate_user_range(frame.r10, 4, true)))
            || (flags & CLONE_CHILD_CLEARTID != 0 && frame.r10 != 0
                && !vmm::validate_user_range(frame.r10, 4, true))
        {
            return errno(EFAULT);
        }
        let irq_state = crate::sync::irq_save();
        let Some(aspace) = scheduler::current_aspace() else {
            crate::sync::irq_restore(irq_state);
            return errno(EINVAL);
        };
        let regs = scheduler::UserRegs {
            rbx: frame.rbx, rbp: frame.rbp, r12: frame.r12, r13: frame.r13,
            r14: frame.r14, r15: frame.r15, rdi: frame.rdi, rsi: frame.rsi,
            rdx: frame.rdx, r10: frame.r10, r8: frame.r8, r9: frame.r9,
            rip: frame.rip, rflags: frame.rflags, rsp: frame.rsi,
            fs_base: if flags & CLONE_SETTLS != 0 { frame.r8 } else { scheduler::fs_base() },
        };
        let Some(child) = scheduler::spawn_cloned(scheduler::current_id(), aspace, regs) else {
            crate::sync::irq_restore(irq_state);
            return errno(11);
        };
        crate::signal::clone_thread(scheduler::current_id(), scheduler::current_tid(), child);
        if flags & CLONE_PARENT_SETTID != 0 && !vmm::copy_to_user(frame.rdx, &(child as u32).to_ne_bytes()) {
            let _ = scheduler::kill_thread(child);
            crate::signal::thread_exit(child);
            crate::sync::irq_restore(irq_state);
            return errno(EFAULT);
        }
        if flags & CLONE_CHILD_SETTID != 0 {
            // The thread starts only after the parent returns to userspace.
            if frame.r10 != 0 && !vmm::copy_to_user(frame.r10, &(child as u32).to_ne_bytes()) {
                let _ = scheduler::kill_thread(child);
                crate::signal::thread_exit(child);
                crate::sync::irq_restore(irq_state);
                return errno(EFAULT);
            }
        }
        if flags & CLONE_CHILD_CLEARTID != 0 { scheduler::set_clear_tid(child, frame.r10); }
        crate::sync::irq_restore(irq_state);
        return child;
    }
    let tls = (flags & CLONE_SETTLS != 0).then_some(frame.r8);
    let child = do_fork(frame, frame.rsi, tls);
    if (child as i64) > 0 && flags & CLONE_PARENT_SETTID != 0 {
        let _ = vmm::copy_to_user(frame.rdx, &(child as u32).to_ne_bytes());
    }
    child
}

/// Linux clone3's stable first 64 bytes of struct clone_args.
fn sys_clone3(args_ptr: u64, size: u64, frame: &SyscallFrame) -> u64 {
    if size < 64 { return errno(EINVAL); }
    let mut args = [0u8; 64];
    if !vmm::copy_from_user(&mut args, args_ptr) { return errno(EFAULT); }
    let get = |at: usize| u64::from_le_bytes(args[at..at + 8].try_into().unwrap());
    let flags = get(0);
    let exit_signal = get(32);
    if exit_signal > 64 || get(8) != 0 { return errno(EINVAL); }
    let stack = get(40);
    let stack_size = get(48);
    let child_rsp = if stack == 0 { 0 } else { match stack.checked_add(stack_size) { Some(v) => v, None => return errno(EINVAL) } };
    let clone_frame = SyscallFrame {
        rbx: frame.rbx, rbp: frame.rbp, r12: frame.r12, r13: frame.r13, r14: frame.r14, r15: frame.r15,
        rax: frame.rax, rdi: flags | exit_signal, rsi: child_rsp, rdx: get(24),
        r10: get(16), r8: get(56), r9: frame.r9, rip: frame.rip,
        rflags: frame.rflags, user_rsp: frame.user_rsp,
    };
    sys_clone(&clone_frame)
}

/// Called after `fork`: duplicates the per-process tables for `child`.
pub fn fork_process_files(parent: u64, child: u64) {
    let mut pipe_refs = alloc::vec::Vec::new();
    {
        let mut files = OPEN_FILES.lock();
        let copies: alloc::vec::Vec<OpenFile> = files
            .iter()
            .filter(|f| f.pid == parent && !matches!(f.kind, FdKind::Epoll(_)))
            .map(|f| OpenFile {
                cloexec: f.cloexec,
                pid: child,
                fd: f.fd,
                kind: f.kind,
                path: f.path.clone(),
                offset: f.offset.clone(),
                readable: f.readable,
                writable: f.writable,
                append: f.append,
                handle: f.handle.clone(),
            })
            .collect();
        for copy in copies {
            if is_refcounted(copy.kind) {
                pipe_refs.push(copy.kind);
            }
            files.push(copy);
        }
    }
    for kind in pipe_refs {
        add_pipe_ref(kind);
    }
    {
        let mut brks = USER_BRKS.lock();
        if let Some(b) = brks.iter().find(|b| b.pid == parent) {
            let copy = UserBrk { pid: child, base: b.base, current: b.current, mapped_end: b.mapped_end };
            brks.push(copy);
        }
    }
    {
        let mut allocations = USER_PAGE_ALLOCATIONS.lock();
        let copies: alloc::vec::Vec<UserPageAllocation> = allocations
            .iter()
            .filter(|a| a.pid == parent)
            .map(|a| UserPageAllocation { pid: child, base: a.base, pages: a.pages })
            .collect();
        allocations.extend(copies);
    }
}

/// Called by `execve` once the new image is live: drops everything that
/// belonged to the old one (close-on-exec fds, heap/mmap bookkeeping, handlers).
pub fn exec_reset_process(pid: u64) {
    let mut closed = alloc::vec::Vec::new();
    OPEN_FILES.lock().retain(|file| {
        if file.pid == pid && file.cloexec {
            closed.push(file.kind);
            false
        } else {
            true
        }
    });
    for kind in closed {
        if let FdKind::Epoll(id) = kind {
            poll::epoll_close(id);
        }
        drop_pipe_ref(kind);
    }
    USER_PAGE_ALLOCATIONS.lock().retain(|a| a.pid != pid);
    USER_BRKS.lock().retain(|b| b.pid != pid);
    crate::mm::process_exit(pid);
    crate::signal::exec_reset(pid);
}

fn sys_path_mutation(path_ptr: u64, path_len: u64, make_dir: bool) -> u64 {
    let n = path_len as usize;
    if n == 0 || n > MAX_NAME {
        return errno(EINVAL);
    }
    let mut path = alloc::vec![0; n];
    if !vmm::copy_from_user(&mut path, path_ptr) {
        return errno(EFAULT);
    }
    let Ok(path) = core::str::from_utf8(&path) else {
        return errno(EINVAL);
    };
    let path = match crate::vfs::resolve_path(path, &process::cwd(scheduler::current_id())) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    let result = if make_dir {
        crate::vfs::create_dir(&path)
    } else {
        crate::vfs::remove(&path)
    };
    match result {
        Ok(()) => { inotify::notify(&path, if make_dir {0x100} else {0x200}); 0 },
        Err(error) => fs_errno(error),
    }
}

fn sys_chdir(path_ptr: u64, path_len: u64) -> u64 {
    let n = path_len as usize;
    if n == 0 || n > MAX_NAME {
        return errno(EINVAL);
    }
    let mut bytes = alloc::vec![0; n];
    if !vmm::copy_from_user(&mut bytes, path_ptr) {
        return errno(EFAULT);
    }
    let Ok(path) = core::str::from_utf8(&bytes) else {
        return errno(EINVAL);
    };
    let cwd = process::cwd(scheduler::current_id());
    let path = match crate::vfs::resolve_path(path, &cwd) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    if let Err(error) = crate::vfs::list(&path) {
        return fs_errno(error);
    }
    if process::set_cwd(scheduler::current_id(), path) {
        0
    } else {
        errno(ESRCH)
    }
}

fn copy_c_path(ptr: u64) -> Result<alloc::string::String, u64> {
    let mut bytes = alloc::vec::Vec::new();
    for i in 0..=MAX_NAME {
        let mut byte = [0u8; 1];
        if !vmm::copy_from_user(&mut byte, ptr.saturating_add(i as u64)) { return Err(errno(EFAULT)); }
        if byte[0] == 0 {
            return core::str::from_utf8(&bytes).map(alloc::string::String::from).map_err(|_| errno(EINVAL));
        }
        bytes.push(byte[0]);
    }
    Err(errno(ENAMETOOLONG))
}

fn sys_chdir_cstr(path_ptr: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    let path = match crate::vfs::resolve_path(&path, &process::cwd(scheduler::current_id())) { Ok(p) => p, Err(e) => return fs_errno(e) };
    if let Err(e) = crate::vfs::list(&path) { return fs_errno(e); }
    if process::set_cwd(scheduler::current_id(), path) { 0 } else { errno(ESRCH) }
}

fn sys_getcwd_linux(buf: u64, size: u64) -> u64 {
    let cwd = process::cwd(scheduler::current_id());
    if cwd.len().saturating_add(1) > size as usize { return errno(ERANGE); }
    let mut bytes = cwd.into_bytes(); bytes.push(0);
    if !vmm::copy_to_user(buf, &bytes) { return errno(EFAULT); }
    buf
}

fn sys_mkdir_cstr(path_ptr: u64, mode: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    let cwd = process::cwd(scheduler::current_id());
    let path = match crate::vfs::resolve_path_lstat(&path, &cwd) { Ok(p) => p, Err(e) => return fs_errno(e) };
    match crate::vfs::create_dir(&path) {
        Ok(()) => {
            let _ = crate::vfs::chmod(&path, (mode & !UMASK.load(Ordering::Relaxed) & 0o777) as u32);
            0
        }
        Err(e) => fs_errno(e),
    }
}

fn sys_access(path_ptr: u64, mode: u64) -> u64 {
    sys_faccessat(AT_FDCWD_ARG, path_ptr, mode, 0)
}

/// Linux `faccessat(dirfd, path, mode)` and `faccessat2(dirfd, path, mode, flags)`.
/// glibc's `access`/`eaccess`/`euidaccess` (used by bash for PATH lookup) call
/// these. Permissions are not modeled, so this checks existence only.
fn sys_faccessat(dirfd: u64, path_ptr: u64, mode: u64, flags: u64) -> u64 {
    const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
    const AT_EACCESS: u64 = 0x200;
    if mode & !7 != 0 { return errno(EINVAL); }
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EACCESS | AT_EMPTY_PATH) != 0 { return errno(EINVAL); }
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 { return errno(ENOENT); }
        return match fstat_lookup(dirfd & 0xFFFF_FFFF) { Ok(_) => 0, Err(e) => e };
    }
    let path = match at_path(dirfd, &path) { Ok(p) => p, Err(e) => return e };
    let cwd = process::cwd(scheduler::current_id());
    let resolved = if flags & AT_SYMLINK_NOFOLLOW != 0 {
        crate::vfs::resolve_path_lstat(&path, &cwd)
    } else {
        crate::vfs::resolve_path(&path, &cwd)
    };
    let resolved = match resolved { Ok(p) => p, Err(e) => return fs_errno(e) };
    if let Err(e) = crate::vfs::stat(&resolved) {
        // A symbolic link kept outside tmpfs is invisible to stat but exists.
        if !(flags & AT_SYMLINK_NOFOLLOW != 0 && crate::vfs::readlink(&resolved).is_ok()) {
            return fs_errno(e);
        }
    }
    // Root bypasses read/write checks, but running a file needs an execute bit.
    if mode & 1 != 0 {
        if let Ok(Some(meta)) = crate::vfs::inode_meta(&resolved) {
            if meta.kind == crate::vfs::FileKind::File && meta.mode & 0o111 == 0 {
                return errno(EACCES);
            }
        }
    }
    0
}

fn sys_readlink(path_ptr: u64, buf: u64, size: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    let path = match crate::vfs::resolve_path_lstat(&path, &process::cwd(scheduler::current_id())) { Ok(p) => p, Err(e) => return fs_errno(e) };
    match crate::vfs::readlink(&path) {
        Ok(target) => { let n = target.len().min(size as usize); if !vmm::copy_to_user(buf, &target.as_bytes()[..n]) { errno(EFAULT) } else { n as u64 } }
        Err(e) => fs_errno(e),
    }
}

fn sys_symlink(target_ptr: u64, link_ptr: u64) -> u64 {
    let target = match copy_c_path(target_ptr) { Ok(p) => p, Err(e) => return e };
    let link = match copy_c_path(link_ptr) { Ok(p) => p, Err(e) => return e };
    let link = match crate::vfs::resolve_path_lstat(&link, &process::cwd(scheduler::current_id())) { Ok(p) => p, Err(e) => return fs_errno(e) };
    crate::vfs::create_symlink(&target, &link).map_or_else(fs_errno, |_| 0)
}

fn sys_fcntl(fd: u64, command: u64, arg: u64) -> u64 {
    const F_DUPFD: u64 = 0; const F_GETFD: u64 = 1; const F_SETFD: u64 = 2;
    const F_GETFL: u64 = 3; const F_SETFL: u64 = 4; const FD_CLOEXEC: u64 = 1;
    const F_DUPFD_CLOEXEC: u64 = 1030;
    const F_GETLK: u64 = 5; const F_SETLK: u64 = 6; const F_SETLKW: u64 = 7;
    const F_OFD_GETLK: u64 = 36; const F_OFD_SETLK: u64 = 37; const F_OFD_SETLKW: u64 = 38;
    if command == F_DUPFD || command == F_DUPFD_CLOEXEC {
        if arg >= MAX_FD { return errno(EINVAL); }
        let pid = scheduler::current_id();
        let target = { let files = OPEN_FILES.lock(); if !files.iter().any(|f| f.pid == pid && f.fd == fd) { return errno(EBADF); }
            (arg..MAX_FD).find(|n| !files.iter().any(|f| f.pid == pid && f.fd == *n)) };
        let new_fd = match target { Some(n) => duplicate_fd(pid, fd, Some(n)).unwrap_or_else(|e| e), None => return errno(EBADF) };
        if command == F_DUPFD_CLOEXEC && (new_fd as i64) >= 0 { set_cloexec(new_fd, true); }
        return new_fd;
    }
    if matches!(command, F_GETLK | F_SETLK | F_SETLKW | F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW) {
        return fcntl_lock(fd, command, arg);
    }
    let pid = scheduler::current_id(); let mut files = OPEN_FILES.lock();
    let Some(file) = files.iter_mut().find(|f| f.pid == pid && f.fd == fd) else { return errno(EBADF); };
    match command {
        F_GETFD => if file.cloexec { FD_CLOEXEC } else { 0 },
        F_SETFD => { file.cloexec = arg & FD_CLOEXEC != 0; 0 }
        F_GETFL => (if file.readable && file.writable { O_RDWR } else if file.writable { O_WRONLY } else { 0 })
            | if file.append { O_APPEND } else { 0 }
            | if match file.kind {
                FdKind::Socket(id) => socket::is_nonblock(id),
                FdKind::Event(id) => eventfd::is_nonblock(id),
                FdKind::Inotify(id) => inotify::is_nonblock(id),
                _ => false,
            } { O_NONBLOCK } else { 0 },
        F_SETFL => {
            if arg & !(O_APPEND | O_NONBLOCK | 0x80000) != 0 {
                errno(EINVAL)
            } else {
                file.append = arg & O_APPEND != 0;
                match file.kind {
                    FdKind::Socket(id) => socket::set_nonblock(id, arg & O_NONBLOCK != 0),
                    FdKind::Event(id) => eventfd::set_nonblock(id, arg & O_NONBLOCK != 0),
                    FdKind::Inotify(id) => inotify::set_nonblock(id, arg & O_NONBLOCK != 0),
                    _ => {}
                }
                0
            }
        },
        _ => errno(EINVAL),
    }
}

fn sys_getcwd(buf: u64, len: u64) -> u64 {
    let cwd = process::cwd(scheduler::current_id());
    if cwd.len() > len as usize {
        return errno(ERANGE);
    }
    if !vmm::copy_to_user(buf, cwd.as_bytes()) {
        return errno(EFAULT);
    }
    cwd.len() as u64
}

fn sys_list_directory(path_ptr: u64, path_len: u64, buf: u64, len: u64) -> u64 {
    let n = path_len as usize;
    if n > MAX_NAME {
        return errno(ENAMETOOLONG);
    }
    let mut bytes = alloc::vec![0; n];
    if !vmm::copy_from_user(&mut bytes, path_ptr) {
        return errno(EFAULT);
    }
    let Ok(path) = core::str::from_utf8(&bytes) else {
        return errno(EINVAL);
    };
    let path = match crate::vfs::resolve_path(path, &process::cwd(scheduler::current_id())) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    let entries = match crate::vfs::list(&path) {
        Ok(entries) => entries,
        Err(error) => return fs_errno(error),
    };
    let mut output = alloc::vec::Vec::new();
    for entry in entries {
        if !output.is_empty() {
            output.push(b'\n');
        }
        output.extend_from_slice(entry.name.as_bytes());
        if entry.is_dir {
            output.push(b'/');
        }
    }
    if output.len() > len as usize {
        return errno(ERANGE);
    }
    if !vmm::copy_to_user(buf, &output) {
        return errno(EFAULT);
    }
    output.len() as u64
}

fn sys_sync() -> u64 {
    match crate::vfs::sync() {
        Ok(()) => 0,
        Err(error) => fs_errno(error),
    }
}

// ---------------------------------------------------------------------------
// Metadata calls whose effect is not modeled (permissions, ownership, times,
// advisory locks). They validate their arguments like Linux and succeed, so
// programs that call them (cp, tar, install, sqlite, make, ...) keep working.
// ---------------------------------------------------------------------------

/// Looks up `fd` in the caller's descriptor table and returns its kind.
fn fd_kind(fd: u64) -> Result<FdKind, u64> {
    let fd = fd & 0xFFFF_FFFF;
    let pid = scheduler::current_id();
    let files = OPEN_FILES.lock();
    files
        .iter()
        .find(|f| f.pid == pid && f.fd == fd)
        .map(|f| f.kind)
        .ok_or(errno(EBADF))
}

/// fsync(fd) and fdatasync(fd): flush every filesystem (the VFS has no
/// per-file flush). Like Linux, descriptors that cannot be synchronised
/// (terminals, pipes, /dev/null, ...) report EINVAL.
fn sys_fsync(fd: u64) -> u64 {
    match fd_kind(fd) {
        Ok(FdKind::File) | Ok(FdKind::Dir) => sys_sync(),
        Ok(_) => errno(EINVAL),
        Err(e) => e,
    }
}

/// flock(fd, operation): advisory locks are accepted but never contend, since
/// a held lock is not recorded. The operation is validated as on Linux:
/// exactly one of LOCK_SH, LOCK_EX or LOCK_UN, optionally with LOCK_NB.
fn sys_flock(fd: u64, operation: u64) -> u64 {
    const LOCK_SH: u64 = 1;
    const LOCK_EX: u64 = 2;
    const LOCK_NB: u64 = 4;
    const LOCK_UN: u64 = 8;
    if let Err(e) = fd_kind(fd) { return e; }
    let operation = operation & 0xFFFF_FFFF;
    if operation & !(LOCK_SH | LOCK_EX | LOCK_NB | LOCK_UN) != 0 { return errno(EINVAL); }
    match operation & !LOCK_NB {
        LOCK_SH | LOCK_EX | LOCK_UN => 0,
        _ => errno(EINVAL),
    }
}

/// Resolves a path argument (relative to `dirfd`) for a metadata call. With
/// `nofollow`, a symbolic link in the last component is kept.
fn meta_target(dirfd: u64, path_ptr: u64, nofollow: bool) -> Result<alloc::string::String, u64> {
    let path = copy_c_path(path_ptr)?;
    if path.is_empty() {
        return Err(errno(ENOENT));
    }
    let path = at_path(dirfd, &path)?;
    let cwd = process::cwd(scheduler::current_id());
    let resolved = if nofollow {
        crate::vfs::resolve_path_lstat(&path, &cwd)
    } else {
        crate::vfs::resolve_path(&path, &cwd)
    };
    resolved.map_err(fs_errno)
}

/// Path of the file or directory open on `fd`; `Ok(None)` for any other kind
/// of descriptor (pipes, sockets, terminals have nothing to change).
fn fd_file_path(fd: u64) -> Result<Option<crate::vfs::FileRef>, u64> {
    let pid = scheduler::current_id();
    let files = OPEN_FILES.lock();
    match files.iter().find(|f| f.pid == pid && f.fd == (fd & 0xFFFF_FFFF)) {
        Some(f) if matches!(f.kind, FdKind::File | FdKind::Dir) => Ok(Some(f.file_ref())),
        Some(_) => Ok(None),
        None => Err(errno(EBADF)),
    }
}

const AT_FDCWD_ARG: u64 = (-100i64) as u64;

fn apply_chmod(target: &crate::vfs::FileRef, mode: u64) -> u64 {
    target.chmod((mode & 0o7777) as u32).map_or_else(fs_errno, |_| 0)
}

/// chmod(path, mode): changes the permission bits on tmpfs; other filesystems
/// keep no permissions, so the call only checks that the path exists.
fn sys_chmod(path_ptr: u64, mode: u64) -> u64 {
    match meta_target(AT_FDCWD_ARG, path_ptr, false) {
        Ok(path) => apply_chmod(&crate::vfs::FileRef::Path(path), mode),
        Err(e) => e,
    }
}

fn sys_fchmod(fd: u64, mode: u64) -> u64 {
    match fd_file_path(fd) {
        Ok(Some(path)) => apply_chmod(&path, mode),
        Ok(None) => 0,
        Err(e) => e,
    }
}

/// fchmodat(dirfd, path, mode): the three-argument form has no flags.
fn sys_fchmodat(dirfd: u64, path_ptr: u64, mode: u64) -> u64 {
    match meta_target(dirfd, path_ptr, false) {
        Ok(path) => apply_chmod(&crate::vfs::FileRef::Path(path), mode),
        Err(e) => e,
    }
}

fn apply_chown(target: &crate::vfs::FileRef, uid: u64, gid: u64) -> u64 {
    let id = |value: u64| {
        let value = value as u32;
        (value != u32::MAX).then_some(value)
    };
    target.chown(id(uid), id(gid)).map_or_else(fs_errno, |_| 0)
}

/// chown/lchown(path, uid, gid): `-1` leaves an id unchanged. Stored on tmpfs only.
fn sys_chown(path_ptr: u64, uid: u64, gid: u64, nofollow: bool) -> u64 {
    match meta_target(AT_FDCWD_ARG, path_ptr, nofollow) {
        Ok(path) => apply_chown(&crate::vfs::FileRef::Path(path), uid, gid),
        Err(e) => e,
    }
}

fn sys_fchown(fd: u64, uid: u64, gid: u64) -> u64 {
    match fd_file_path(fd) {
        Ok(Some(path)) => apply_chown(&path, uid, gid),
        Ok(None) => 0,
        Err(e) => e,
    }
}

fn sys_fchownat(dirfd: u64, path_ptr: u64, uid: u64, gid: u64, flags: u64) -> u64 {
    const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 { return errno(EINVAL); }
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 { return errno(ENOENT); }
        return sys_fchown(dirfd, uid, gid);
    }
    match meta_target(dirfd, path_ptr, flags & AT_SYMLINK_NOFOLLOW != 0) {
        Ok(path) => apply_chown(&crate::vfs::FileRef::Path(path), uid, gid),
        Err(e) => e,
    }
}

const UTIME_NOW: u64 = (1 << 30) - 1;
const UTIME_OMIT: u64 = (1 << 30) - 2;

/// Reads the `struct timespec[2]` of utimensat. NULL means "both: now".
fn read_timespec_pair(times: u64) -> Result<(crate::vfs::Stamp, crate::vfs::Stamp), u64> {
    use crate::vfs::Stamp;
    if times == 0 { return Ok((Stamp::Now, Stamp::Now)); }
    let mut raw = [0u8; 32];
    if !vmm::copy_from_user(&mut raw, times) { return Err(errno(EFAULT)); }
    let one = |i: usize| -> Result<Stamp, u64> {
        let seconds = i64::from_le_bytes(raw[i * 16..i * 16 + 8].try_into().unwrap());
        let nanos = u64::from_le_bytes(raw[i * 16 + 8..i * 16 + 16].try_into().unwrap());
        if nanos == UTIME_NOW { return Ok(Stamp::Now); }
        if nanos == UTIME_OMIT { return Ok(Stamp::Omit); }
        if nanos >= 1_000_000_000 { return Err(errno(EINVAL)); }
        Ok(Stamp::At((seconds.max(0) as u64).saturating_mul(1_000_000_000).saturating_add(nanos)))
    };
    Ok((one(0)?, one(1)?))
}

/// Reads the `struct timeval[2]` of utimes/futimesat. NULL means "both: now".
fn read_timeval_pair(times: u64) -> Result<(crate::vfs::Stamp, crate::vfs::Stamp), u64> {
    use crate::vfs::Stamp;
    if times == 0 { return Ok((Stamp::Now, Stamp::Now)); }
    let mut raw = [0u8; 32];
    if !vmm::copy_from_user(&mut raw, times) { return Err(errno(EFAULT)); }
    let one = |i: usize| -> Result<Stamp, u64> {
        let seconds = i64::from_le_bytes(raw[i * 16..i * 16 + 8].try_into().unwrap());
        let micros = i64::from_le_bytes(raw[i * 16 + 8..i * 16 + 16].try_into().unwrap());
        if !(0..1_000_000).contains(&micros) { return Err(errno(EINVAL)); }
        Ok(Stamp::At((seconds.max(0) as u64).saturating_mul(1_000_000_000).saturating_add(micros as u64 * 1000)))
    };
    Ok((one(0)?, one(1)?))
}

fn apply_times(target: &crate::vfs::FileRef, times: (crate::vfs::Stamp, crate::vfs::Stamp)) -> u64 {
    target.set_times(times.0, times.1).map_or_else(fs_errno, |_| 0)
}

/// utimensat(dirfd, path, times, flags). A NULL path acts on the descriptor
/// (futimens). Timestamps are stored on tmpfs only.
fn sys_utimensat(dirfd: u64, path_ptr: u64, times: u64, flags: u64) -> u64 {
    const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 { return errno(EINVAL); }
    let stamps = match read_timespec_pair(times) { Ok(t) => t, Err(e) => return e };
    if path_ptr == 0 {
        return match fd_file_path(dirfd) {
            Ok(Some(path)) => apply_times(&path, stamps),
            Ok(None) => 0,
            Err(e) => e,
        };
    }
    match meta_target(dirfd, path_ptr, flags & AT_SYMLINK_NOFOLLOW != 0) {
        Ok(path) => apply_times(&crate::vfs::FileRef::Path(path), stamps),
        Err(e) => e,
    }
}

/// utimes(path, times) with `struct timeval[2]`.
fn sys_utimes(path_ptr: u64, times: u64) -> u64 {
    let stamps = match read_timeval_pair(times) { Ok(t) => t, Err(e) => return e };
    match meta_target(AT_FDCWD_ARG, path_ptr, false) {
        Ok(path) => apply_times(&crate::vfs::FileRef::Path(path), stamps),
        Err(e) => e,
    }
}

/// futimesat(dirfd, path, times); a NULL path acts on the descriptor.
fn sys_futimesat(dirfd: u64, path_ptr: u64, times: u64) -> u64 {
    let stamps = match read_timeval_pair(times) { Ok(t) => t, Err(e) => return e };
    if path_ptr == 0 {
        return match fd_file_path(dirfd) {
            Ok(Some(path)) => apply_times(&path, stamps),
            Ok(None) => 0,
            Err(e) => e,
        };
    }
    match meta_target(dirfd, path_ptr, false) {
        Ok(path) => apply_times(&crate::vfs::FileRef::Path(path), stamps),
        Err(e) => e,
    }
}

/// POSIX record locks (`fcntl` F_GETLK/F_SETLK/F_SETLKW and the open file
/// description F_OFD_* forms). `struct flock` is validated as on Linux, but
/// locks are not recorded, so nothing ever conflicts: F_SETLK and F_SETLKW
/// succeed and F_GETLK reports the region as unlocked.
fn fcntl_lock(fd: u64, command: u64, arg: u64) -> u64 {
    const F_GETLK: u64 = 5;
    const F_OFD_GETLK: u64 = 36;
    const F_OFD_SETLK: u64 = 37;
    const F_OFD_SETLKW: u64 = 38;
    const F_RDLCK: i16 = 0;
    const F_WRLCK: i16 = 1;
    const F_UNLCK: i16 = 2;

    let mut flock = [0u8; 32];
    if !vmm::copy_from_user(&mut flock, arg) { return errno(EFAULT); }
    let l_type = i16::from_le_bytes([flock[0], flock[1]]);
    let l_whence = i16::from_le_bytes([flock[2], flock[3]]);
    let l_pid = i32::from_le_bytes(flock[24..28].try_into().unwrap());
    if !(F_RDLCK..=F_UNLCK).contains(&l_type) || !(0..=2).contains(&l_whence) {
        return errno(EINVAL);
    }
    let is_ofd = matches!(command, F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW);
    if is_ofd && l_pid != 0 { return errno(EINVAL); }

    let pid = scheduler::current_id();
    let (kind, readable, writable) = {
        let files = OPEN_FILES.lock();
        match files.iter().find(|f| f.pid == pid && f.fd == fd) {
            Some(f) => (f.kind, f.readable, f.writable),
            None => return errno(EBADF),
        }
    };
    // Locks make no sense on pipes; Linux reports ESPIPE.
    if matches!(kind, FdKind::PipeRead(_) | FdKind::PipeWrite(_)) { return errno(ESPIPE); }

    if command == F_GETLK || command == F_OFD_GETLK {
        // No conflicting lock exists: report the region as unlockable.
        flock[0..2].copy_from_slice(&F_UNLCK.to_le_bytes());
        if !vmm::copy_to_user(arg, &flock) { return errno(EFAULT); }
        return 0;
    }
    // Setting a lock needs a descriptor opened for that kind of access.
    if l_type == F_RDLCK && !readable { return errno(EBADF); }
    if l_type == F_WRLCK && !writable { return errno(EBADF); }
    0
}

/// getrusage(who, usage). The kernel does not account CPU time or page
/// faults per process, so every counter reads zero. `who` is validated:
/// RUSAGE_SELF (0), RUSAGE_CHILDREN (-1) or RUSAGE_THREAD (1).
fn sys_getrusage(who: u64, usage: u64) -> u64 {
    match who as i32 {
        0 | -1 | 1 => {}
        _ => return errno(EINVAL),
    }
    // struct rusage: two timevals (32 bytes) plus 14 longs = 144 bytes.
    let zeros = [0u8; 144];
    if !vmm::copy_to_user(usage, &zeros) { return errno(EFAULT); }
    0
}

/// times(buf): CPU times are not accounted per process, so the four
/// `struct tms` fields are zero. The return value is the time since boot in
/// clock ticks (the 100 Hz `sysconf(_SC_CLK_TCK)`). `buf` may be NULL.
fn sys_times(buf: u64) -> u64 {
    if buf != 0 {
        let zeros = [0u8; 32];
        if !vmm::copy_to_user(buf, &zeros) { return errno(EFAULT); }
    }
    monotonic_ns() / 10_000_000
}

/// sched_getaffinity(pid, size, mask): the machine has one CPU, so the mask
/// is a single 64-bit word with bit 0 set. Returns the number of bytes
/// written (8), as the raw Linux call does. `pid` 0 means the caller.
fn sys_sched_getaffinity(pid: u64, size: u64, mask: u64) -> u64 {
    let pid = pid as i32;
    if pid < 0 { return errno(EINVAL); }
    if pid != 0 && !process::exists(pid as u64) { return errno(ESRCH); }
    if size < 8 || size % 8 != 0 { return errno(EINVAL); }
    if !vmm::copy_to_user(mask, &1u64.to_le_bytes()) { return errno(EFAULT); }
    8
}

/// Writes a Linux x86_64 `struct statfs` (120 bytes).
fn write_statfs(out: u64, f_type: u64, stats: &crate::vfs::FsStats) -> u64 {
    const ST_RDONLY: u64 = 1;
    let mut raw = [0u8; 120];
    let mut put = |index: usize, value: u64| {
        raw[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
    };
    put(0, f_type);                // f_type
    put(1, stats.block_size);      // f_bsize
    put(2, stats.blocks);          // f_blocks
    put(3, stats.blocks_free);     // f_bfree
    put(4, stats.blocks_free);     // f_bavail
    put(5, stats.files);           // f_files
    put(6, stats.files_free);      // f_ffree
    put(7, stats.fsid);            // f_fsid
    put(8, 255);                   // f_namelen
    put(9, stats.block_size);      // f_frsize
    put(10, if stats.read_only { ST_RDONLY } else { 0 }); // f_flags
    if !vmm::copy_to_user(out, &raw) { return errno(EFAULT); }
    0
}

pub fn statfs_magic(kind: crate::vfs::FsKind) -> u64 {
    use crate::vfs::FsKind;
    match kind {
        FsKind::Initramfs => 0x8584_58f6, // RAMFS_MAGIC (what Linux reports for rootfs)
        FsKind::Fat32 => 0x4d44,          // MSDOS_SUPER_MAGIC
        FsKind::Tmpfs | FsKind::Devfs => 0x0102_1994, // TMPFS_MAGIC (devtmpfs reports it too)
        FsKind::Procfs => 0x9fa0,         // PROC_SUPER_MAGIC
        FsKind::Sysfs => 0x6265_6572,     // SYSFS_MAGIC
    }
}

/// statfs(path, buf): capacity of the filesystem that holds `path`.
fn sys_statfs(path_ptr: u64, out: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    let path = match crate::vfs::resolve_path(&path, &process::cwd(scheduler::current_id())) {
        Ok(p) => p,
        Err(e) => return fs_errno(e),
    };
    if let Err(e) = crate::vfs::stat(&path) { return fs_errno(e); }
    match crate::vfs::statfs(&path) {
        Ok(stats) => write_statfs(out, statfs_magic(stats.kind), &stats),
        Err(e) => fs_errno(e),
    }
}

/// fstatfs(fd, buf): like statfs for the filesystem behind an open
/// descriptor. Terminals and /dev nodes report devfs; pipes report pipefs and
/// epoll descriptors report the anonymous-inode filesystem.
fn sys_fstatfs(fd: u64, out: u64) -> u64 {
    const PIPEFS_MAGIC: u64 = 0x5049_5045;
    const ANON_INODE_FS_MAGIC: u64 = 0x0904_1934;
    let (kind, path) = {
        let pid = scheduler::current_id();
        let files = OPEN_FILES.lock();
        match files.iter().find(|f| f.pid == pid && f.fd == (fd & 0xFFFF_FFFF)) {
            Some(f) => (f.kind, f.file_ref().path().unwrap_or_else(|| f.path.clone())),
            None => return errno(EBADF),
        }
    };
    let stats_for = |path: &str| match crate::vfs::statfs(path) {
        Ok(stats) => write_statfs(out, statfs_magic(stats.kind), &stats),
        Err(e) => fs_errno(e),
    };
    match kind {
        FdKind::File | FdKind::Dir => stats_for(&path),
        FdKind::PipeRead(_) | FdKind::PipeWrite(_) => {
            let stats = crate::vfs::FsStats {
                kind: crate::vfs::FsKind::Devfs, block_size: 4096, blocks: 0, blocks_free: 0,
                files: 0, files_free: 0, read_only: false, fsid: 0,
            };
            write_statfs(out, PIPEFS_MAGIC, &stats)
        }
        FdKind::Epoll(_) => {
            let stats = crate::vfs::FsStats {
                kind: crate::vfs::FsKind::Devfs, block_size: 4096, blocks: 0, blocks_free: 0,
                files: 0, files_free: 0, read_only: false, fsid: 0,
            };
            write_statfs(out, ANON_INODE_FS_MAGIC, &stats)
        }
        _ => stats_for("/dev"),
    }
}

/// getgroups(size, list): the process has no supplementary groups, so the
/// count is always 0 and nothing is written.
fn sys_getgroups(size: u64) -> u64 {
    if (size as i32) < 0 { return errno(EINVAL); }
    0
}

fn sys_power_control(action: u64) -> u64 {
    if action > 1 {
        return errno(EINVAL);
    }
    let sync_result = sys_sync();
    if sync_result != 0 {
        return sync_result;
    }
    if action == 0 {
        crate::power::reboot();
    }
    if crate::power::shutdown() {
        crate::power::halt();
    }
    errno(ENOTSUP)
}

fn sys_mount(device_ptr: u64, mountpoint_ptr: u64) -> u64 {
    let device_path = match copy_user_string(device_ptr) {
        Ok(path) => path,
        Err(error) => return error,
    };
    let mountpoint = match copy_user_string(mountpoint_ptr) {
        Ok(path) => path,
        Err(error) => return error,
    };
    let Some(device_name) = device_path.strip_prefix("/device/") else {
        return errno(ENODEV);
    };
    if device_name.is_empty() || device_name.contains('/') {
        return errno(ENODEV);
    }
    let Some(device) = crate::block::find_device(device_name) else {
        return errno(ENODEV);
    };
    match crate::vfs::mount_fat32_device(&mountpoint, device_name, device) {
        Ok(()) => 0,
        Err(error) => {
            let direct_error = error;
            let Ok(partitions) = crate::partition::scan(device) else {
                return fs_errno(direct_error);
            };
            for partition in partitions {
                let likely_fat = match partition.table {
                    crate::partition::TableKind::Mbr => matches!(partition.type_tag, 0x0b | 0x0c),
                    crate::partition::TableKind::Gpt => matches!(partition.type_tag, 0xebd0_a0a2 | 0xc12a_7328),
                };
                if !likely_fat { continue; }
                if crate::vfs::mount_fat32_partition_device(
                    &mountpoint,
                    device_name,
                    device,
                    partition.start_lba,
                    partition.sectors,
                ).is_ok() {
                    return 0;
                }
            }
            fs_errno(direct_error)
        }
    }
}

fn sys_is_mountpoint(path_ptr: u64) -> u64 {
    let path = match copy_user_string(path_ptr) {
        Ok(path) => path,
        Err(error) => return error,
    };
    crate::vfs::is_writable_mountpoint(&path) as u64
}

fn sys_waitpid(pid: u64, status_ptr: u64, options: u64) -> u64 {
    const WNOHANG: u64 = 1;
    const WUNTRACED: u64 = 2;
    const WCONTINUED: u64 = 8;
    const WALL: u64 = 0x4000_0000;
    // Stop/continue reports don't exist yet, so those flags are accepted and ignored.
    if options & !(WNOHANG | WUNTRACED | WCONTINUED | WALL) != 0 {
        return errno(EINVAL);
    }
    let options = options & WNOHANG;
    // Linux passes `int pid`: -1 any child, 0 same group, < -1 group -pid.
    let (pid, group) = match pid as i32 {
        -1 => (u64::MAX, None),
        0 => (u64::MAX, Some(process::pgid(scheduler::current_id()).unwrap_or(0))),
        n if n < -1 => (u64::MAX, Some((-(n as i64)) as u64)),
        _ => (pid & 0xffff_ffff, None),
    };

    if status_ptr != 0 && !vmm::validate_user_range(status_ptr, 4, true) {
        return errno(EFAULT);
    }
    // Ctrl-C is the TTY's job now (SIGINT to the foreground group); waiting
    // just sleeps, and a signal interrupts it.
    loop {
        match process::take_child_exit_status(scheduler::current_id(), pid, group) {
            Err(()) => return errno(ECHILD),
            Ok(Some((child_pid, status))) => {
                if status_ptr != 0 && !vmm::copy_to_user(status_ptr, &(((status & 0xff) as i32) << 8).to_ne_bytes())
                {
                    return errno(EFAULT);
                }
                return child_pid;
            }
            Ok(None) if options & WNOHANG != 0 => return 0,
            Ok(None) => {}
        }
        if crate::signal::interrupted() {
            return errno(EINTR);
        }
        scheduler::sleep_ms(1);
    }
}

struct ForegroundWaitGuard;

impl Drop for ForegroundWaitGuard {
    fn drop(&mut self) {
        FOREGROUND_CHILD.store(0, Ordering::Release);
        CTRL_C_PENDING.store(false, Ordering::Release);
    }
}

fn try_terminal_byte() -> Option<u8> {
    crate::drivers::usb::xhci::poll();
    crate::drivers::ps2::try_read_byte()
        .or_else(crate::drivers::usb::xhci::try_read_byte)
        .or_else(|| crate::serial::SERIAL1.lock().try_read_byte())
}

const MAX_NAME: usize = 255;

fn sys_list_files(buf: u64, len: u64) -> u64 {
    let cap = (len as usize).min(MAX_WRITE);
    let mut out = alloc::vec::Vec::new();
    for e in crate::vfs::list_files() {
        if !out.is_empty() {
            out.push(b'\n');
        }
        out.extend_from_slice(e.as_bytes());
    }
    if out.len() > cap {
        return errno(ERANGE);
    }
    if !vmm::copy_to_user(buf, &out) {
        return errno(EFAULT);
    }
    out.len() as u64
}

fn sys_list_processes(buf: u64, len: u64) -> u64 {
    let cap = (len as usize).min(MAX_WRITE);
    let mut output = alloc::string::String::from("PID  STATE    NAME\n");
    for process in process::list() {
        let state = if process.exit_status.is_some() {
            "EXITED"
        } else {
            "RUNNING"
        };
        let _ = writeln!(output, "{:<4} {:<8} {}", process.pid, state, process.name);
    }
    if output.len() > cap {
        return errno(ERANGE);
    }
    if !vmm::copy_to_user(buf, output.as_bytes()) {
        return errno(EFAULT);
    }
    output.len() as u64
}

fn sys_memory_info(buf: u64) -> u64 {
    let values = [
        (pmm::free_frame_count() as u64).saturating_mul(pmm::PAGE_SIZE),
        crate::heap::heap_size() as u64,
        crate::heap::allocated_bytes() as u64,
        (pmm::usable_frame_count() as u64).saturating_mul(pmm::PAGE_SIZE),
    ];
    let bytes = unsafe {
        core::slice::from_raw_parts(values.as_ptr() as *const u8, core::mem::size_of_val(&values))
    };
    if !vmm::copy_to_user(buf, bytes) {
        return errno(EFAULT);
    }
    0
}

fn sys_list_mounts(buf: u64, len: u64) -> u64 {
    let output = crate::vfs::mount_listing();
    let cap = (len as usize).min(MAX_WRITE);
    if output.len() > cap {
        return errno(ERANGE);
    }
    if !vmm::copy_to_user(buf, output.as_bytes()) {
        return errno(EFAULT);
    }
    output.len() as u64
}

fn sys_list_block_devices(buf: u64, len: u64) -> u64 {
    let cap = (len as usize).min(MAX_WRITE);
    let mut output = alloc::string::String::from("NAME        FSTYPE FSVER LABEL        UUID                                 FSAVAIL FSUSE% MOUNTPOINTS\n");
    for registered in crate::block::devices() {
        let device = registered.device;
        let info = crate::fs_probe::inspect(device);
        let mountpoint = crate::vfs::mountpoint_for_device(registered.name).unwrap_or_default();
        write_lsblk_row(&mut output, registered.name, &info, &mountpoint, "");
        if let Ok(parts) = crate::partition::scan(device) {
            for (i, part) in parts.iter().enumerate() {
                let view = crate::block::PartitionDevice::new(device, part.start_lba, part.sectors);
                if let Some(view) = view {
                    let info = crate::fs_probe::inspect(&view);
                    let separator = if i + 1 == parts.len() {
                        "└─"
                    } else {
                        "├─"
                    };
                    let part_name = if registered.name.starts_with("nvme") {
                        alloc::format!("{}p{}", registered.name, part.index)
                    } else {
                        alloc::format!("{}{}", registered.name, part.index)
                    };
                    write_lsblk_row(&mut output, &part_name, &info, "", separator);
                }
            }
        }
    }
    if output.len() > cap {
        return errno(ERANGE);
    }
    if !vmm::copy_to_user(buf, output.as_bytes()) {
        return errno(EFAULT);
    }
    output.len() as u64
}

fn write_lsblk_row(
    out: &mut alloc::string::String,
    name: &str,
    info: &crate::fs_probe::FsInfo,
    mount: &str,
    tree: &str,
) {
    use core::fmt::Write;
    let fstype = match info.kind {
        crate::fs_probe::FsType::Fat32 | crate::fs_probe::FsType::Vfat => "vfat",
        crate::fs_probe::FsType::Unknown => "",
        other => other.name(),
    };
    let available = info.available.map(format_lsblk_size).unwrap_or_default();
    let used = info
        .used_percent
        .map(|n| alloc::format!("{}%", n))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "{}{:<10} {:<6} {:<5} {:<12} {:<36} {:>7} {:>6} {}",
        tree, name, fstype, info.version, info.label, info.uuid, available, used, mount
    );
}

fn format_lsblk_size(bytes: u64) -> alloc::string::String {
    const UNITS: [(&str, u64); 4] = [
        ("T", 1u64 << 40),
        ("G", 1u64 << 30),
        ("M", 1u64 << 20),
        ("K", 1u64 << 10),
    ];
    for (unit, base) in UNITS {
        if bytes >= base {
            let tenths = bytes.saturating_mul(10) / base;
            return if tenths % 10 == 0 {
                alloc::format!("{}{}", tenths / 10, unit)
            } else {
                alloc::format!("{}.{}{}", tenths / 10, tenths % 10, unit)
            };
        }
    }
    alloc::format!("{}B", bytes)
}

fn sys_read_file(name_ptr: u64, name_len: u64, buf: u64, buf_len: u64) -> u64 {
    let name_len = name_len as usize;
    if name_len > MAX_NAME {
        return errno(ENAMETOOLONG);
    }
    let mut name = alloc::vec![0u8; name_len];
    if !vmm::copy_from_user(&mut name, name_ptr) {
        return errno(EFAULT);
    }
    let Ok(name) = core::str::from_utf8(&name) else {
        return errno(ENOENT);
    };
    let cap = (buf_len as usize).min(MAX_WRITE);
    let Ok(file_size) = crate::vfs::file_size(name) else {
        return errno(ENOENT);
    };
    if file_size > cap {
        return errno(ERANGE);
    }
    let Ok(data) = crate::vfs::read_all(name) else {
        return errno(ENOENT);
    };
    if data.len() > cap {
        return errno(ERANGE);
    }
    if !vmm::copy_to_user(buf, &data) {
        return errno(EFAULT);
    }
    data.len() as u64
}

fn sys_write(fd: u64, buf: u64, len: u64) -> u64 {
    let n = (len as usize).min(MAX_WRITE);
    if n == 0 {
        return 0;
    }
    let pid = scheduler::current_id();
    let (kind, fref, offset, append, path) = {
        let files = OPEN_FILES.lock();
        let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else {
            return errno(EBADF);
        };
        if !file.writable {
            return errno(EBADF);
        }
        (file.kind, file.file_ref(), file.offset.load(Ordering::Relaxed), file.append, file.path.clone())
    };
    let mut data = [0u8; MAX_WRITE];
    if !vmm::copy_from_user(&mut data[..n], buf) {
        return errno(EFAULT);
    }
    if let FdKind::PipeWrite(pipe_id) = kind {
        return write_pipe(pipe_id, &data[..n]);
    }
    if let FdKind::Socket(id) = kind {
        return socket::write_fd(id, &data[..n]);
    }
    if let FdKind::Event(id) = kind {
        return eventfd::write(id, &data[..n]);
    }
    if matches!(kind, FdKind::Inotify(_)) { return errno(EBADF); }
    if matches!(kind,FdKind::IoUring(_)){return errno(EBADF)}
    if matches!(kind, FdKind::Stdout | FdKind::Stderr | FdKind::Console) {
        console_write(&data[..n]);
        return n as u64;
    }
    if kind == FdKind::Full {
        return errno(ENOSPC);
    }
    if matches!(kind, FdKind::Null | FdKind::Zero | FdKind::Urandom) {
        return n as u64;
    }
    if kind != FdKind::File {
        return errno(EBADF);
    }

    let mut files = OPEN_FILES.lock();
    let Some(file) = files.iter_mut().find(|f| f.pid == pid && f.fd == fd) else {
        return errno(EBADF);
    };
    let offset = if append {
        match fref.size() {
            Ok(size) => size,
            Err(error) => return fs_errno(error),
        }
    } else {
        offset
    };
    let written = match fref.write_at(offset, &data[..n]) {
        Ok(written) => written,
        Err(error) => return fs_errno(error),
    };
    file.offset.store(offset + written, Ordering::Relaxed);
    drop(files);
    if written != 0 { inotify::notify(&path, 0x2); }
    written as u64
}

fn fs_errno(error: crate::vfs::FsError) -> u64 {
    use crate::vfs::FsError as F;
    errno(match error {
        F::ReadOnly => EROFS,
        F::NoSpace => ENOSPC,
        F::InvalidName | F::InvalidPath => EINVAL,
        F::Io => EIO,
        F::NotFound => ENOENT,
        F::NotDirectory => ENOTDIR,
        F::IsDirectory => EISDIR,
        F::AlreadyExists => EEXIST,
        F::DirectoryNotEmpty => ENOTEMPTY,
        F::NotSupported => EPERM,
        F::CrossDevice => EXDEV,
        _ => EIO,
    })
}

const EXDEV: i64 = 18;
const EFBIG: i64 = 27;
const AT_REMOVEDIR: u64 = 0x200;
const TIMER_ABSTIME: u64 = 1;
/// ftruncate/rename work by copying through memory, so cap the sizes involved.
const MAX_FILE_RESIZE: usize = 64 * 1024 * 1024;
/// One process-wide umask (not per process yet); only reported back to callers.
static UMASK: AtomicU64 = AtomicU64::new(0o022);

fn sys_umask(mask: u64) -> u64 {
    UMASK.swap(mask & 0o777, Ordering::Relaxed)
}

/// readv(fd, iov, iovcnt): scatter read built on sys_read. Stops at the first
/// short read, so terminals and pipes never block waiting to fill later buffers.
fn sys_readv(fd: u64, iov: u64, iovcnt: u64) -> u64 {
    if iovcnt > IOV_MAX { return errno(EINVAL); }
    let mut total: u64 = 0;
    for i in 0..iovcnt {
        let mut entry = [0u8; 16];
        let Some(address) = iov.checked_add(i * 16) else { return errno(EFAULT); };
        if !vmm::copy_from_user(&mut entry, address) {
            return if total > 0 { total } else { errno(EFAULT) };
        }
        let base = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        let length = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        if length == 0 { continue; }
        let read = sys_read(fd, base, length);
        if read >= 0xFFFF_FFFF_FFFF_F000 {
            return if total > 0 { total } else { read };
        }
        total = total.saturating_add(read);
        if read < length { break; }
    }
    total
}

/// preadv/pwritev: scatter/gather I/O at an explicit offset. A short transfer
/// ends the call, as with readv/writev.
fn positioned_vectors(fd: u64, iov: u64, iovcnt: u64, offset: u64, write: bool) -> u64 {
    if iovcnt > IOV_MAX || (offset as i64) < 0 { return errno(EINVAL); }
    let mut total: u64 = 0;
    for i in 0..iovcnt {
        let mut entry = [0u8; 16];
        let Some(address) = iov.checked_add(i * 16) else { return errno(EFAULT); };
        if !vmm::copy_from_user(&mut entry, address) {
            return if total > 0 { total } else { errno(EFAULT) };
        }
        let base = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        let length = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        if length == 0 { continue; }
        let position = offset.saturating_add(total);
        let done = if write {
            sys_pwrite64(fd, base, length, position)
        } else {
            sys_pread64(fd, base, length, position)
        };
        if done >= 0xFFFF_FFFF_FFFF_F000 {
            return if total > 0 { total } else { done };
        }
        total = total.saturating_add(done);
        if done < length { break; }
    }
    total
}

/// preadv2/pwritev2: an offset of -1 means "use and advance the file offset"
/// (plain readv/writev). The RWF_* flags are accepted and ignored.
fn positioned_vectors2(fd: u64, iov: u64, iovcnt: u64, offset: u64, write: bool) -> u64 {
    if offset as i64 == -1 {
        return if write { sys_writev(fd, iov, iovcnt) } else { sys_readv(fd, iov, iovcnt) };
    }
    positioned_vectors(fd, iov, iovcnt, offset, write)
}

/// Path of a regular-file descriptor for pread64/pwrite64.
fn file_for_positioned_io(fd: u64, for_write: bool) -> Result<crate::vfs::FileRef, u64> {
    let pid = scheduler::current_id();
    let files = OPEN_FILES.lock();
    let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else {
        return Err(errno(EBADF));
    };
    match file.kind {
        FdKind::File => {}
        FdKind::Dir => return Err(errno(EISDIR)),
        _ => return Err(errno(ESPIPE)),
    }
    if for_write && !file.writable || !for_write && !file.readable {
        return Err(errno(EBADF));
    }
    Ok(file.file_ref())
}

/// pread64(fd, buf, len, offset): read at `offset` without moving the file offset.
fn sys_pread64(fd: u64, buf: u64, len: u64, offset: u64) -> u64 {
    if (offset as i64) < 0 { return errno(EINVAL); }
    let n = (len as usize).min(MAX_WRITE);
    let path = match file_for_positioned_io(fd, false) { Ok(p) => p, Err(e) => return e };
    if n == 0 { return 0; }
    if !vmm::validate_user_range(buf, n, true) { return errno(EFAULT); }
    let mut data = alloc::vec![0u8; n];
    let read = match path.read_at(offset as usize, &mut data) {
        Ok(read) => read,
        Err(error) => return fs_errno(error),
    };
    if !vmm::copy_to_user(buf, &data[..read]) { return errno(EFAULT); }
    read as u64
}

/// pwrite64(fd, buf, len, offset): write at `offset` without moving the file offset.
fn sys_pwrite64(fd: u64, buf: u64, len: u64, offset: u64) -> u64 {
    if (offset as i64) < 0 { return errno(EINVAL); }
    let n = (len as usize).min(MAX_WRITE);
    let path = match file_for_positioned_io(fd, true) { Ok(p) => p, Err(e) => return e };
    if n == 0 { return 0; }
    let mut data = alloc::vec![0u8; n];
    if !vmm::copy_from_user(&mut data, buf) { return errno(EFAULT); }
    match path.write_at(offset as usize, &data) {
        Ok(written) => written as u64,
        Err(error) => fs_errno(error),
    }
}

/// dup3(old, new, flags): like dup2 but fails if old == new. O_CLOEXEC is accepted
/// and ignored.
fn sys_dup3(old: u64, new: u64, flags: u64) -> u64 {
    if old == new || flags & !O_CLOEXEC != 0 { return errno(EINVAL); }
    let result = sys_dup2(old, new);
    if flags & O_CLOEXEC != 0 && (result as i64) >= 0 {
        set_cloexec(result, true);
    }
    result
}

fn set_cloexec(fd: u64, value: bool) -> bool {
    let pid = scheduler::current_id();
    match OPEN_FILES.lock().iter_mut().find(|f| f.pid == pid && f.fd == fd) {
        Some(file) => {
            file.cloexec = value;
            true
        }
        None => false,
    }
}

/// ftruncate(fd, length). The VFS can only truncate to zero, so other sizes are
/// done by zero-filling (grow) or by rewriting the kept prefix (shrink); both are
/// capped at 64 MiB and a shrink is not crash-safe.
fn sys_ftruncate(fd: u64, length: u64) -> u64 {
    if (length as i64) < 0 { return errno(EINVAL); }
    let length = length as usize;
    let pid = scheduler::current_id();
    let fref = {
        let files = OPEN_FILES.lock();
        let Some(file) = files.iter().find(|f| f.pid == pid && f.fd == fd) else {
            return errno(EBADF);
        };
        if file.kind != FdKind::File || !file.writable { return errno(EINVAL); }
        file.file_ref()
    };
    let current = match fref.size() {
        Ok(size) => size,
        Err(error) => return fs_errno(error),
    };
    if length == current { return 0; }
    if length == 0 {
        return fref.truncate().map_or_else(fs_errno, |_| 0);
    }
    if length > current {
        if length - current > MAX_FILE_RESIZE { return errno(EFBIG); }
        let zeros = [0u8; 4096];
        let mut offset = current;
        while offset < length {
            let chunk = (length - offset).min(zeros.len());
            match fref.write_at(offset, &zeros[..chunk]) {
                Ok(0) => return errno(EIO),
                Ok(written) => offset += written,
                Err(error) => return fs_errno(error),
            }
        }
        return 0;
    }
    if length > MAX_FILE_RESIZE { return errno(EFBIG); }
    let mut keep = alloc::vec![0u8; length];
    let mut filled = 0;
    while filled < length {
        match fref.read_at(filled, &mut keep[filled..]) {
            Ok(0) => return errno(EIO),
            Ok(read) => filled += read,
            Err(error) => return fs_errno(error),
        }
    }
    if let Err(error) = fref.truncate() { return fs_errno(error); }
    let mut offset = 0;
    while offset < length {
        match fref.write_at(offset, &keep[offset..]) {
            Ok(0) => return errno(EIO),
            Ok(written) => offset += written,
            Err(error) => return fs_errno(error),
        }
    }
    0
}

/// Shared by unlink, rmdir and unlinkat. Symlinks are not followed.
fn remove_path(path: &str, want_dir: bool) -> u64 {
    let path = match crate::vfs::resolve_path_lstat(path, &process::cwd(scheduler::current_id())) {
        Ok(path) => path,
        Err(error) => return fs_errno(error),
    };
    // A symbolic link is removed itself (unlink/rm on a link never touches its target).
    if crate::vfs::readlink(&path).is_ok() {
        if want_dir { return errno(ENOTDIR); }
        return crate::vfs::remove_symlink(&path).map_or_else(fs_errno, |_| 0);
    }
    match crate::vfs::stat(&path) {
        Ok(info) if info.is_dir && !want_dir => return errno(EISDIR),
        Ok(info) if !info.is_dir && want_dir => return errno(ENOTDIR),
        Ok(_) => {}
        Err(error) => return fs_errno(error),
    }
    crate::vfs::remove(&path).map_or_else(fs_errno, |_| { inotify::notify(&path,0x200); 0 })
}

fn sys_unlink(path_ptr: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    remove_path(&path, false)
}

fn sys_rmdir(path_ptr: u64) -> u64 {
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    remove_path(&path, true)
}

fn sys_unlinkat(dirfd: u64, path_ptr: u64, flags: u64) -> u64 {
    if flags & !AT_REMOVEDIR != 0 { return errno(EINVAL); }
    let path = match copy_c_path(path_ptr) { Ok(p) => p, Err(e) => return e };
    let path = match at_path(dirfd, &path) { Ok(p) => p, Err(e) => return e };
    remove_path(&path, flags & AT_REMOVEDIR != 0)
}

/// rename: the VFS has no rename, so a regular file is copied to the new name and
/// the old one removed. Directories return EXDEV, which makes `mv` fall back to
/// copying. Not atomic; an existing destination file is overwritten in place.
fn rename_paths(old: &str, new: &str) -> u64 {
    let cwd = process::cwd(scheduler::current_id());
    let old = match crate::vfs::resolve_path_lstat(old, &cwd) { Ok(p) => p, Err(e) => return fs_errno(e) };
    let new = match crate::vfs::resolve_path_lstat(new, &cwd) { Ok(p) => p, Err(e) => return fs_errno(e) };
    match crate::vfs::rename(&old, &new) {
        Ok(()) => return 0,
        Err(crate::vfs::FsError::NotSupported) | Err(crate::vfs::FsError::CrossDevice) => {}
        Err(e) => return fs_errno(e),
    }
    if crate::vfs::readlink(&old).is_ok() {
        // Renaming a symbolic link moves the link itself and replaces whatever
        // non-directory is at the destination.
        if old == new { return 0; }
        if let Ok(info) = crate::vfs::stat(&new) {
            if info.is_dir { return errno(EISDIR); }
            if crate::vfs::readlink(&new).is_err() {
                if let Err(e) = crate::vfs::remove(&new) { return fs_errno(e); }
            }
        }
        return crate::vfs::rename_symlink(&old, &new).map_or_else(fs_errno, |_| 0);
    }
    let source = match crate::vfs::stat(&old) { Ok(info) => info, Err(e) => return fs_errno(e) };
    if old == new { return 0; }
    if source.is_dir { return errno(EXDEV); }
    // A symbolic link at the destination is replaced, not written through.
    if crate::vfs::readlink(&new).is_ok() {
        let _ = crate::vfs::remove_symlink(&new);
    }
    let existed = match crate::vfs::stat(&new) {
        Ok(info) if info.is_dir => return errno(EISDIR),
        Ok(_) => true,
        Err(_) => false,
    };
    let data = match crate::vfs::read_all(&old) { Ok(data) => data, Err(e) => return fs_errno(e) };
    let prepared = if existed { crate::vfs::truncate(&new) } else { crate::vfs::create_file(&new) };
    if let Err(error) = prepared { return fs_errno(error); }
    let mut offset = 0usize;
    while offset < data.len() {
        let result = crate::vfs::write_at(&new, offset, &data[offset..]);
        match result {
            Ok(written) if written > 0 => offset += written,
            other => {
                if !existed { let _ = crate::vfs::remove(&new); }
                return match other { Err(error) => fs_errno(error), _ => errno(EIO) };
            }
        }
    }
    if let Err(error) = crate::vfs::remove(&old) {
        if !existed { let _ = crate::vfs::remove(&new); }
        return fs_errno(error);
    }
    0
}

/// link/linkat. On tmpfs this is a real hard link: both names share one inode
/// (data, mode, times, link count). FAT32 reports EPERM, as Linux's vfat does,
/// read-only filesystems EROFS and different mounts EXDEV. `follow` resolves a
/// final symlink in `old` first (AT_SYMLINK_FOLLOW).
fn link_paths(old: &str, new: &str, follow: bool) -> u64 {
    let cwd = process::cwd(scheduler::current_id());
    let new = match crate::vfs::resolve_path_lstat(new, &cwd) { Ok(p) => p, Err(e) => return fs_errno(e) };
    let old = if follow {
        crate::vfs::resolve_path(old, &cwd)
    } else {
        crate::vfs::resolve_path_lstat(old, &cwd)
    };
    let old = match old { Ok(p) => p, Err(e) => return fs_errno(e) };
    if crate::vfs::readlink(&new).is_ok() || crate::vfs::stat(&new).is_ok() { return errno(EEXIST); }
    match crate::vfs::link(&old, &new) {
        Ok(()) => 0,
        Err(crate::vfs::FsError::IsDirectory) => errno(EPERM),
        // A symbolic link kept outside tmpfs has no inode: link it by copying the link.
        Err(crate::vfs::FsError::NotFound) => match crate::vfs::readlink(&old) {
            Ok(target) => crate::vfs::create_symlink(&target, &new).map_or_else(fs_errno, |_| 0),
            Err(_) => errno(ENOENT),
        },
        Err(e) => fs_errno(e),
    }
}

fn sys_link(old_ptr: u64, new_ptr: u64) -> u64 {
    let old = match copy_c_path(old_ptr) { Ok(p) => p, Err(e) => return e };
    let new = match copy_c_path(new_ptr) { Ok(p) => p, Err(e) => return e };
    link_paths(&old, &new, false)
}

fn sys_linkat(old_dirfd: u64, old_ptr: u64, new_dirfd: u64, new_ptr: u64, flags: u64) -> u64 {
    const AT_SYMLINK_FOLLOW: u64 = 0x400;
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 { return errno(EINVAL); }
    let old = match copy_c_path(old_ptr) { Ok(p) => p, Err(e) => return e };
    let new = match copy_c_path(new_ptr) { Ok(p) => p, Err(e) => return e };
    if old.is_empty() || new.is_empty() { return errno(ENOENT); }
    let old = match at_path(old_dirfd, &old) { Ok(p) => p, Err(e) => return e };
    let new = match at_path(new_dirfd, &new) { Ok(p) => p, Err(e) => return e };
    link_paths(&old, &new, flags & AT_SYMLINK_FOLLOW != 0)
}

fn sys_rename(old_ptr: u64, new_ptr: u64) -> u64 {
    let old = match copy_c_path(old_ptr) { Ok(p) => p, Err(e) => return e };
    let new = match copy_c_path(new_ptr) { Ok(p) => p, Err(e) => return e };
    rename_paths(&old, &new)
}

fn sys_renameat(old_dirfd: u64, old_ptr: u64, new_dirfd: u64, new_ptr: u64) -> u64 {
    let old = match copy_c_path(old_ptr) { Ok(p) => p, Err(e) => return e };
    let new = match copy_c_path(new_ptr) { Ok(p) => p, Err(e) => return e };
    let old = match at_path(old_dirfd, &old) { Ok(p) => p, Err(e) => return e };
    let new = match at_path(new_dirfd, &new) { Ok(p) => p, Err(e) => return e };
    rename_paths(&old, &new)
}

/// gettimeofday(tv, tz): same clock as clock_gettime(CLOCK_REALTIME); tz is zeroed.
fn sys_gettimeofday(tv: u64, tz: u64) -> u64 {
    if tv != 0 {
        let Some(ns) = realtime_ns() else { return errno(ENODEV); };
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
        bytes[8..].copy_from_slice(&((ns % 1_000_000_000) / 1000).to_le_bytes());
        if !vmm::copy_to_user(tv, &bytes) { return errno(EFAULT); }
    }
    if tz != 0 && !vmm::copy_to_user(tz, &[0u8; 8]) { return errno(EFAULT); }
    0
}

fn sys_clock_getres(clock_id: u64, out: u64) -> u64 {
    if clock_id != CLOCK_REALTIME && clock_id != CLOCK_MONOTONIC { return errno(EINVAL); }
    if out == 0 { return 0; }
    let resolution_ns: u64 = if crate::hpet::is_available() { 1 } else { 1_000_000 };
    let mut bytes = [0u8; 16];
    bytes[8..].copy_from_slice(&resolution_ns.to_le_bytes());
    if !vmm::copy_to_user(out, &bytes) { return errno(EFAULT); }
    0
}

/// clock_nanosleep(clock, flags, req, rem). Relative sleeps share nanosleep.
fn sys_clock_nanosleep(clock_id: u64, flags: u64, req: u64, rem: u64) -> u64 {
    if clock_id != CLOCK_REALTIME && clock_id != CLOCK_MONOTONIC { return errno(EINVAL); }
    if flags & !TIMER_ABSTIME != 0 { return errno(EINVAL); }
    if flags & TIMER_ABSTIME == 0 { return sys_nanosleep(req, rem); }
    let mut bytes = [0u8; 16];
    if !vmm::copy_from_user(&mut bytes, req) { return errno(EFAULT); }
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let nanos = i64::from_le_bytes(bytes[8..].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) { return errno(EINVAL); }
    let target = (seconds as u64).saturating_mul(1_000_000_000).saturating_add(nanos as u64);
    loop {
        let now = if clock_id == CLOCK_MONOTONIC {
            monotonic_ns()
        } else {
            match realtime_ns() { Some(ns) => ns, None => return errno(ENODEV) }
        };
        if target <= now { break; }
        if crate::signal::interrupted() { return errno(EINTR); }
        scheduler::sleep_ms(1);
    }
    0
}

/// Fixed, generous limits. (soft, hard) for resources 0..=15.
fn rlimit_values(resource: u64) -> Option<(u64, u64)> {
    const INFINITY: u64 = u64::MAX;
    match resource {
        3 => Some((8 * 1024 * 1024, INFINITY)), // RLIMIT_STACK
        4 => Some((0, INFINITY)),               // RLIMIT_CORE
        7 => Some((MAX_FD, MAX_FD)),            // RLIMIT_NOFILE
        0..=15 => Some((INFINITY, INFINITY)),
        _ => None,
    }
}

/// prlimit64(pid, resource, new, old): reports fixed limits; new limits are
/// validated for readability and accepted but not enforced.
fn sys_prlimit64(pid: u64, resource: u64, new: u64, old: u64) -> u64 {
    if pid != 0 && pid != scheduler::current_id() { return errno(ESRCH); }
    let Some((soft, hard)) = rlimit_values(resource) else { return errno(EINVAL); };
    if old != 0 {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&soft.to_le_bytes());
        bytes[8..].copy_from_slice(&hard.to_le_bytes());
        if !vmm::copy_to_user(old, &bytes) { return errno(EFAULT); }
    }
    if new != 0 {
        let mut bytes = [0u8; 16];
        if !vmm::copy_from_user(&mut bytes, new) { return errno(EFAULT); }
    }
    0
}

fn sys_getrlimit(resource: u64, out: u64) -> u64 {
    sys_prlimit64(0, resource, 0, out)
}

/// Linux `struct sysinfo` (112 bytes). Load averages, shared/buffer RAM and swap
/// are reported as zero.
fn sys_sysinfo(out: u64) -> u64 {
    let mut bytes = [0u8; 112];
    let uptime = monotonic_ns() / 1_000_000_000;
    let total = (pmm::usable_frame_count() as u64).saturating_mul(pmm::PAGE_SIZE);
    let free = (pmm::free_frame_count() as u64).saturating_mul(pmm::PAGE_SIZE);
    let procs = process::list().len().min(u16::MAX as usize) as u16;
    bytes[0..8].copy_from_slice(&uptime.to_le_bytes()); // uptime
    bytes[32..40].copy_from_slice(&total.to_le_bytes()); // totalram
    bytes[40..48].copy_from_slice(&free.to_le_bytes()); // freeram
    bytes[80..82].copy_from_slice(&procs.to_le_bytes()); // procs
    bytes[104..108].copy_from_slice(&1u32.to_le_bytes()); // mem_unit
    if !vmm::copy_to_user(out, &bytes) { return errno(EFAULT); }
    0
}

const IOV_MAX: u64 = 1024;

/// writev(fd, iov, iovcnt): gather write built on sys_write. Stops at the first
/// short write (sys_write caps each call at MAX_WRITE bytes), as Linux may.
fn sys_writev(fd: u64, iov: u64, iovcnt: u64) -> u64 {
    if iovcnt > IOV_MAX { return errno(EINVAL); }
    let mut total: u64 = 0;
    for i in 0..iovcnt {
        let mut entry = [0u8; 16];
        let Some(address) = iov.checked_add(i * 16) else { return errno(EFAULT); };
        if !vmm::copy_from_user(&mut entry, address) {
            return if total > 0 { total } else { errno(EFAULT) };
        }
        let base = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        let length = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        if length == 0 { continue; }
        let written = sys_write(fd, base, length);
        if written >= 0xFFFF_FFFF_FFFF_F000 {
            return if total > 0 { total } else { written };
        }
        total = total.saturating_add(written);
        if written < length { break; }
    }
    total
}

fn sys_sigaltstack(new: u64, old: u64, user_rsp: u64) -> u64 {
    signal_result(crate::signal::sys_sigaltstack(new, old, user_rsp))
}

/// getrandom(buf, len, flags): flags are ignored. At most 4096 bytes are
/// returned per call, which Linux permits (callers must handle short reads).
fn sys_getrandom(buffer: u64, length: u64, _flags: u64) -> u64 {
    sys_secure_random(buffer, length.min(4096))
}

/// Unknown-syscall report. Always printed (not gated on debug-logs) and capped
/// so a program stuck in a retry loop cannot flood the serial port.
fn report_unknown_syscall(frame: &SyscallFrame) {
    static REPORTED: AtomicU64 = AtomicU64::new(0);
    const LIMIT: u64 = 512;
    let count = REPORTED.fetch_add(1, Ordering::Relaxed);
    if count < LIMIT {
        log_busy!(
            "Syscall",
            "Unknown",
            "nr={} ({:#x}) pid={} rip={:#x} args=[{:#x}, {:#x}, {:#x}, {:#x}, {:#x}, {:#x}] -> -ENOSYS",
            frame.rax, frame.rax, scheduler::current_id(), frame.rip,
            frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9
        );
    } else if count == LIMIT {
        log_busy!("Syscall", "Unknown", "further unknown-syscall reports suppressed");
    }
}

#[no_mangle]
extern "C" fn syscall_dispatch(frame: &mut SyscallFrame) {

    crate::idt::enable_interrupts();

    match frame.rax {
        SYS_FORK | SYS_VFORK => frame.rax = do_fork(frame, 0, None),
        SYS_CLONE => frame.rax = sys_clone(frame),
        SYS_CLONE3 => frame.rax = sys_clone3(frame.rdi, frame.rsi, frame),
        SYS_STATX => frame.rax = sys_statx(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8),
        SYS_EXECVE => frame.rax = sys_execve(frame),
        SYS_PIPE_LINUX => frame.rax = sys_pipe_sized(frame.rdi, false, false),
        SYS_OPEN => frame.rax = sys_open(frame.rdi, frame.rsi, frame.rdx),
        SYS_FCNTL => frame.rax = sys_fcntl(frame.rdi, frame.rsi, frame.rdx),
        SYS_ACCESS => frame.rax = sys_access(frame.rdi, frame.rsi),
        SYS_FACCESSAT => frame.rax = sys_faccessat(frame.rdi, frame.rsi, frame.rdx, 0),
        SYS_FACCESSAT2 => frame.rax = sys_faccessat(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_FSYNC | SYS_FDATASYNC => frame.rax = sys_fsync(frame.rdi),
        SYS_FLOCK => frame.rax = sys_flock(frame.rdi, frame.rsi),
        SYS_LINK => frame.rax = sys_link(frame.rdi, frame.rsi),
        SYS_GETITIMER => frame.rax = itimer::sys_getitimer(frame.rdi, frame.rsi),
        SYS_ALARM => frame.rax = itimer::sys_alarm(frame.rdi),
        SYS_SETITIMER => frame.rax = itimer::sys_setitimer(frame.rdi, frame.rsi, frame.rdx),
        SYS_FUTEX => frame.rax = futex::sys_futex(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9),
        SYS_SET_ROBUST_LIST => frame.rax = futex::sys_set_robust_list(frame.rdi, frame.rsi),
        SYS_GET_ROBUST_LIST => frame.rax = futex::sys_get_robust_list(frame.rdi, frame.rsi, frame.rdx),
        SYS_EVENTFD => frame.rax = eventfd::sys_eventfd(frame.rdi),
        SYS_EVENTFD2 => frame.rax = eventfd::sys_eventfd2(frame.rdi, frame.rsi),
        SYS_INOTIFY_INIT1 => frame.rax = inotify::init(frame.rdi),
        SYS_INOTIFY_ADD_WATCH => {
            let raw = match copy_c_path(frame.rsi) { Ok(p)=>p, Err(e)=>{frame.rax=e;return;} };
            let path=match crate::vfs::resolve_path(&raw,&process::cwd(scheduler::current_id())) { Ok(p)=>p,Err(e)=>{frame.rax=fs_errno(e);return;} };
            frame.rax=inotify::add_watch_fd(frame.rdi,path,frame.rdx as u32);
        }
        SYS_INOTIFY_RM_WATCH => frame.rax=inotify::rm_watch_fd(frame.rdi,frame.rsi as i32),
        SYS_IO_URING_SETUP => frame.rax=io_uring::setup(frame.rdi as u32,frame.rsi),
        SYS_IO_URING_ENTER => frame.rax=io_uring::enter(frame.rdi,frame.rsi as u32,frame.rdx as u32,frame.r10 as u32),
        SYS_IO_URING_REGISTER => frame.rax=io_uring::register(frame.rdi,frame.rsi as u32,frame.rdx,frame.r10 as u32),
        SYS_SOCKET => frame.rax = socket::sys_socket(frame.rdi, frame.rsi, frame.rdx),
        SYS_SOCKETPAIR => frame.rax = socket::sys_socketpair(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_BIND => frame.rax = socket::sys_bind(frame.rdi, frame.rsi, frame.rdx),
        SYS_LISTEN => frame.rax = socket::sys_listen(frame.rdi, frame.rsi),
        SYS_CONNECT => frame.rax = socket::sys_connect(frame.rdi, frame.rsi, frame.rdx),
        SYS_ACCEPT => frame.rax = socket::sys_accept4(frame.rdi, frame.rsi, frame.rdx, 0),
        SYS_ACCEPT4 => frame.rax = socket::sys_accept4(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_SENDTO => frame.rax = socket::sys_sendto(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9),
        SYS_RECVFROM => frame.rax = socket::sys_recvfrom(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9),
        SYS_SENDMSG => frame.rax = socket::sys_sendmsg(frame.rdi, frame.rsi, frame.rdx),
        SYS_RECVMSG => frame.rax = socket::sys_recvmsg(frame.rdi, frame.rsi, frame.rdx),
        SYS_SHUTDOWN => frame.rax = socket::sys_shutdown(frame.rdi, frame.rsi),
        SYS_GETSOCKNAME => frame.rax = socket::sys_getsockname(frame.rdi, frame.rsi, frame.rdx),
        SYS_GETPEERNAME => frame.rax = socket::sys_getpeername(frame.rdi, frame.rsi, frame.rdx),
        SYS_SETSOCKOPT => frame.rax = socket::sys_setsockopt(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8),
        SYS_GETSOCKOPT => frame.rax = socket::sys_getsockopt(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8),
        SYS_MSYNC => frame.rax = signal_result(crate::mm::msync(frame.rdi, frame.rsi, frame.rdx)),
        SYS_LINKAT => frame.rax = sys_linkat(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8),
        SYS_GETRUSAGE => frame.rax = sys_getrusage(frame.rdi, frame.rsi),
        SYS_TIMES => frame.rax = sys_times(frame.rdi),
        SYS_STATFS => frame.rax = sys_statfs(frame.rdi, frame.rsi),
        SYS_FSTATFS => frame.rax = sys_fstatfs(frame.rdi, frame.rsi),
        SYS_SCHED_GETAFFINITY => frame.rax = sys_sched_getaffinity(frame.rdi, frame.rsi, frame.rdx),
        SYS_CHMOD => frame.rax = sys_chmod(frame.rdi, frame.rsi),
        SYS_FCHMOD => frame.rax = sys_fchmod(frame.rdi, frame.rsi),
        SYS_FCHMODAT => frame.rax = sys_fchmodat(frame.rdi, frame.rsi, frame.rdx),
        SYS_CHOWN => frame.rax = sys_chown(frame.rdi, frame.rsi, frame.rdx, false),
        SYS_LCHOWN => frame.rax = sys_chown(frame.rdi, frame.rsi, frame.rdx, true),
        SYS_FCHOWN => frame.rax = sys_fchown(frame.rdi, frame.rsi, frame.rdx),
        SYS_FCHOWNAT => frame.rax = sys_fchownat(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8),
        SYS_UTIMENSAT => frame.rax = sys_utimensat(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_UTIMES => frame.rax = sys_utimes(frame.rdi, frame.rsi),
        SYS_FUTIMESAT => frame.rax = sys_futimesat(frame.rdi, frame.rsi, frame.rdx),
        SYS_GETGROUPS => frame.rax = sys_getgroups(frame.rdi),
        SYS_READLINK => frame.rax = sys_readlink(frame.rdi, frame.rsi, frame.rdx),
        SYS_SYMLINK => frame.rax = sys_symlink(frame.rdi, frame.rsi),
        SYS_CHDIR_LINUX => frame.rax = sys_chdir_cstr(frame.rdi),
        SYS_GETCWD_LINUX => frame.rax = sys_getcwd_linux(frame.rdi, frame.rsi),
        SYS_MKDIR_LINUX => frame.rax = sys_mkdir_cstr(frame.rdi, frame.rsi),
        SYS_CLOSE => frame.rax = sys_close(frame.rdi),
        SYS_STAT => frame.rax = sys_stat(frame.rdi, frame.rsi, true),
        SYS_LSTAT => frame.rax = sys_stat(frame.rdi, frame.rsi, false),
        SYS_FSTAT => frame.rax = sys_fstat(frame.rdi, frame.rsi),
        SYS_NEWFSTATAT => frame.rax = sys_newfstatat(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_OPENAT => frame.rax = sys_openat(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_OPEN_LEGACY => frame.rax = sys_open_legacy(frame.rdi, frame.rsi, frame.rdx),
        SYS_STAT_LEGACY => frame.rax = sys_stat_legacy(frame.rdi, frame.rsi, frame.rdx),
        SYS_FSTAT_LEGACY => frame.rax = sys_fstat_legacy(frame.rdi, frame.rsi),
        SYS_BRK => frame.rax = sys_brk(frame.rdi),
        SYS_IOCTL => frame.rax = sys_ioctl(frame.rdi, frame.rsi, frame.rdx),
        SYS_NANOSLEEP => frame.rax = sys_nanosleep(frame.rdi, frame.rsi),
        SYS_UNAME => frame.rax = sys_uname(frame.rdi),
        SYS_SYSLOG => frame.rax = sys_syslog(frame.rdi, frame.rsi, frame.rdx),
        SYS_GETPPID => frame.rax = sys_getppid(),
        SYS_ARCH_PRCTL => frame.rax = sys_arch_prctl(frame.rdi, frame.rsi),
        SYS_GETDENTS64 => frame.rax = sys_getdents64(frame.rdi, frame.rsi, frame.rdx),
        SYS_PIPE2 => frame.rax = sys_pipe2(frame.rdi, frame.rsi),
        SYS_DUP => frame.rax = sys_dup(frame.rdi),
        SYS_DUP2 => frame.rax = sys_dup2(frame.rdi, frame.rsi),
        SYS_CLOCK_GETTIME => frame.rax = sys_clock_gettime(frame.rdi, frame.rsi),
        SYS_READ => frame.rax = sys_read(frame.rdi, frame.rsi, frame.rdx),
        SYS_WRITE => frame.rax = sys_write(frame.rdi, frame.rsi, frame.rdx),
        SYS_LIST_FILES => frame.rax = sys_list_files(frame.rdi, frame.rsi),
        SYS_LIST_PROCESSES => frame.rax = sys_list_processes(frame.rdi, frame.rsi),
        SYS_LIST_BLOCK_DEVICES => frame.rax = sys_list_block_devices(frame.rdi, frame.rsi),
        SYS_LIST_MOUNTS => frame.rax = sys_list_mounts(frame.rdi, frame.rsi),
        SYS_MKDIR => frame.rax = sys_path_mutation(frame.rdi, frame.rsi, true),
        SYS_REMOVE => frame.rax = sys_path_mutation(frame.rdi, frame.rsi, false),
        SYS_SYNC | SYS_SYNC_LINUX | SYS_SYNCFS => frame.rax = sys_sync(),
        SYS_MOUNT => frame.rax = sys_mount(frame.rdi, frame.rsi),
        SYS_ALLOC_PAGES => frame.rax = sys_alloc_pages(frame.rdi),
        SYS_FREE_PAGES => frame.rax = sys_free_pages(frame.rdi, frame.rsi),
        SYS_CHDIR => frame.rax = sys_chdir(frame.rdi, frame.rsi),
        SYS_GETCWD => frame.rax = sys_getcwd(frame.rdi, frame.rsi),
        SYS_LIST_DIRECTORY => {
            frame.rax = sys_list_directory(frame.rdi, frame.rsi, frame.rdx, frame.r10)
        }
        SYS_PANIC => panic!(
            "kernel panic requested by process {}",
            scheduler::current_id()
        ),
        SYS_READ_FILE => frame.rax = sys_read_file(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_UPTIME_MS => frame.rax = pit::uptime_ms(),
        SYS_WALL_TIME => frame.rax = crate::rtc::unix_seconds().unwrap_or(0),
        SYS_SLEEP_MS => {
            scheduler::sleep_ms(frame.rdi);
            frame.rax = 0;
        }
        SYS_EXEC => frame.rax = sys_exec(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_EXEC_IO => {
            frame.rax = sys_exec_io(
                frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
            )
        }
        SYS_PIPE => frame.rax = sys_pipe(frame.rdi),
        SYS_MOUSE_STATE => frame.rax = sys_mouse_state(frame.rdi),
        SYS_MEMORY_INFO => frame.rax = sys_memory_info(frame.rdi),
        SYS_POWER_CONTROL => frame.rax = sys_power_control(frame.rdi),
        SYS_IS_MOUNTPOINT => frame.rax = sys_is_mountpoint(frame.rdi),
        SYS_NET_INFO => frame.rax = sys_net_info(frame.rdi),
        SYS_NET_SEND => frame.rax = sys_net_send(frame.rdi, frame.rsi),
        SYS_NET_RECEIVE => frame.rax = sys_net_receive(frame.rdi, frame.rsi),
        SYS_NET_DHCP => frame.rax = sys_net_dhcp(),
        SYS_NET_CONFIG => frame.rax = sys_net_config(frame.rdi),
        SYS_UDP_SEND => frame.rax = sys_udp_send(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8),
        SYS_UDP_RECEIVE => frame.rax = sys_udp_receive(frame.rdi, frame.rsi, frame.rdx),
        SYS_NET_PING => frame.rax = sys_net_ping(frame.rdi, frame.rsi),
        SYS_DNS_LOOKUP => frame.rax = sys_dns_lookup(frame.rdi, frame.rsi, frame.rdx),
        SYS_TCP_CONNECT => frame.rax = sys_tcp_connect(frame.rdi, frame.rsi),
        SYS_TCP_SEND => frame.rax = sys_tcp_send(frame.rdi, frame.rsi),
        SYS_TCP_RECEIVE => frame.rax = sys_tcp_receive(frame.rdi, frame.rsi, frame.rdx),
        SYS_TCP_CLOSE => frame.rax = sys_tcp_close(),
        SYS_SECURE_RANDOM => frame.rax = sys_secure_random(frame.rdi, frame.rsi),
        SYS_KEYBOARD_EVENT => frame.rax = sys_keyboard_event(frame.rdi),
        SYS_KEYBOARD_FOCUS => frame.rax = sys_keyboard_focus(frame.rdi),
        SYS_KEYBOARD_LAYOUT => frame.rax = sys_keyboard_layout(frame.rdi),
        SYS_SEEK => frame.rax = sys_seek(frame.rdi, frame.rsi as i64, frame.rdx),
        SYS_LSEEK => frame.rax = sys_seek(frame.rdi, frame.rsi as i64, frame.rdx),
        SYS_PIPE_READ_AVAILABLE => frame.rax = sys_pipe_read_available(frame.rdi, frame.rsi, frame.rdx as usize),
        SYS_PIPE_WRITE_AVAILABLE => frame.rax = sys_pipe_write_available(frame.rdi, frame.rsi, frame.rdx as usize),
        SYS_GRAPHICS => {
            frame.rax = sys_graphics(
                frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
            )
        }
        SYS_WAIT4 => frame.rax = sys_waitpid(frame.rdi, frame.rsi, frame.rdx),
        SYS_KILL => frame.rax = sys_kill(frame.rdi, frame.rsi),
        SYS_TKILL => frame.rax = sys_tkill(frame.rdi, frame.rsi),
        SYS_PRCTL => frame.rax = 0, // PR_SET_NAME etc.: accepted and ignored
        SYS_TGKILL => frame.rax = signal_result(crate::signal::sys_tgkill(frame.rdi, frame.rsi, frame.rdx)),
        SYS_MREMAP => frame.rax = signal_result(crate::mm::mremap(frame.rdi, frame.rsi, frame.rdx, frame.r10)),
        SYS_SCHED_YIELD => {
            scheduler::yield_now();
            frame.rax = 0;
        }
        SYS_MMAP => {
            if let Some(mapped)=io_uring::mmap_region(frame.r8,frame.r9,frame.rsi) {
                frame.rax=mapped;
            } else {
                frame.rax = signal_result(crate::mm::mmap(
                    frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9,
                ))
            }
        }
        SYS_MUNMAP => frame.rax = signal_result(crate::mm::munmap(frame.rdi, frame.rsi)),
        SYS_MPROTECT => {
            frame.rax = signal_result(crate::mm::mprotect(frame.rdi, frame.rsi, frame.rdx))
        }
        SYS_MADVISE => {
            frame.rax = signal_result(crate::mm::madvise(frame.rdi, frame.rsi, frame.rdx))
        }
        SYS_RT_SIGACTION => {
            frame.rax = signal_result(crate::signal::sys_sigaction(
                frame.rdi, frame.rsi, frame.rdx, frame.r10,
            ))
        }
        SYS_RT_SIGPROCMASK => {
            frame.rax = signal_result(crate::signal::sys_sigprocmask(
                frame.rdi, frame.rsi, frame.rdx, frame.r10,
            ))
        }
        SYS_RT_SIGRETURN => sys_sigreturn(frame),
        SYS_PAUSE => frame.rax = signal_result(crate::signal::sys_pause()),
        SYS_RT_SIGSUSPEND => {
            frame.rax = signal_result(crate::signal::sys_sigsuspend(frame.rdi, frame.rsi))
        }
        SYS_POLL => frame.rax = poll::sys_poll(frame.rdi, frame.rsi, frame.rdx),
        SYS_PPOLL => frame.rax = poll::sys_ppoll(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8),
        SYS_SELECT => {
            frame.rax = poll::sys_select(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8)
        }
        SYS_PSELECT6 => {
            frame.rax =
                poll::sys_pselect6(frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9)
        }
        SYS_EPOLL_CREATE => frame.rax = poll::sys_epoll_create(frame.rdi),
        SYS_EPOLL_CREATE1 => frame.rax = poll::sys_epoll_create1(frame.rdi),
        SYS_EPOLL_CTL => frame.rax = poll::sys_epoll_ctl(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_EPOLL_WAIT | SYS_EPOLL_PWAIT => {
            frame.rax = poll::sys_epoll_wait(frame.rdi, frame.rsi, frame.rdx, frame.r10)
        }
        SYS_GETPID => frame.rax = scheduler::current_id(),

        SYS_EXIT => {
            let pid = scheduler::current_id();
            let tid = scheduler::current_tid();
            let clear = scheduler::clear_current_tid_address();
            futex::thread_exit(tid);
            futex::clear_child_tid(clear);
            crate::signal::thread_exit(tid);
            if scheduler::thread_count(pid) <= 1 {
                process::exit_current((frame.rdi & 0xff) as i64)
            }
            scheduler::exit()
        }
        SYS_EXIT_GROUP => process::exit_current((frame.rdi & 0xff) as i64),
        SYS_SET_TID_ADDRESS => {
            scheduler::set_current_clear_tid(frame.rdi);
            frame.rax = scheduler::current_tid();
        }
        SYS_SIGALTSTACK => frame.rax = sys_sigaltstack(frame.rdi, frame.rsi, frame.user_rsp),
        SYS_GETRANDOM => frame.rax = sys_getrandom(frame.rdi, frame.rsi, frame.rdx),
        SYS_WRITEV => frame.rax = sys_writev(frame.rdi, frame.rsi, frame.rdx),
        SYS_READV => frame.rax = sys_readv(frame.rdi, frame.rsi, frame.rdx),
        SYS_PREADV => frame.rax = positioned_vectors(frame.rdi, frame.rsi, frame.rdx, frame.r10, false),
        SYS_PWRITEV => frame.rax = positioned_vectors(frame.rdi, frame.rsi, frame.rdx, frame.r10, true),
        SYS_PREADV2 => frame.rax = positioned_vectors2(frame.rdi, frame.rsi, frame.rdx, frame.r10, false),
        SYS_PWRITEV2 => frame.rax = positioned_vectors2(frame.rdi, frame.rsi, frame.rdx, frame.r10, true),
        SYS_PREAD64 => frame.rax = sys_pread64(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_PWRITE64 => frame.rax = sys_pwrite64(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_DUP3 => frame.rax = sys_dup3(frame.rdi, frame.rsi, frame.rdx),
        SYS_FTRUNCATE => frame.rax = sys_ftruncate(frame.rdi, frame.rsi),
        SYS_UNLINK => frame.rax = sys_unlink(frame.rdi),
        SYS_RMDIR => frame.rax = sys_rmdir(frame.rdi),
        SYS_UNLINKAT => frame.rax = sys_unlinkat(frame.rdi, frame.rsi, frame.rdx),
        SYS_RENAME => frame.rax = sys_rename(frame.rdi, frame.rsi),
        SYS_RENAMEAT => frame.rax = sys_renameat(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_GETUID | SYS_GETEUID | SYS_GETGID | SYS_GETEGID => frame.rax = 0,
        SYS_GETPGRP => frame.rax = process::pgid(scheduler::current_id()).unwrap_or(scheduler::current_id()),
        SYS_SETPGID => frame.rax = match process::setpgid(scheduler::current_id(), frame.rdi as u32 as u64, frame.rsi as u32 as u64) {
            Ok(()) => 0,
            Err(e) => errno(e),
        },
        SYS_SETSID => frame.rax = match process::setsid(scheduler::current_id()) {
            Ok(sid) => sid,
            Err(e) => errno(e),
        },
        SYS_GETPGID => frame.rax = {
            let target = if frame.rdi == 0 { scheduler::current_id() } else { frame.rdi as u32 as u64 };
            process::pgid(target).unwrap_or_else(|| errno(ESRCH))
        },
        SYS_GETSID => frame.rax = {
            let target = if frame.rdi == 0 { scheduler::current_id() } else { frame.rdi as u32 as u64 };
            process::sid(target).unwrap_or_else(|| errno(ESRCH))
        },
        SYS_GETTID => frame.rax = scheduler::current_tid(),
        SYS_UMASK => frame.rax = sys_umask(frame.rdi),
        SYS_GETTIMEOFDAY => frame.rax = sys_gettimeofday(frame.rdi, frame.rsi),
        SYS_CLOCK_GETRES => frame.rax = sys_clock_getres(frame.rdi, frame.rsi),
        SYS_CLOCK_NANOSLEEP => frame.rax = sys_clock_nanosleep(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_PRLIMIT64 => frame.rax = sys_prlimit64(frame.rdi, frame.rsi, frame.rdx, frame.r10),
        SYS_GETRLIMIT => frame.rax = sys_getrlimit(frame.rdi, frame.rsi),
        SYS_SYSINFO => frame.rax = sys_sysinfo(frame.rdi),
        TEST_SYSCALL_NUM => {
            TEST_ARG.store(frame.rdi, Ordering::SeqCst);
            TEST_DONE.store(true, Ordering::SeqCst);

            scheduler::exit();
        }
        _ => {
            report_unknown_syscall(frame);
            frame.rax = errno(ENOSYS);
        }
    }

    // Run a pending signal handler before going back to user mode.
    deliver_signals(frame);
}

pub fn enter_user_forked(regs: &scheduler::UserRegs) -> ! {
    unsafe {
        enter_user_forked_asm(regs, (gdt::USER_CS | 3) as u64, (gdt::USER_DS | 3) as u64)
    }
}

pub fn enter_user_mode(entry: u64, user_rsp: u64) -> ! {
    unsafe {
        enter_user_mode_asm(
            entry,
            user_rsp,
            (gdt::USER_CS | 3) as u64,
            (gdt::USER_DS | 3) as u64,
        )
    }
}

const TEST_SYSCALL_NUM: u64 = 0x42;
const TEST_MAGIC: u64 = 0xABCD_1234_DEAD_BEEF;

static TEST_DONE: AtomicBool = AtomicBool::new(false);
static TEST_ARG: AtomicU64 = AtomicU64::new(0);

const USER_CODE_VIRT: u64 = 0x0000_0000_0040_0000;
const USER_STACK_TOP_VIRT: u64 = 0x0000_0000_0060_0000;
const USER_STACK_PAGE_VIRT: u64 = USER_STACK_TOP_VIRT - pmm::PAGE_SIZE;

#[rustfmt::skip]
const USER_TEST_PROGRAM: [u8; 24] = [
    0x48, 0xB8, 0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 
    0x48, 0xBF, 0xEF, 0xBE, 0xAD, 0xDE, 0x34, 0x12, 0xCD, 0xAB, 
    0x0F, 0x05,                                                 
    0xEB, 0xFE,                                                 
];

fn user_test_thread() {
    let Some(code_phys) = pmm::alloc_frame_zeroed() else {
        log_fail!("Syscall", "SelfTest", "No frame for the user code page");
        scheduler::exit();
    };
    let Some(stack_phys) = pmm::alloc_frame_zeroed() else {
        log_fail!("Syscall", "SelfTest", "No frame for the user stack page");
        scheduler::exit();
    };

    unsafe {
        let dst = pmm::phys_to_virt(code_phys);
        core::ptr::copy_nonoverlapping(USER_TEST_PROGRAM.as_ptr(), dst, USER_TEST_PROGRAM.len());
    }

    vmm::map_page(USER_CODE_VIRT, code_phys, vmm::USER_RX);
    vmm::map_page(USER_STACK_PAGE_VIRT, stack_phys, vmm::USER_RW);

    enter_user_mode(USER_CODE_VIRT, USER_STACK_TOP_VIRT);
}

pub fn self_test() {
    TEST_DONE.store(false, Ordering::SeqCst);
    TEST_ARG.store(0, Ordering::SeqCst);

    if scheduler::spawn("usertest", user_test_thread).is_none() {
        log_fail!(
            "Syscall",
            "SelfTest",
            "Could not spawn the user-mode test thread"
        );
        return;
    }

    let deadline = pit::uptime_ms() + 2000;
    while !TEST_DONE.load(Ordering::SeqCst) {
        if pit::uptime_ms() > deadline {
            log_fail!(
                "Syscall",
                "SelfTest",
                "Timed out waiting for a syscall from ring 3"
            );
            return;
        }
        scheduler::yield_now();
    }

    scheduler::sleep_ms(20);

    let code_phys = vmm::translate(USER_CODE_VIRT);
    let stack_phys = vmm::translate(USER_STACK_PAGE_VIRT);
    vmm::unmap_page(USER_CODE_VIRT);
    vmm::unmap_page(USER_STACK_PAGE_VIRT);
    if let Some(p) = code_phys {
        pmm::free_frame(p);
    }
    if let Some(p) = stack_phys {
        pmm::free_frame(p);
    }

    let arg = TEST_ARG.load(Ordering::SeqCst);
    if arg != TEST_MAGIC {
        log_fail!(
            "Syscall",
            "SelfTest",
            "syscall arrived but rdi was {:#018x}, expected {:#018x}",
            arg,
            TEST_MAGIC
        );
        return;
    }

    log_ok!(
        "Syscall",
        "SelfTest",
        "Dropped to ring 3 (cs={:#04x}), `syscall` reached the kernel with rdi={:#018x}, thread torn down cleanly",
        gdt::USER_CS | 3,
        arg
    );
}