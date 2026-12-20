# Running Linux programs on AstroOS

AstroOS runs x86-64 Linux ELF files through its Linux syscall ABI. Compatibility
is still partial: static binaries are the easiest target; dynamically linked
programs also need the requested interpreter and every shared library in the
initramfs. Kernel interfaces such as networking, signals, threads, and epoll
are implemented to varying depth, so test the actual application.

## Stage an application

Use the installer with a Linux ELF executable:

```sh
./tools/linux-app-install ./my-linux-program
```

It copies the program to `initramfs/bin` and, for a dynamically linked ELF,
copies its PT_INTERP loader and the libraries reported by `ldd` while
preserving their absolute paths. Then build and boot the image with `./run.sh`.
For cross-compiled binaries, run `ldd` in an environment that can resolve the
target's libraries, or stage those libraries manually.

## Find compatibility gaps

Capture a run's serial log and summarize unimplemented syscall numbers:

```sh
KEEP_SERIAL_LOG=1 ./test.sh
./tools/linux-compat-report /tmp/astroos-test-serial....log
```

Or save ordinary boot output with `./run.sh 2>&1 | tee boot.log` and pass
`boot.log` to the report tool. Unknown syscalls are logged as `-ENOSYS`; absence
of such log entries does not establish that all Linux behavior is supported.

## Current compatibility foundations

The kernel has an ELF loader with dynamic interpreter startup and support for
static PIE relative relocations, a syscall compatibility test binary, file
descriptors and common file operations, `poll`/`ppoll`/`epoll`, `eventfd`, and
socket APIs. The tests exercise selected ABI behavior, including close-on-exec
for epoll and edge-triggered readiness. Linux programs can still depend on
syscalls and details AstroOS does not implement, and external network services
and some socket features remain limited.
