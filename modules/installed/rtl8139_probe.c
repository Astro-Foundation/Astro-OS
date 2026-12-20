#include "astro_module.h"

static const astro_module_api *kernel;

static bool bind_rtl8139(astro_pci_address address) {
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
        api->struct_size < sizeof(*api)) return -1;
    kernel = api;
    (void)api->pci_register(0x10ec, 0x8139, bind_rtl8139);
    return 0;
}
