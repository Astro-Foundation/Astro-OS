#![allow(dead_code)]

//! QEMU `isa-debug-exit` support, used by `test.sh` to report results.
//!
//! The device is started with `-device isa-debug-exit,iobase=0xf4,iosize=0x04`.
//! Writing a value `v` makes QEMU exit with status `(v << 1) | 1`, so
//! `Success` becomes 33 and `Failed` becomes 35.

const DEBUG_EXIT_PORT: u16 = 0xF4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitCode {
    Success = 0x10,
    Failed = 0x11,
}

/// Leaves QEMU with the given status. On real hardware (or without the
/// device) the write is ignored and the CPU halts.
pub fn exit(code: ExitCode) -> ! {
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") DEBUG_EXIT_PORT,
            in("eax") code as u32,
            options(nomem, nostack, preserves_flags),
        );
    }
    loop {
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}

/// Ends a `test-harness` boot: PASS if no FAIL/CRITICAL line was logged.
pub fn finish_boot_test() -> ! {
    let failures = crate::logger::fail_count();
    if failures == 0 {
        crate::println!("TEST RESULT: PASS");
        exit(ExitCode::Success);
    }

    crate::println!("TEST RESULT: FAIL ({} failing log line(s))", failures);
    let log = crate::kmsg::snapshot();
    if let Ok(text) = core::str::from_utf8(&log) {
        for line in text
            .lines()
            .filter(|line| line.ends_with("[FAIL]") || line.ends_with("[CRITICAL]"))
        {
            crate::println!("  {}", line);
        }
    }
    exit(ExitCode::Failed);
}
