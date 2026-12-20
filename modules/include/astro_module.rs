#[repr(C)]
#[derive(Clone, Copy)]
pub struct PciAddress { pub bus: u8, pub device: u8, pub function: u8, pub reserved: u8 }
pub type PciProbe = extern "C" fn(PciAddress) -> bool;
#[repr(C)]
pub struct Api {
    pub abi_version: u32,
    pub struct_size: u32,
    pub log: extern "C" fn(u8, *const u8, usize),
    pub pci_find: extern "C" fn(u16, u16, *mut PciAddress) -> bool,
    pub pci_read32: extern "C" fn(PciAddress, u8) -> u32,
    pub pci_write32: extern "C" fn(PciAddress, u8, u32),
    pub pci_enable: extern "C" fn(PciAddress, bool, bool, bool),
    pub pci_register: extern "C" fn(u16, u16, PciProbe) -> usize,
    pub pci_register_class: extern "C" fn(u8, u8, PciProbe) -> usize,
    pub map_mmio: extern "C" fn(u64, u64) -> *mut u8,
    pub dma_alloc: extern "C" fn(usize, *mut u64) -> *mut u8,
    pub dma_free: extern "C" fn(u64, usize),
}
