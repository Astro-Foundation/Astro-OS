# AstroOS kernel ABI

This describes the system-call interface as implemented in `src/task/syscall.rs`.
The source is authoritative; keep this file in step when adding calls.

## Calling convention

x86_64 `syscall` instruction, Linux register layout:

| Register | Use |
|----------|-----|
| `rax` | syscall number, then return value |
| `rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9` | arguments 1-6 |
| `rcx`, `r11` | clobbered by the CPU (return RIP / RFLAGS) |

All other registers are preserved. Interrupts are enabled while a call runs.

## Return values and errors

A result in `0xFFFF_FFFF_FFFF_F000..=0xFFFF_FFFF_FFFF_FFFF` is `-errno`
(two's complement); anything else is a success value. Errno values follow
Linux (EPERM=1, ENOENT=2, EIO=5, EBADF=9, ENOMEM=12, EFAULT=14, EEXIST=17,
ENOTDIR=20, EISDIR=21, EINVAL=22, ENOTTY=25, ENOSPC=28, ENOSYS=38, ...).
Exception: `brk` returns the current break on failure, as on Linux.

## Conventions

- **Paths are `(ptr, len)` pairs**, not NUL-terminated strings, and at most 255
  bytes. This differs from Linux; a libc port needs a shim that measures the
  string. Relative paths resolve against the process working directory.
- **Descriptors:** 0, 1, 2 are stdin, stdout, stderr. New descriptors take the
  lowest free number >= 3 (`dup` takes the lowest free number >= 0).
- **Structures are little-endian and tightly packed**, as described below.
- User addresses must be below `0x0000_8000_0000_0000`.

### Structures

`struct stat` (144 bytes, Linux x86_64 layout) is returned by `stat`, `lstat`, `fstat` and `newfstatat`: `st_dev` @0, `st_ino` @8, `st_nlink` @16, `st_mode` (u32) @24, `st_uid` (u32) @28, `st_gid` (u32) @32, `st_rdev` @40, `st_size` @48, `st_blksize` @56, `st_blocks` @64 (512-byte units), then atime, mtime, ctime (sec, nsec) @72-119 and reserved space to 144. Type bits are `0o100000` (file), `0o040000` (directory), `0o020000` (character device) or `0o010000` (pipe). Permission bits are 0755 (files, directories), 0666 (devices) and 0600 (pipes); uid, gid, rdev and all timestamps are 0. `st_ino` is a hash of the path.

The legacy stat (`SYS_STAT_LEGACY`, `SYS_FSTAT_LEGACY`) is 16 bytes: `{ mode: u64, size: u64 }` with the same type bits.

`timespec` (16 bytes): `{ tv_sec: u64, tv_nsec: u64 }`.

`utsname`: six 65-byte NUL-padded strings: sysname, nodename, release,
version, machine, domainname.

`termios` (36 bytes, Linux layout): `c_iflag, c_oflag, c_cflag, c_lflag: u32`,
`c_line: u8`, `c_cc: [u8; 19]`.

`winsize` (8 bytes): `{ rows: u16, cols: u16, xpixel: u16, ypixel: u16 }`.

### Filesystem layout

`/` is the initramfs (read-only). `/proc` is procfs (read-only, generated on read): `meminfo`, `cpuinfo`, `uptime`, `version`, `<pid>/status`, `<pid>/comm`, `<pid>/maps`, `<pid>/exe`, and `self` for the caller's own directory. `exe` is a symlink to the live image; `maps` reports ELF, stack, and mmap regions. `/dev` is devfs (`console`, `tty`, `null`,
`zero`, `full`, `urandom`, `random`, `stdin`, `stdout`, `stderr`, `kmsg`). `/dev/full` reads zeroes and writes fail with ENOSPC; the standard stream paths refer to the current process's descriptors. `/tmp` is tmpfs (RAM only, 16 MiB, 8 MiB per
file). The first FAT32 volume found is mounted at `/disk` at boot; other block devices are mounted with `SYS_MOUNT`. The older `/device/*` paths
still work for the same device nodes.

## Linux-compatible calls

These use Linux x86_64 numbers. Where the argument shape differs from Linux it
is called out in the notes.

| Number | Name | Arguments | Notes |
|-------:|------|-----------|-------|
| 0 | `read` | fd, buf, len | Bytes read, 0 at EOF. Reads from the console return one edited line. |
| 1 | `write` | fd, buf, len | Bytes written. At most 4096 bytes per call. |
| 2 | `open` | path_ptr, flags, mode | Linux form: NUL-terminated path. Honors O_RDONLY/O_WRONLY/O_RDWR, O_CREAT, O_EXCL, O_TRUNC, O_APPEND and O_DIRECTORY; O_NOCTTY, O_NONBLOCK, O_CLOEXEC, O_NOFOLLOW, O_LARGEFILE and O_SYNC are accepted and ignored. `mode` is ignored. Directories open read-only for getdents64. The old length-delimited form is `SYS_OPEN_LEGACY` (9048). |
| 3 | `close` | fd |  |
| 4 | `stat` | path_ptr, statbuf | Linux form: NUL-terminated path, writes a 144-byte `struct stat` (see below). The old form is `SYS_STAT_LEGACY` (9049). |
| 5 | `fstat` | fd, statbuf | Writes a Linux `struct stat`. The old 16-byte form is `SYS_FSTAT_LEGACY` (9050). |
| 6 | `lstat` | path_ptr, statbuf | Same as `stat`; symlinks are followed. |
| 20 | `writev` | fd, iov, iovcnt | At most 1024 iovecs. Built on `write`, so it stops at the first short write (4096-byte cap per entry). |
| 131 | `sigaltstack` | new, old | Per-thread alternate stack; supports enable, disable, and SS_ONSTACK reporting. Minimum accepted size is 2048 bytes. SA_ONSTACK handlers run on it. |
| 218 | `set_tid_address` | tidptr | Returns the calling TID; clears the word and wakes one futex waiter when that thread exits. |
| 231 | `exit_group` | status | Terminates all threads in the process and records the process status. |
| 257 | `openat` | dirfd, path_ptr, flags, mode | AT_FDCWD or an open directory fd; flags as for `open`. |
| 262 | `newfstatat` | dirfd, path_ptr, statbuf, flags | AT_FDCWD or a directory fd; AT_EMPTY_PATH works as `fstat`. Symlinks are always followed. |
| 332 | `statx` | dirfd, path, flags, mask, statxbuf | Supported metadata fields are returned; unavailable fields remain zero. |
| 435 | `clone3` | clone_args, size | Initial 64-byte args layout; supported flags match `clone`. |
| 425 | `io_uring_setup` | entries, params | Ring sizes up to 256 entries; setup flags must be zero. Ring mappings use the Linux SQ/CQ/SQE offsets. |
| 426 | `io_uring_enter` | fd, to_submit, min_complete, flags, sig, sigsz | Synchronously executes NOP, READ, WRITE and FSYNC SQEs; GETEVENTS waits up to one second. |
| 427 | `io_uring_register` | fd, opcode, arg, nr_args | Buffer register/unregister accepted; pinning is not implemented. Other operations return EOPNOTSUPP. |
| 46, 47 | `sendmsg`, `recvmsg` | fd, msghdr, flags | AF_UNIX connected stream sockets pass one SOL_SOCKET/SCM_RIGHTS control message. |
| 254 | `inotify_add_watch` | fd, path, mask | Watches exact paths and direct children of watched directories. |
| 255 | `inotify_rm_watch` | fd, wd | Removes the watch and queues IN_IGNORED. |
| 294 | `inotify_init1` | flags | Supports IN_CLOEXEC and IN_NONBLOCK. |
| 318 | `getrandom` | buf, len, flags | Flags ignored. At most 4096 bytes per call. |
| 17 | `pread64` | fd, buf, len, offset | Regular files only (ESPIPE otherwise). Does not move the file offset. At most 4096 bytes per call. |
| 18 | `pwrite64` | fd, buf, len, offset | As `pread64`. Writes at `offset` even for O_APPEND descriptors. |
| 19 | `readv` | fd, iov, iovcnt | At most 1024 iovecs. Built on `read`; stops at the first short read. |
| 77 | `ftruncate` | fd, length | Descriptor must be a regular file open for writing. The VFS only truncates to zero, so growing zero-fills and shrinking rewrites the kept prefix (both capped at 64 MiB; shrinking is not crash-safe). |
| 82 | `rename` | old_ptr, new_ptr | Regular files only: copied to the new name, then the old one removed (not atomic). Directories return `EXDEV`. An existing destination file is overwritten. |
| 84 | `rmdir` | path_ptr | ENOTDIR for non-directories; ENOTEMPTY if not empty. |
| 87 | `unlink` | path_ptr | EISDIR for directories. Symlinks are not followed. |
| 95 | `umask` | mask | One process-wide mask, returned to callers but not applied to anything. |
| 96 | `gettimeofday` | tv, tz | Same clock as `clock_gettime(CLOCK_REALTIME)`; ENODEV if there is no RTC. `tz` is zeroed. |
| 97 | `getrlimit` | resource, out | See `prlimit64`. |
| 99 | `sysinfo` | out | Linux 112-byte struct. Reports uptime, total and free RAM (mem_unit 1) and process count; load, shared, buffer and swap are 0. |
| 102, 104, 107, 108 | `getuid`, `getgid`, `geteuid`, `getegid` | | Always 0. |
| 111 | `getpgrp` | | Returns the pid (no process groups yet). |
| 186 | `gettid` | | Returns the calling thread ID. |
| 229 | `clock_getres` | clock, out | CLOCK_REALTIME and CLOCK_MONOTONIC only. 1 ns with HPET, otherwise 1 ms. |
| 230 | `clock_nanosleep` | clock, flags, req, rem | CLOCK_REALTIME and CLOCK_MONOTONIC; TIMER_ABSTIME supported. Caught unblocked signals interrupt with -EINTR. |
| 263 | `unlinkat` | dirfd, path_ptr, flags | AT_REMOVEDIR selects `rmdir` behavior. |
| 264 | `renameat` | olddirfd, old_ptr, newdirfd, new_ptr | As `rename`. |
| 292 | `dup3` | old, new, flags | EINVAL if old == new. O_CLOEXEC is accepted and ignored. |
| 302 | `prlimit64` | pid, resource, new, old | pid must be 0 or the caller. Reports fixed limits (stack 8 MiB, NOFILE 1024, core 0 soft, others unlimited); new limits are accepted but not enforced. |
| 8 | `lseek` | fd, offset, whence | Alias of SYS_SEEK. Regular files only; a directory accepts (0, SEEK_SET) to rewind. |
| 7 | `poll` | fds, nfds, timeout_ms | struct pollfd as on Linux. At most 1024 descriptors. Level-triggered. Terminal input is readable once one byte is available. |
| 9 | `mmap` | addr, len, prot, flags, fd, off | Anonymous and regular-file mappings. File data is copied into eagerly allocated pages. Writable `MAP_SHARED` mappings write back on `msync`, `munmap`, and process exit; `MAP_PRIVATE` changes are not written back. The address hint is ignored unless `MAP_FIXED`. W^X: PROT_WRITE with PROT_EXEC returns -EACCES. |
| 10 | `mprotect` | addr, len, prot | The range must lie fully inside mmap regions (else -ENOMEM). PROT_NONE makes pages inaccessible. |
| 11 | `munmap` | addr, len | Partial unmaps split regions. Unmapped ranges are ignored. |
| 12 | `brk` | addr | Program break; the start is random per process (somewhere in 0x6000_0000_0000..+4 GiB) and the heap may grow 256 MiB from it. brk(0) queries. Returns the new break, or the current one on failure (Linux semantics, not -errno). |
| 13 | `rt_sigaction` | sig, act, oldact, 8 | Linux kernel `struct sigaction` (handler, flags, restorer, mask: four u64). `SA_RESTORER` is required with a handler. SA_NODEFER and SA_RESETHAND work; SA_SIGINFO is always on (rsi = siginfo, rdx = 0). |
| 14 | `rt_sigprocmask` | how, set, oldset, 8 | SIG_BLOCK=0, SIG_UNBLOCK=1, SIG_SETMASK=2. SIGKILL and SIGSTOP cannot be blocked. |
| 15 | `rt_sigreturn` | - | Called by the handler's restorer. |
| 16 | `ioctl` | fd, request, arg | TCGETS, TCSETS/W/F (accepted, not applied), TIOCGWINSZ, TIOCSWINSZ, TIOCGPGRP, TIOCSPGRP, FIONREAD. Others: -ENOTTY. |
| 23 | `select` | nfds, readfds, writefds, exceptfds, timeval | Up to 1024 descriptors. exceptfds is never set. |
| 24 | `sched_yield` | - |  |
| 28 | `madvise` | addr, len, advice | Accepted and ignored. |
| 32 | `dup` | fd | Lowest free descriptor. The copy keeps its own file offset. |
| 33 | `dup2` | old, new | Closes `new` first. new < 1024. |
| 34 | `pause` | - | Waits for a signal; returns -EINTR. |
| 35 | `nanosleep` | req, rem | Linux timespec req/rem. Caught unblocked signals interrupt with -EINTR and write the remaining relative time to rem. |
| 39 | `getpid` | - |  |
| 56 | `clone` | flags, child_stack, parent_tid, child_tid, tls | `CLONE_THREAD` requires `CLONE_VM`, `CLONE_SIGHAND`, and a writable userspace stack. Creates a scheduled thread sharing the process address space, file table, signal actions, and process resources. `CLONE_SETTLS`, `CLONE_PARENT_SETTID`, `CLONE_CHILD_SETTID`, and `CLONE_CHILD_CLEARTID` are supported. Clone without `CLONE_THREAD` follows the fork path. `getpid` returns the thread-group ID. |
| 60 | `exit` | status | Exits only the calling thread while another thread in the group remains; the last thread exit records the process status. |
| 61 | `wait4` | pid, status_ptr, options |  |
| 62 | `kill` | pid, signal | Only the caller or one of its children. Signal 0 checks existence; 9 always terminates. Others follow the target's disposition: caught signals are queued and run when the target next returns from a system call, default-terminate signals kill it, ignored-by-default ones (CHLD, CONT, URG, WINCH, STOP, TSTP, TTIN, TTOU) do nothing. Stopping is not implemented. |
| 63 | `uname` | out | Linux utsname: six 65-byte fields. |
| 103 | `syslog` | type, buf, len | Kernel message buffer (dmesg). Types: 3 read all, 4 read and clear, 5 clear, 9 bytes available, 10 buffer size (64 KiB). `/dev/kmsg` is a normal file view of the same log: offsets count from the oldest retained byte, `stat` reports the retained size, so `cat`, `head`, `tail` work. Writing to it logs a line as `Userland:Kmsg` (optional `<N>` prefix: 0-3 FAIL, 4 BUSY, 5-6 OK, 7 debug; max 8 lines of 200 chars per write). |
| 110 | `getppid` | - |  |
| 130 | `rt_sigsuspend` | mask, 8 | Replaces the mask, waits for a signal, returns -EINTR (old mask returns after the handler). |
| 158 | `arch_prctl` | code, addr | ARCH_SET_FS (0x1002) and ARCH_GET_FS (0x1003). FS base is per thread. |
| 200 | `tkill` | tid, signal | Sends a signal to one thread in the caller-visible thread groups. |
| 234 | `tgkill` | tgid, tid, signal | Queues caught signals for the target thread; default terminating signals terminate the thread group. Signal masks are per thread. |
| 213 | `epoll_create` | size |  |
| 217 | `getdents64` | fd, buf, len | linux_dirent64 records, `.` and `..` first. d_type: DT_DIR=4, DT_REG=8, DT_CHR=2. |
| 232 | `epoll_wait` | epfd, events, maxevents, timeout_ms | Events are packed 12-byte `{ u32 events, u64 data }`. |
| 233 | `epoll_ctl` | epfd, op, fd, event | ADD, DEL, MOD. Regular files and directories return -EPERM. Edge transitions observed by epoll_wait and EPOLLONESHOT are supported. |
| 228 | `clock_gettime` | clock_id, out | CLOCK_REALTIME=0, CLOCK_MONOTONIC=1. out = { tv_sec: u64, tv_nsec: u64 }. |
| 270 | `pselect6` | nfds, r, w, e, timespec, sigmask | Signal mask argument ignored. |
| 271 | `ppoll` | fds, nfds, timespec, sigmask, size | Signal mask argument ignored. |
| 281 | `epoll_pwait` | as `epoll_wait` | Signal mask argument ignored. |
| 291 | `epoll_create1` | flags | Only EPOLL_CLOEXEC is accepted. |
| 293 | `pipe2` | fds_ptr, flags | Writes two 32-bit descriptors. Only O_CLOEXEC (0o2000000) is accepted. |
| 21 | `access` | path_ptr, mode | Linux NUL-terminated path. Checks existence; permissions are not modeled, so valid mode bits are accepted. |
| 269 | `faccessat` | dirfd, path_ptr, mode | Like `access`, relative to `dirfd` (AT_FDCWD supported). |
| 439 | `faccessat2` | dirfd, path_ptr, mode, flags | Like `faccessat`; honors AT_SYMLINK_NOFOLLOW, AT_EACCESS, AT_EMPTY_PATH. |
| 72 | `fcntl` | fd, command, argument | Supports F_DUPFD, F_GETFD/F_SETFD, F_GETFL/F_SETFL for supported status flags. |
| 79 | `getcwd` | buf, size | Linux form: writes a NUL-terminated path and returns `buf`. |
| 80 | `chdir` | path_ptr | Linux NUL-terminated path. |
| 83 | `mkdir` | path_ptr, mode | Linux NUL-terminated path; mode is accepted but not enforced. |
| 89 | `readlink` | path_ptr, buf, size | Linux NUL-terminated path. Symlink targets are copied without a trailing NUL. |
| 88 | `symlink` | target_ptr, link_path_ptr | Linux NUL-terminated strings. Link metadata is volatile and links are not listed in directories yet. |
| 73 | `flock` | fd, operation | Operation is validated (one of LOCK_SH/EX/UN, optional LOCK_NB). Locks are not recorded and never contend. |
| 74, 75 | `fsync`, `fdatasync` | fd | Flushes all filesystems (as `SYS_SYNC`) for files and directories; EINVAL for terminals, pipes and device nodes, EBADF for bad descriptors. |
| 90 | `chmod` | path_ptr, mode | Succeeds if the path exists. Permissions are not modeled, so nothing changes (including on read-only filesystems). |
| 91 | `fchmod` | fd, mode | Succeeds if `fd` is open. Nothing changes. |
| 268 | `fchmodat` | dirfd, path_ptr, mode | As `chmod`, relative to `dirfd`. No flags argument, as on Linux. |
| 280 | `utimensat` | dirfd, path_ptr, times, flags | `times` (`timespec[2]`) is validated (nsec in range, UTIME_NOW, UTIME_OMIT); a NULL path acts on `dirfd`. Flags: AT_SYMLINK_NOFOLLOW, AT_EMPTY_PATH. Timestamps are not stored. |
| 235 | `utimes` | path_ptr, times | `timeval[2]` is validated (usec < 1000000). Timestamps are not stored. |
| 261 | `futimesat` | dirfd, path_ptr, times | As `utimes`; a NULL path acts on `dirfd`. |
| 115 | `getgroups` | size, list | Always 0 supplementary groups; negative size is EINVAL. |

## AstroOS-specific calls (9001 and up)

These predate the Linux-compatible layer and keep their numbers. Argument
details are in the matching `sys_*` function in `src/task/syscall.rs`.

| Number | Constant | Purpose |
|-------:|----------|---------|
| 9001 | `SYS_LIST_FILES` | List every file (text buffer) |
| 9002 | `SYS_READ_FILE` | Read a whole file by path |
| 9003 | `SYS_UPTIME_MS` | Milliseconds since boot |
| 9004 | `SYS_SLEEP_MS` | Sleep for N milliseconds |
| 9005 | `SYS_EXEC` | Spawn a program (path, argv, env) |
| 9006 | `SYS_LIST_PROCESSES` | Process table (text buffer) |
| 9007 | `SYS_MKDIR` | Create a directory |
| 9008 | `SYS_REMOVE` | Remove a file or empty directory |
| 9009 | `SYS_SYNC` | Flush filesystems |
| 9010 | `SYS_LIST_BLOCK_DEVICES` | Block devices (text buffer) |
| 9011 | `SYS_PANIC` | Deliberate kernel panic (testing) |
| 9012 | `SYS_MOUNT` | Mount a block device |
| 9013 | `SYS_ALLOC_PAGES` | Map N zeroed user pages, returns base |
| 9014 | `SYS_FREE_PAGES` | Unmap pages from SYS_ALLOC_PAGES |
| 9015 | `SYS_CHDIR` | Change directory |
| 9016 | `SYS_GETCWD` | Current directory |
| 9017 | `SYS_LIST_DIRECTORY` | Directory listing (text buffer) |
| 9018 | `SYS_EXEC_IO` | Spawn with stdin/stdout/stderr descriptors |
| 9019 | `SYS_PIPE` | Pipe, two 64-bit descriptors |
| 9020 | `SYS_MOUSE_STATE` | Pointer position, buttons, wheel |
| 9021 | `SYS_GRAPHICS` | Framebuffer surface operations |
| 9022 | `SYS_MEMORY_INFO` | Memory statistics |
| 9023 | `SYS_POWER_CONTROL` | Shutdown / reboot |
| 9024 | `SYS_IS_MOUNTPOINT` | Is this path a mount point |
| 9025 | `SYS_NET_INFO` | NIC / IP configuration |
| 9026 | `SYS_NET_SEND` | Send a raw frame |
| 9027 | `SYS_NET_RECEIVE` | Receive a raw frame |
| 9028 | `SYS_LIST_MOUNTS` | Mount table (text buffer) |
| 9029 | `SYS_NET_DHCP` | Run DHCP |
| 9030 | `SYS_NET_CONFIG` | Set a static IP configuration |
| 9031 | `SYS_UDP_SEND` | Send a UDP datagram |
| 9032 | `SYS_UDP_RECEIVE` | Receive a UDP datagram |
| 9033 | `SYS_NET_PING` | ICMP echo |
| 9034 | `SYS_DNS_LOOKUP` | Resolve a hostname |
| 9035 | `SYS_KEYBOARD_EVENT` | Raw keyboard events |
| 9036 | `SYS_KEYBOARD_FOCUS` | Claim or release keyboard focus |
| 9037 | `SYS_SEEK` | Same as lseek |
| 9038 | `SYS_PIPE_READ_AVAILABLE` | Non-blocking pipe read |
| 9039 | `SYS_PIPE_WRITE_AVAILABLE` | Non-blocking pipe write |
| 9041 | `SYS_TCP_CONNECT` | Open the TCP connection (one at a time) |
| 9042 | `SYS_TCP_SEND` | Send on the TCP connection |
| 9043 | `SYS_TCP_RECEIVE` | Receive from the TCP connection |
| 9044 | `SYS_TCP_CLOSE` | Close the TCP connection |
| 9045 | `SYS_WALL_TIME` | Unix seconds from the RTC |
| 9046 | `SYS_SECURE_RANDOM` | Random bytes via RDRAND |
| 9047 | `SYS_KEYBOARD_LAYOUT` | Get or set the layout |
| 9048 | `SYS_OPEN_LEGACY` | Original `open`: path_ptr, path_len, flags (strict flag set) |
| 9049 | `SYS_STAT_LEGACY` | Original `stat`: path_ptr, path_len, out (16-byte result) |
| 9050 | `SYS_FSTAT_LEGACY` | Original `fstat`: fd, out (16-byte result) |

## Known gaps

- `clone3` implements the initial 64-byte `clone_args` layout for the currently supported `clone` flags. `statx` reports AstroOS metadata, with unsupported birth-time, mount-id, and attribute fields left unset. Robust-list registration and owner-death cleanup are supported for exiting threads; priority-inheritance futexes remain unsupported.
- Inotify reports create, delete, and modify events generated by the syscall file paths for watched paths and direct children of watched directories. Notifications from mmap writes and other future VFS clients are not yet wired in.
- `SCM_RIGHTS` works for connected local AF_UNIX stream sockets, including descriptor lifetime across sender close and `MSG_CMSG_CLOEXEC`. Datagram and pathname-connection descriptor passing remain unsupported.
- `io_uring` supports shared ring mappings and synchronous NOP, READ, WRITE, and FSYNC submissions. Async scheduling, registered buffer pinning, linked requests, cancellation, and most opcodes are not implemented.
- `clone` supports thread creation with `CLONE_THREAD` and the flags listed above; clone-as-process uses the existing fork path. Some Linux clone flags and robust-futex behavior are not implemented.
- `execve`, process groups, sessions, and terminal job control are not fully Linux-compatible.
- `mmap` is eager; demand paging and live coherence between file mappings are absent. Shared writable mappings write back on `msync`, unmap, and exit.
- Signal delivery, `poll`, `select`, `epoll`, pipes, and `wait4` cover a subset of Linux semantics. Blocking pipe reads and relative/absolute sleeps return EINTR for caught unblocked signals; other blocking interfaces may differ.
- Filesystem permissions, ownership, timestamps, and persistent symlinks are not generally modeled.
- Only the `*_LEGACY` calls (9048-9050) and a few 9xxx calls take length-delimited paths; the Linux-numbered calls use NUL-terminated paths.
- Unknown syscalls log `Syscall:Unknown` (number, pid, rip, arguments; first 512 only) and return `-ENOSYS`.
- `struct stat` has no real ownership, permissions or timestamps, and `lstat` does not report symlinks.
- Sockets are a single global TCP connection plus UDP helpers, not BSD socket descriptors.
- Dynamic ELF loading supports `ET_EXEC` programs with `PT_INTERP` and musl's
  `ET_DYN` interpreter. Static PIE supports `R_X86_64_RELATIVE`; glibc's
  interpreter and general ELF relocation by the kernel are not implemented.

## Adding a syscall

1. Add `pub const SYS_NAME: u64 = N;`. Use the Linux x86_64 number if one
   exists, otherwise the next free number from 9001.
2. Implement `fn sys_name(...) -> u64` and return `errno(E...)` on failure.
3. Add the dispatch arm in `syscall_dispatch`.
4. Validate every user pointer with `vmm::validate_user_range`,
   `copy_from_user` or `copy_to_user`.
5. Add a row to this document.
