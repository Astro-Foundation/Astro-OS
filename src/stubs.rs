//! Temporary placeholders for EonOS modules that haven't been ported yet.
//! Your arch/* files call into these. When you bring over the real module,
//! delete its block from this file and add `mod <name>;` to main.rs instead.

/// Real scheduler goes here. For now: no tasks, no preemption.
pub mod scheduler {
    pub fn tick() {}

    pub fn current_id() -> u64 {
        0
    }

    pub fn preempt_if_needed() {}
}

/// Real process management goes here.
pub mod process {
    pub fn exit_current(code: i64) -> ! {
        crate::log_fail!(
            "Process",
            "Exit",
            "exit_current({}) called but there are no processes yet",
            code
        );
        loop {
            unsafe { core::arch::asm!("cli; hlt") };
        }
    }
}

/// PIC-only interrupt routing. The real module should pick LAPIC/IOAPIC when
/// ACPI provides them and fall back to the PIC otherwise.
pub mod interrupts {
    use crate::pic;

    pub fn init() {
        pic::init();
    }

    pub fn unmask_isa_irq(irq: u8) {
        pic::unmask(irq);
    }

    pub fn mask_isa_irq(irq: u8) {
        pic::mask(irq);
    }

    pub fn end_of_interrupt(irq: u8) {
        pic::end_of_interrupt(irq);
    }
}

/// Virtual memory manager placeholder. `map_mmio` just uses Limine's higher
/// half direct map, which is NOT guaranteed to be uncached; the real vmm must
/// map device memory with uncached attributes.
pub mod vmm {
    use limine::request::HhdmRequest;

    #[used]
    #[link_section = ".requests"]
    static HHDM_REQUEST: HhdmRequest = HhdmRequest::new();

    pub fn hhdm_offset() -> u64 {
        HHDM_REQUEST
            .get_response()
            .map(|response| response.offset())
            .unwrap_or(0)
    }

    pub fn map_mmio(phys: u64, _len: usize) -> *mut u8 {
        (hhdm_offset() + phys) as *mut u8
    }

    pub fn try_translate(_virt: u64) -> Option<u64> {
        None
    }
}

/// ACPI placeholder: only the types lapic.rs / ioapic.rs need. There is no
/// MADT parser yet, so nothing calls lapic::init / ioapic::init.
pub mod acpi {
    #[derive(Clone, Copy)]
    pub struct IsaOverride {
        pub isa_irq: u8,
        pub gsi: u32,
        pub flags: u16,
    }

    #[derive(Clone, Copy)]
    pub struct IoApicInfo {
        pub id: u8,
        pub mmio_base: u32,
        pub gsi_base: u32,
    }

    pub struct MadtInfo {
        pub local_apic_addr: u64,
        pub ioapics: [IoApicInfo; 4],
        pub ioapic_count: usize,
        pub overrides: [IsaOverride; 16],
        pub override_count: usize,
    }
}

/// Minimal crash screen. Prints to the console and serial, then halts.
/// Replace with the real panic_screen when it's ported.
pub mod panic_screen {
    use core::fmt::{self, Write};

    use crate::console::CONSOLE;
    use crate::serial;

    struct Out;

    impl Write for Out {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            serial::write_str(s);
            if let Some(mut guard) = CONSOLE.try_lock() {
                if let Some(console) = guard.as_mut() {
                    let _ = console.write_str(s);
                }
            }
            Ok(())
        }
    }

    /// Called from the fatal exception path, so locks may be held by the code
    /// that just crashed.
    pub fn force_unlock_all() {
        unsafe { crate::logger::force_unlock() };
    }

    pub fn show<F>(title: &str, code: u32, body: F) -> !
    where
        F: FnOnce(&mut dyn Write),
    {
        let mut out = Out;
        let _ = write!(
            out,
            "\n\x1b[1;31m*** KERNEL PANIC: {} (code {}) ***\x1b[0m\n\n",
            title, code
        );
        body(&mut out);
        let _ = write!(out, "\nSystem halted.\n");
        loop {
            unsafe { core::arch::asm!("cli; hlt") };
        }
    }

    pub fn write_crash_context(w: &mut dyn Write, cs: Option<u64>) -> Option<(u64, u64)> {
        if let Some(cs) = cs {
            let _ = writeln!(
                w,
                "Mode: {} (cs={:#06x})",
                if cs & 3 == 3 { "user" } else { "kernel" },
                cs
            );
        }
        None
    }

    pub fn write_stack_trace(
        w: &mut dyn Write,
        _rbp: u64,
        rip: Option<u64>,
        _bounds: Option<(u64, u64)>,
    ) {
        let _ = writeln!(w, "Stack trace: not available yet");
        if let Some(rip) = rip {
            let _ = writeln!(w, "  at {:#018x}", rip);
        }
    }

    pub fn write_memory_dump(w: &mut dyn Write, base: usize, bytes: &[u8]) {
        let _ = writeln!(w, "Memory at {:#018x}:", base);
        for (index, chunk) in bytes.chunks(16).enumerate() {
            let _ = write!(w, "{:#018x}: ", base + index * 16);
            for byte in chunk {
                let _ = write!(w, "{:02x} ", byte);
            }
            let _ = writeln!(w);
        }
    }
}