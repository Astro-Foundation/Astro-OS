//! PC speaker, driven by PIT channel 2. Short beep at boot, three on panic.
//! Lock-free port I/O, so it is safe to use from the panic screen.

unsafe fn inb(port: u16) -> u8 {
    let v: u8;
    core::arch::asm!("in al, dx", in("dx") port, out("al") v, options(nomem, nostack, preserves_flags));
    v
}
unsafe fn outb(port: u16, v: u8) {
    core::arch::asm!("out dx, al", in("dx") port, in("al") v, options(nomem, nostack, preserves_flags));
}

/// Busy-waits for `ms` using the calibrated clock.
fn wait(ms: u64) {
    crate::clock::spin_until(ms, || false);
}

pub fn beep(hz: u32, ms: u64) {
    if !crate::clock::is_calibrated() || !(20..=20_000).contains(&hz) {
        return;
    }
    let divisor = 1_193_182 / hz;
    unsafe {
        outb(0x43, 0xb6); // channel 2, square wave
        outb(0x42, divisor as u8);
        outb(0x42, (divisor >> 8) as u8);
        let old = inb(0x61);
        outb(0x61, old | 3); // gate the timer onto the speaker
        wait(ms);
        outb(0x61, old & !3);
    }
}

pub fn panic_beeps() {
    for _ in 0..3 {
        beep(440, 200);
        if crate::clock::is_calibrated() {
            wait(100);
        }
    }
}
