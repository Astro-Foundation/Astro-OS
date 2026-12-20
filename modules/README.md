# AstroOS third-party kernel modules

AstroOS modules are native x86-64 ring-0 ELF shared objects wrapped in an
`.amod` header. The kernel loads installed packages from
`/lib/modules/*.amod` in the boot initramfs after the initramfs is mounted.

## Build and install

```sh
tools/amod-build path/to/driver.c [module-name]
tools/amod-build path/to/driver.rs [module-name]
tools/amod-install path/to/driver.c   # builds and installs for the next boot
tools/amod-install target/modules/driver.amod
```

`run.sh` builds sources in `modules/installed/` into `.amod` packages and
includes them in the boot image. Remove a source from that directory to stop
installing it on subsequent images. `modules/examples/` is for sources that
should not be installed automatically.

C modules include `modules/include/astro_module.h`. Rust modules can include
`modules/include/astro_module.rs`. Both export this entry point:

```c
int astro_module_init(const astro_module_api *api);
```

Return zero to accept the module. The API provides logging, PCI discovery and
config-space access, PCI command setup, MMIO mapping, and contiguous DMA page
allocation/freeing. PCI modules can register vendor/device or class probes;
matching devices are passed to the probe during module initialization. The
ABI is defined by `ASTRO_MODULE_ABI` (currently 1).

Modules are compiled position-independent and may use local relative ELF
relocations. Undefined external symbols are rejected; use the API table for
kernel services. This is a trusted-code interface: a module runs with full
kernel privileges and is not sandboxed. ABI v1 loads at boot and has no unload
or dependency-management facility yet.
