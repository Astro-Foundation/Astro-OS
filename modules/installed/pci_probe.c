#include "astro_module.h"

typedef struct {
    const astro_module_api *api;
    uint32_t bound;
} probe_state;

static probe_state state;

static bool probe_pci(astro_pci_address address, void *ctx) {
    probe_state *self = ctx;
    uint32_t id = self->api->pci_read32(address, 0);
    if ((uint16_t)id != 0x8086) return false;
    self->bound++;
    static const uint8_t message[] = "third-party PCI class driver bound an Intel host bridge";
    self->api->log(1, message, sizeof(message) - 1);
    return true;
}

int astro_module_init(const astro_module_api *api) {
    if (!api || api->abi_version != ASTRO_MODULE_ABI ||
        !ASTRO_API_HAS(api, pci_register_class_ctx)) return -1;
    state.api = api;
    return api->pci_register_class_ctx(0x06, 0x00, probe_pci, &state) ? 0 : -2;
}