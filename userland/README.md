# AstroOS userland checks

`libastro` is a small wrapper library for the syscall ABI, not a libc.

`./run.sh` builds the freestanding ABI smoke program and boots it as `/init` by
default. `./test.sh` builds a static musl regression init and boots it in
headless QEMU. The test init also runs the ABI smoke program from `/bin/abi-test`
before reporting its exit status to the kernel test harness.

The QEMU suite covers pthread creation/join, shared address space, distinct
TIDs, per-thread TLS, futex joins, per-thread signal masks, `tkill`/`tgkill`,
interrupted pipe reads and sleeps, alternate signal stacks, shared/private file
mappings, `msync`/unmap writeback, `exit_group`, and `execve` from a nonleader thread.
It is an integration suite for the supported ABI subset, not full Linux
conformance. Set `MUSL_CC`, `PROFILE`, or `TIMEOUT` to override the defaults.
