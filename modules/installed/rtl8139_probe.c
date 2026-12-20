#include "astro_module.h"

/* Per-module state, handed to the probe through the registration's ctx pointer
 * instead of living in a file-level pointer the probe has to reach for. */
typedef struct {
    const astro_module_api *api;
} rtl8139_state;

static rtl8139_state state;

static bool bind_rtl8139(astro_pci_address address, void *ctx) {
    const astro_module_api *kernel = ((rtl8139_state *)ctx)->api;
    uint32_t identity = kernel->pci_read32(address, 0x00);
    uint32_t bar0 = kernel->pci_read32(address, 0x10);
    if ((uint16_t)identity != 0x10ec || (uint16_t)(identity >> 16) != 0x8139 ||
        (bar0 & 1u) == 0) return false;

    kernel->pci_enable(address, true, false, true);
    static const uint8_t message[] = "third-party RTL8139 module bound the QEMU NIC and enabled PCI bus mastering";
    kernel->log(1, message, sizeof(message) - 1);
    return true;
}

int astro_module_init(const astro_module_api *api) {
    if (!api || api->abi_version != ASTRO_MODULE_ABI ||
        !ASTRO_API_HAS(api, pci_register_ctx)) return -1;
    state.api = api;
    (void)api->pci_register_ctx(0x10ec, 0x8139, bind_rtl8139, &state);
    return 0;
}