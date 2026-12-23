#![no_std]
#![no_main]

extern crate alloc;

mod arch {
    pub mod acpi;
    pub mod clock;
    pub mod cpu;
    pub mod fpu;
    pub mod gdt;
    pub mod hpet;
    pub mod idt;
    pub mod interrupts;
    pub mod ioapic;
    pub mod lapic;
    pub mod pic;
    pub mod pit;
    pub mod power;
    pub mod qemu;
    pub mod rtc;
}

pub mod drivers;

mod filesystem {
    pub mod fat32;
    pub mod fs_probe;
    pub mod initramfs;
    pub mod partition;
    pub mod procfs;
    pub mod sysfs;
    pub mod tmpfs;
    pub mod vfs;
}

mod io {
    pub mod block;
    pub mod console;
    pub mod framebuffer;
    pub mod kmsg;
    pub mod logger;
    pub mod panic_screen;
    pub mod serial;
    pub mod symbols;
}

mod memory {
    pub mod heap;
    pub mod pmm;
    pub mod vmm;
}

mod task {
    pub mod blocking;
    pub mod elf;
    pub mod mm;
    pub mod process;
    pub mod scheduler;
    pub mod signal;
    pub mod sync;
    pub mod syscall;
    pub mod tty;
    pub mod watchdog;
}

pub mod input;
pub mod network;
mod kernel_modules;

// Kernel code refers to its modules as `crate::<name>` regardless of the
// directory they live in, so re-export everything at the crate root.
pub use arch::{acpi, clock, cpu, fpu, gdt, hpet, idt, interrupts, ioapic, lapic, pic, pit, power, qemu, rtc};
pub use filesystem::{fat32, fs_probe, initramfs, partition, procfs, sysfs, tmpfs, vfs};
pub use io::{block, console, framebuffer, kmsg, logger, panic_screen, serial, symbols};
pub use memory::{heap, pmm, vmm};
pub use task::{blocking, elf, mm, process, scheduler, signal, sync, syscall, tty, watchdog};

use core::fmt::Write;
use core::panic::PanicInfo;
use limine::BaseRevision;

#[used]
#[link_section = ".requests"]
static BASE_REVISION: BaseRevision = BaseRevision::new();

#[used]
#[link_section = ".requests_start_marker"]
static _START_MARKER: limine::request::RequestsStartMarker =
    limine::request::RequestsStartMarker::new();

#[used]
#[link_section = ".requests_end_marker"]
static _END_MARKER: limine::request::RequestsEndMarker = limine::request::RequestsEndMarker::new();

#[no_mangle]
unsafe extern "C" fn _start() -> ! {
    serial::SERIAL1.lock().init();

    assert!(BASE_REVISION.is_supported());

    log_ok!("Kernel", "Init", "AstroOS booting via Limine");

    framebuffer::init();
    framebuffer::self_test();
    framebuffer::bench("pre-VMM, bootloader mapping");

    gdt::init();
    idt::init();
    fpu::init();

    core::arch::asm!("int3");
    log_ok!(
        "IDT",
        "SelfTest",
        "Breakpoint exception handled and returned"
    );

    pmm::init();
    pmm::self_test();

    vmm::init();
    vmm::self_test();
    cpu::init();
    cpu::self_test();
    framebuffer::bench("post-VMM, write-combining");

    heap::init();
    symbols::init();
    drivers::virtio_gpu::init();

    console::init();
    // Uncomment to preview the panic screen after framebuffer/console setup.
    println!("\x1b[1;36mWelcome to AstroOS!\x1b[0m");
    println!();
    heap::self_test();

    pic::init();
    let mut apic_ready = false;
    if let Some(madt) = acpi::find_madt() {
        if ioapic::init(&madt)
            && ioapic::supports_isa_irq(0)
            && ioapic::supports_isa_irq(1)
            && lapic::init(madt.local_apic_addr)
        {
            interrupts::use_apic();
            apic_ready = true;
            log_ok!("APIC", "Init", "I/O APIC interrupt routing enabled");
        }
    }
    if !apic_ready {
        log_ok!(
            "IRQ",
            "Init",
            "APIC setup unavailable; continuing with legacy PIC routing"
        );
    }
    pit::init(1000);
    idt::enable_interrupts();
    pit::self_test();
    hpet::init();
    hpet::self_test();
    pit::use_hpet_clock();
    clock::init();
    clock::self_test();
    rtc::init();

    drivers::pci::init();
    drivers::registry::init();

    drivers::ps2::init();
    drivers::usb::init();
    drivers::ahci::init();
    drivers::nvme::init();
    drivers::virtio_blk::init();
    drivers::virtio_net::init();
    drivers::virtio_rng::init();
    drivers::virtio_input::init();
    drivers::virtio_console::init();
    drivers::rtl8139::init();
    drivers::hda::init();
    drivers::ac97::init();
    drivers::e1000::init();
    // Registered early (not in init_registered) so DHCP below can use it.
    if drivers::registry::register_driver(&drivers::rtl8168::DRIVER).is_err() {
        log_fail!("RTL8168", "Init", "driver name already taken");
    }

    scheduler::init();
    scheduler::self_test();

    blocking::self_test();

    syscall::init();
    syscall::self_test();

    vmm::address_space_self_test();

    // Configure the network (address, gateway, DNS) once the scheduler can yield.
    if drivers::net::info().is_ok() {
        match network::dhcp() {
            Ok(cfg) => log_ok!(
                "DHCP",
                "Lease",
                "{}.{}.{}.{}/{}.{}.{}.{} gateway {}.{}.{}.{} dns {}.{}.{}.{}",
                cfg.address[0], cfg.address[1], cfg.address[2], cfg.address[3],
                cfg.netmask[0], cfg.netmask[1], cfg.netmask[2], cfg.netmask[3],
                cfg.gateway[0], cfg.gateway[1], cfg.gateway[2], cfg.gateway[3],
                cfg.dns_server[0], cfg.dns_server[1], cfg.dns_server[2], cfg.dns_server[3]
            ),
            Err(_) => log_fail!("DHCP", "Lease", "No DHCP lease obtained; network stays unconfigured"),
        }
    }

    initramfs::init();
    initramfs::self_test();
    kernel_modules::init();
    drivers::registry::self_test();
    framebuffer::display_self_test();
    vfs::init();
    vfs::automount_disks();
    procfs::self_test();
    sysfs::self_test();
    mm::self_test();

    process::self_test();
    if scheduler::spawn("usb-service", drivers::usb::xhci::service).is_none() {
        log_fail!("USB", "Service", "Could not start USB polling worker");
    }
    watchdog::init();
    drivers::init_registered();

    tty::self_test();
    tty::init();

    process::start_init();

    if cfg!(feature = "test-harness") {
        qemu::finish_boot_test();
    }

    log_ok!(
        "Kernel",
        "Init",
        "Initialization complete, handing over to the scheduler"
    );

    scheduler::exit();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    log_critical!("Kernel", "Panic", "{}", info);
    let stack_pointer: *const u8;
    let frame_pointer: u64;
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) stack_pointer, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mov {}, rbp", out(reg) frame_pointer, options(nomem, nostack, preserves_flags));
    }
    panic_screen::show("INTERNAL KERNEL ERROR", 0xE000_0001, |w| {
        let _ = writeln!(w, "{}", info);
        if let Some(location) = info.location() {
            let _ = writeln!(w, "Location: {}:{}:{}", location.file(), location.line(), location.column());
        }
        let stack_bounds = panic_screen::write_crash_context(w, None);
        panic_screen::write_stack_trace(w, frame_pointer, None, stack_bounds);
        let stack_bytes = unsafe { core::slice::from_raw_parts(stack_pointer, 128) };
        let _ = writeln!(w);
        panic_screen::write_memory_dump(w, stack_pointer as usize, stack_bytes);
    });
}