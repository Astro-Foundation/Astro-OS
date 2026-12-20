#ifndef ASTRO_MODULE_H
#define ASTRO_MODULE_H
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
typedef bool (*astro_pci_probe_fn)(astro_pci_address address);
typedef struct astro_module_api {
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
} astro_module_api;
/* Return zero on success. Modules run in ring 0 and must use only this API. */
ASTRO_MODULE_EXPORT int astro_module_init(const astro_module_api *api);
#endif
