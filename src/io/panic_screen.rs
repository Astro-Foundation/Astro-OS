use core::fmt::Write;

use crate::console::{CONSOLE, Console};

pub fn force_unlock_all() {
    unsafe {
        crate::logger::LOGGER.force_unlock();
        crate::serial::SERIAL1.force_unlock();
        CONSOLE.force_unlock();
    }
    crate::kmsg::force_unlock();
}

pub fn write_memory_dump<W: Write>(console: &mut W, address: usize, bytes: &[u8]) {
    let length = bytes.len().min(64);
    let _ = writeln!(console, "Memory dump ({} bytes):", length);
    for offset in (0..length).step_by(16) {
        let _ = write!(console, "{:#018x}: ", address.saturating_add(offset));
        for byte in &bytes[offset..(offset + 16).min(length)] {
            let _ = write!(console, "{:02X} ", byte);
        }
        let _ = writeln!(console);
    }
}

pub fn write_crash_context<W: Write>(console: &mut W, fault_cs: Option<u64>) -> Option<(u64, u64)> {
    let Some(context) = crate::scheduler::try_crash_context() else {
        let _ = writeln!(console, "Execution context: unavailable (scheduler busy)");
        return None;
    };

    if context.user_process {
        let mut name = [0u8; 48];
        if let Some(length) = crate::process::try_copy_name(context.id, &mut name) {
            let _ = write!(console, "Process: ");
            for &byte in &name[..length] {
                let ch = if byte.is_ascii_graphic() || byte == b' ' {
                    byte as char
                } else {
                    '?'
                };
                let _ = write!(console, "{}", ch);
            }
            let _ = writeln!(console, " (PID {})", context.id);
        } else {
            let _ = writeln!(
                console,
                "Process: {} (PID {})",
                context.thread_name, context.id
            );
        }
    } else {
        let _ = writeln!(
            console,
            "Kernel thread: {} (TID {})",
            context.thread_name, context.id
        );
    }

    if let Some(cs) = fault_cs {
        let _ = writeln!(
            console,
            "Privilege: {}",
            if cs & 3 == 3 { "user" } else { "kernel" }
        );
    }

    if context.stack_low < context.stack_high {
        Some((context.stack_low, context.stack_high))
    } else {
        None
    }
}

const MAX_TRACE_FRAMES: usize = 16;

fn write_frame<W: Write>(console: &mut W, index: usize, address: u64) {
    let _ = write!(console, "  #{:<2} {:#018x}", index, address);
    if let Some((name, offset)) = crate::symbols::lookup(address) {
        let _ = write!(console, "  {}+{:#x}", crate::symbols::Demangled(name), offset);
    }
    let _ = writeln!(console);
}

pub fn write_stack_trace<W: Write>(
    console: &mut W,
    frame_pointer: u64,
    initial_ip: Option<u64>,
    bounds: Option<(u64, u64)>,
) {
    let _ = writeln!(console, "Stack trace:");
    let mut count = 0;
    if let Some(ip) = initial_ip.filter(|&ip| ip != 0) {
        write_frame(console, 0, ip);
        count = 1;
    }

    let Some((low, high)) = bounds else {
        let _ = writeln!(console, "  (stack bounds unavailable)");
        return;
    };

    let mut current = frame_pointer;
    while count < MAX_TRACE_FRAMES {
        let Some(end) = current.checked_add(16) else {
            break;
        };
        if current < low || end > high || current & 7 != 0 {
            break;
        }

        // Stack bounds alone do not prove that the pages remain mapped.
        let last = end - 1;
        if crate::vmm::try_translate(current).is_none()
            || crate::vmm::try_translate(current + 8).is_none()
            || crate::vmm::try_translate(last).is_none()
        {
            let _ = writeln!(console, "  (stopped: unmapped stack address {:#018x})", current);
            break;
        }
        let (next, return_address) = unsafe {
            let frame = current as *const u64;
            (
                core::ptr::read_volatile(frame),
                core::ptr::read_volatile(frame.add(1)),
            )
        };
        if return_address == 0 || return_address < 0xffff_8000_0000_0000 {
            break;
        }
        write_frame(console, count, return_address);
        count += 1;
        if next <= current || next >= high {
            break;
        }
        current = next;
    }
    if count == 0 {
        let _ = writeln!(console, "  (no frame pointers available)");
    } else if crate::symbols::count() == 0 {
        let _ = writeln!(console, "  (no symbol table loaded; run through run.sh to get names)");
    }
}

pub fn write_registers<W: Write>(out: &mut W, r: &[u64; 18]) {
    let _ = writeln!(out, "Registers:");
    let _ = writeln!(out, " RAX={:016x} RBX={:016x} RCX={:016x} RDX={:016x}", r[0],r[1],r[2],r[3]);
    let _ = writeln!(out, " RSI={:016x} RDI={:016x} RBP={:016x} RSP={:016x}", r[4],r[5],r[6],r[16]);
    let _ = writeln!(out, " R8 ={:016x} R9 ={:016x} R10={:016x} R11={:016x}", r[7],r[8],r[9],r[10]);
    let _ = writeln!(out, " R12={:016x} R13={:016x} R14={:016x} R15={:016x}", r[11],r[12],r[13],r[14]);
    let _ = writeln!(out, " RIP={:016x} RFLAGS={:016x}", r[15],r[17]);
}

const CRASHLOG_CAPACITY: usize = 16 * 1024;
/// Most of the recent kernel log that is appended to the saved report.
const LOG_TAIL_BYTES: usize = 6 * 1024;

// The report lives in static memory: the panic path must not allocate and
// should not put 16 KiB on a thread stack.
static mut CRASH_REPORT: [u8; CRASHLOG_CAPACITY] = [0; CRASHLOG_CAPACITY];

pub struct PanicOutput<'a> {
    console: &'a mut Console,
    report: &'static mut [u8],
    length: usize,
}

impl PanicOutput<'_> {
    /// Appends text to the saved report only (not the screen).
    fn report_only(&mut self, text: &str) {
        let available = self.report.len().saturating_sub(self.length);
        let copied = available.min(text.len());
        self.report[self.length..self.length + copied].copy_from_slice(&text.as_bytes()[..copied]);
        self.length += copied;
    }

    /// Appends the tail of the kernel message buffer to the saved report.
    fn append_log_tail(&mut self) {
        self.report_only("\n--- Recent kernel log ---\n");
        let room = self.report.len().saturating_sub(self.length).min(LOG_TAIL_BYTES);
        let copied = crate::kmsg::copy_tail(&mut self.report[self.length..self.length + room]);
        self.length += copied;
    }

    fn save(&self) -> Result<(), crate::vfs::FsError> {
        crate::vfs::try_write_crashlog(&self.report[..self.length])
    }
}

impl Write for PanicOutput<'_> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        self.console.write_str(text)?;
        let available = self.report.len().saturating_sub(self.length);
        let copied = available.min(text.len());
        self.report[self.length..self.length + copied].copy_from_slice(&text.as_bytes()[..copied]);
        self.length += copied;
        Ok(())
    }
}

pub fn show<F>(cause: &str, error_code: u32, body: F) -> !
where
    F: FnOnce(&mut PanicOutput<'_>),
{
    crate::idt::disable_interrupts();
    force_unlock_all();
    crate::drivers::panic_notify();

    // Keep diagnostics available when booted without a working framebuffer.
    let mut serial = crate::serial::SERIAL1.lock();
    {
        let _ = writeln!(serial, "\n*** ASTROOS KERNEL PANIC: {} ***", cause);
        let _ = writeln!(serial, "Error code: {:#010x}", error_code);
    }

    if let Some(console) = CONSOLE.lock().as_mut() {

        console.clear();

        let _ = write!(console, "\x1b[48;2;0;0;170m\x1b[97m");
        let report: &'static mut [u8] = unsafe { &mut *core::ptr::addr_of_mut!(CRASH_REPORT) };
        let mut output = PanicOutput {
            console,
            report,
            length: 0,
        };

        let _ = writeln!(output, "AstroOS Kernel v{}", env!("CARGO_PKG_VERSION"));
        let _ = writeln!(output, "*** KERNEL PANIC : {} ***", cause);
        let _ = writeln!(output, "ERROR CODE: 0x{:08X}", error_code);
        let (cols, rows) = (output.console.cols(), output.console.rows());
        let _ = writeln!(output, "Display: {} columns x {} rows", cols, rows);
        let uptime_ms = crate::pit::uptime_ms();
        let _ = writeln!(output, "Uptime: {}.{:03} s", uptime_ms / 1000, uptime_ms % 1000);
        if let Some(unix) = crate::rtc::unix_seconds() {
            let _ = writeln!(output, "Unix time: {}", unix);
        }
        let _ = writeln!(output);

        body(&mut output);
        let _ = writeln!(serial, "System halted. Press R to reboot.");

        let _ = writeln!(output);
        let _ = writeln!(output, "System halted.");
        output.append_log_tail();
        let save_result = output.save();
        match save_result {
            Ok(()) => {
                let _ = writeln!(output, "Crash report saved to /disk/crashlog.txt");
            }
            Err(error) => {
                let _ = writeln!(output, "Crash report not saved ({:?}).", error);
            }
        }
        let _ = write!(output.console, "\x1b[0m");
    }

    crate::drivers::panic_reported();

    loop {
        if crate::drivers::ps2::try_read_byte().is_some_and(|key| key == b'r' || key == b'R') {
            crate::power::reboot();
        }
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)); }
    }

}
