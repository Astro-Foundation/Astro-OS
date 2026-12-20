#include "astro_module.h"
static const astro_module_api *kernel;

static bool probe_pci(astro_pci_address address) {
    uint32_t id = kernel->pci_read32(address, 0);
    if ((uint16_t)id != 0x8086) return false;
    static const uint8_t message[] = "third-party PCI class driver bound an Intel host bridge";
    kernel->log(1, message, sizeof(message) - 1);
    return true;
}

int astro_module_init(const astro_module_api *api) {
    if (!api || api->abi_version != ASTRO_MODULE_ABI ||
        api->struct_size < sizeof(*api)) return -1;
    kernel = api;
    return api->pci_register_class(0x06, 0x00, probe_pci) ? 0 : -2;
}
