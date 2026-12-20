<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/branding/white_transparent.png">
    <img alt="AstroOS" src="assets/branding/black_transparent.png" width="420">
  </picture>
</p>

<h1 align="center">AstroOS</h1>

<p align="center">
  A hobby x86-64 operating system written in Rust, built to run real Linux software.
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> ·
  <a href="#whats-inside">What's inside</a> ·
  <a href="#docs">Docs</a> ·
  <a href="#roadmap">Roadmap</a>
</p>

---

AstroOS is a from-scratch kernel with its own scheduler, memory manager, drivers and filesystems. It speaks the Linux x86-64 syscall ABI, so ordinary static musl binaries such as BusyBox, Bash, Lua and SQLite run on it unmodified.

## Quick start

You need a Linux x86-64 host with:

- `rustup` and the bare-metal target: `rustup target add x86_64-unknown-none`
- `qemu-system-x86_64`, `xorriso`, `gcc`, GNU `tar`, and `binutils`
- optionally `dosfstools`, to format the scratch disks

```sh
git clone https://github.com/Astro-Foundation/Astro-OS.git
cd Astro-OS
./run.sh
```

That builds the kernel, packs the initramfs, makes a bootable ISO and starts it in QEMU. Limine is fetched and built automatically on the first run.

| Command | What it does |
|---|---|
| `./run.sh` | Build and boot in a QEMU window |
| `HEADLESS=1 ./run.sh` | Boot with serial output only |
| `PROFILE=dev ./run.sh` | Debug build |
| `./test.sh` | Boot headless and report PASS or FAIL |
| `./userland/build-extras.sh` | Rebuild the bundled programs (needs `musl-gcc`) |

At the `astro#` prompt, try `astrofetch`.

## What's inside

**Kernel**
- Boots through Limine, with its own page tables (NX, SMEP, SMAP) and a preemptive round-robin scheduler
- ACPI, APIC, HPET and PCI, plus PS/2 and xHCI USB keyboard and mouse
- Storage: AHCI, NVMe, VirtIO block, FAT32 and an initramfs
- Network: RTL8139, Intel E1000 and VirtIO drivers, with an in-kernel TCP/UDP stack
- Virtual filesystems: `/proc`, `/sys`, `/dev` and `/tmp`
- Framebuffer console and a small graphics syscall for full-screen programs

**Linux compatibility**
- ELF loader with static PIE support
- Threads, futexes, signals, `poll` and `epoll`, `eventfd`, `inotify`, pipes and Unix and TCP/UDP sockets
- Static musl binaries are the easiest target. See [docs/LINUX_PROGRAMS.md](docs/LINUX_PROGRAMS.md)

**Userland**
- Shells and tools: BusyBox (`ash`) and Bash
- Languages and libraries: Lua, MicroPython, SQLite, `jq`, TinyCC, zlib, xz and zstd
- Written for AstroOS, in [`userland/tools`](userland/tools):

| Program | Description |
|---|---|
| `astrofetch` | System info with the AstroOS logo |
| `imgview` | Show a BMP image full screen |
| `life` | Conway's Game of Life |
| `mandelbrot` | Interactive Mandelbrot explorer |
| `probe` | Check which syscalls the kernel supports |
| `resolution` | Change the display mode at runtime |

## Docs

- [Kernel ABI](docs/ABI.md): syscall numbers, structures and filesystem layout
- [Running Linux programs](docs/LINUX_PROGRAMS.md): staging apps and finding compatibility gaps
- [Userland checks](userland/README.md): the QEMU regression suite
- [Kernel modules](modules/README.md)

## Project layout

```
src/        kernel (Rust): arch, drivers, filesystems, tasks, syscalls
userland/   libastro, test programs, tools and build scripts
initramfs/  files packed into the boot image
docs/       ABI and compatibility notes
modules/    kernel module examples and headers
assets/     fonts and branding
```

## Roadmap

- [ ] Writable persistent storage on a real disk
- [ ] Dynamic linking
- [ ] A text editor and more native tools
- [ ] Doom
- [ ] A window manager

Ideas and pull requests are welcome.

## License

AstroOS is released under the [MIT License](LICENSE). Bundled third-party software (BusyBox, Bash, Lua, SQLite and others) keeps its own license.