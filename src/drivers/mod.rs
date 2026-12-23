pub mod ahci;
pub mod e1000;
pub mod net;
pub mod nvme;
pub mod pci;
pub mod registry;
pub mod ps2;
pub mod usb;
pub mod virtio_blk;
pub mod virtio_gpu;
pub mod ac97;
pub mod virtio_net;
pub mod virtio_rng;

pub mod rtl8139;
pub mod virtio_input;
pub mod hda;

pub mod virtio_console;
pub mod cputemp;
pub mod i6300esb;
pub mod i801_smbus;
pub mod pcspeaker;
pub mod rtl8168;
pub mod pvpanic;
pub mod virtio_balloon;

/// Registers the drivers that use the registry and starts their service thread.
/// A new `registry::Driver` only needs a line in this list.
pub fn init_registered() {
    let list: [&'static dyn registry::Driver; 5] = [
        &pvpanic::DRIVER,
        &i6300esb::DRIVER,
        &virtio_balloon::DRIVER,
        &i801_smbus::DRIVER,
        &i801_smbus::AMD_DRIVER,
    ];
    // Start the thread first: without it the watchdog would reset the machine.
    if crate::scheduler::spawn("driver-service", service).is_none() {
        crate::log_fail!("Drivers", "Init", "Could not start the driver service thread");
        return;
    }
    for driver in list {
        if registry::register_driver(driver).is_err() {
            crate::log_fail!("Drivers", "Init", "duplicate driver name {}", driver.name());
        }
    }
    pcspeaker::beep(880, 80);
}

fn service() {
    loop {
        registry::poll_all();
        crate::scheduler::sleep_ms(1000);
    }
}

/// Called first thing by the panic screen. Takes no locks and does not allocate.
pub fn panic_notify() {
    // Stop the watchdog so it cannot reboot away the crash report.
    i6300esb::disarm();
}

/// Called once the panic screen has been drawn.
pub fn panic_reported() {
    pcspeaker::panic_beeps();
    pvpanic::notify();
}
