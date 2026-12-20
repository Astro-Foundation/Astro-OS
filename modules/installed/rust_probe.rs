#![no_std]
#![allow(dead_code)]
include!("../include/astro_module.rs");

#[no_mangle]
pub extern "C" fn astro_module_init(api: *const Api) -> i32 {
    if api.is_null() { return -1; }
    let api = unsafe { &*api };
    if api.abi_version != 1 { return -2; }
    let mut host = PciAddress { bus: 0, device: 0, function: 0, reserved: 0 };
    if (api.pci_find)(0x8086, 0x29c0, &mut host) {
        let msg = b"Rust module found the Q35 host bridge";
        (api.log)(1, msg.as_ptr(), msg.len());
    }
    0
}
