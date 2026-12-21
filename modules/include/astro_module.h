#ifndef ASTRO_MODULE_H
#define ASTRO_MODULE_H
/* AstroOS module API, C side. Keep in step with `Api` in src/kernel_modules.rs
 * and with astro_module.rs: the field order below IS the ABI. New entries are
 * only ever appended; check ASTRO_API_HAS() before using one, because an older
 * kernel's table is shorter (see struct_size). */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#define ASTRO_MODULE_ABI 1u
#if defined(__GNUC__)
#define ASTRO_MODULE_EXPORT __attribute__((visibility("default")))
#else
#define ASTRO_MODULE_EXPORT
#endif
typedef struct { uint8_t bus, device, function, reserved; } astro_pci_address;
/* Geometry a display driver reports after programming a mode. */
typedef struct { uint32_t width, height, pitch, bpp; } astro_mode_info;
typedef bool (*astro_pci_probe_fn)(astro_pci_address address);
/* Probe that also receives the ctx pointer given at registration. */
typedef bool (*astro_pci_probe_ctx_fn)(astro_pci_address address, void *ctx);
/* Programs width x height at 32 bpp; must not log. */
typedef bool (*astro_set_mode_fn)(uint32_t width, uint32_t height, astro_mode_info *out);
typedef struct astro_module_api {
    /* ---- original ABI v1 table ---- */
    uint32_t abi_version, struct_size;
    void (*log)(uint8_t level, const uint8_t *message, size_t length);
    bool (*pci_find)(uint16_t vendor, uint16_t device, astro_pci_address *out);
    uint32_t (*pci_read32)(astro_pci_address address, uint8_t offset);
    void (*pci_write32)(astro_pci_address address, uint8_t offset, uint32_t value);
    void (*pci_enable)(astro_pci_address address, bool io, bool memory, bool bus_master);
    size_t (*pci_register)(uint16_t vendor, uint16_t device, astro_pci_probe_fn probe);
    size_t (*pci_register_class)(uint8_t class_code, uint8_t subclass, astro_pci_probe_fn probe);
    uint8_t *(*map_mmio)(uint64_t physical, uint64_t length);
    uint8_t *(*dma_alloc)(size_t pages, uint64_t *physical_out);
    void (*dma_free)(uint64_t physical, size_t pages);
    /* ---- appended entries ---- */
    bool (*display_register)(const uint8_t *name, size_t name_length, uint64_t vram_physical,
                             uint64_t vram_size, uint32_t max_width, uint32_t max_height,
                             astro_set_mode_fn set_mode);
    /* Return the number of devices the probe claimed. */
    size_t (*pci_register_ctx)(uint16_t vendor, uint16_t device, astro_pci_probe_ctx_fn probe, void *ctx);
    size_t (*pci_register_class_ctx)(uint8_t class_code, uint8_t subclass,
                                     astro_pci_probe_ctx_fn probe, void *ctx);
    /* Stops the kernel with a panic screen showing the message; never returns. */
    void (*panic)(const uint8_t *message, size_t length);
    /* Marks the device as driven by this module so no other driver binds it.
     * False if it is unknown or already owned. pci_register* claims for you;
     * use this when you find your hardware with pci_find instead. */
    bool (*pci_claim)(astro_pci_address address);
} astro_module_api;

/* True if the kernel's table is large enough to contain `field`. */
#define ASTRO_API_HAS(api, field) \
    ((api)->struct_size >= offsetof(astro_module_api, field) + sizeof((api)->field))

/* Return zero on success. Modules run in ring 0 and must use only this API. */
ASTRO_MODULE_EXPORT int astro_module_init(const astro_module_api *api);
#endif
