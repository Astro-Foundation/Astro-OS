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

New entries are only ever appended to the API table, so a module compiled against
an older table keeps working. A module that uses a later entry must check that the
kernel's table is large enough first (`ASTRO_API_HAS(api, field)` in C,
`api.has_ctx_probes()` / `has_panic()` / `has_display_register()` in Rust). The C
header, the Rust header and `Api` in `src/kernel_modules.rs` must list the same
fields in the same order.

Appended entries so far:

- `display_register`: registers a display driver for the boot framebuffer.
- `pci_register_ctx` / `pci_register_class_ctx`: like `pci_register` /
  `pci_register_class`, but the probe also receives the `ctx` pointer given at
  registration, so drivers need no globals to find their own state.
- `panic`: reports an unrecoverable module error and stops the kernel with a
  panic screen. Rust modules call `astro_set_api(api)` first thing in
  `astro_module_init` and invoke `astro_panic_handler!();` once at module scope;
  the handler formats "message at file:line" without `core::fmt` (a module cannot
  resolve `memcpy`/`memset`) and passes it to the kernel.

- `pci_claim`: records that the calling module drives a PCI device, so no other
  driver (built-in or module) binds it. Returns false if the device is unknown or
  already owned. Use it when you find your hardware with `pci_find`;
  `pci_register*` claims for you when your probe accepts a device.

`pci_register*` only offers devices that nobody owns yet. A device a built-in driver
(or another module) already drives is skipped without calling your probe, and a
device your probe accepts is recorded under the name `module:<name>` in
`/sys/bus/pci/drivers/`. See `docs/driver-registry.md` for the ownership model.

If `astro_module_init` returns non-zero, or the image cannot be mapped, the loader
unmaps the module and returns its physical pages. Anything the module registered
that points into its code (the display driver) is withdrawn first, and every PCI
device it claimed is released.

Build modules in release mode: debug builds emit calls to panic routines
(`panic_const_add_overflow`, bounds checks, ...) that a module cannot resolve.

Modules are compiled position-independent and may use local relative ELF
relocations. Undefined external symbols are rejected; use the API table for
kernel services. This is a trusted-code interface: a module runs with full
kernel privileges and is not sandboxed. ABI v1 loads at boot and has no unload
or dependency-management facility yet.
