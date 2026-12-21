//! AC'97 codec setup and polled stereo PCM DMA playback.
use crate::drivers::pci;
use core::{
    ptr,
    sync::atomic::{fence, Ordering},
};
use spin::Mutex;

const INTEL: u16 = 0x8086;
const AC97: u16 = 0x2415;
const PAGE: usize = 4096;
const MAX_SAMPLES: usize = 65534;
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Bdl {
    address: u32,
    samples: u16,
    control: u16,
}
struct Dma {
    phys: u64,
    virt: *mut u8,
}
unsafe impl Send for Dma {}
struct Audio {
    bm: u16,
    bdl: Dma,
    buffer: Dma,
}
unsafe impl Send for Audio {}
static AUDIO: Mutex<Option<Audio>> = Mutex::new(None);

pub fn init() {
    let Some(dev) = pci::find(INTEL, AC97) else {
        crate::log_ok!("AC97", "Init", "No Intel AC'97 controller found");
        return;
    };
    let a = dev.address;
    pci::enable_device(a, true, false, true);
    let mixer = pci::read32(a, 0x10) as u16 & !1;
    let bm = pci::read32(a, 0x14) as u16 & !1;
    if mixer == 0 || bm == 0 {
        crate::log_fail!("AC97", "Init", "Controller has unassigned I/O BARs");
        return;
    }
    let Some(bdl) = dma(1) else {
        crate::log_fail!("AC97", "Init", "Could not allocate DMA descriptor list");
        return;
    };
    let Some(buffer) = dma(32) else {
        crate::log_fail!("AC97", "Init", "Could not allocate PCM DMA buffer");
        return;
    };
    unsafe {
        outw(bm + 0x2c, 0);
        for _ in 0..100_000 {
            core::hint::spin_loop()
        }
        if inw(bm + 0x26) & 1 == 0 {
            crate::log_fail!("AC97", "Init", "Codec did not become ready after reset");
            return;
        }
        // Mute bits clear, minimum attenuation; use the standard 48 kHz front DAC.
        outw(mixer + 0x02, 0x0000);
        outw(mixer + 0x2c, 48_000);
        outb(bm + 0x1b, 0x02); // stop/reset the PCM output channel
        outl(bm + 0x10, bdl.phys as u32);
        outb(bm + 0x15, 0);
    }
    *AUDIO.lock() = Some(Audio { bm, bdl, buffer });
    crate::drivers::registry::claim(a, "ac97");
    crate::log_ok!(
        "AC97",
        "Init",
        "AC'97 codec ready; 48 kHz stereo PCM DMA playback available"
    );
}

/// Plays interleaved signed 16-bit stereo samples at 48 kHz and waits for DMA completion.
pub fn play_pcm(samples: &[i16]) -> Result<(), &'static str> {
    if samples.is_empty() || samples.len() > MAX_SAMPLES || samples.len() % 2 != 0 {
        return Err("PCM input must contain 1..65534 interleaved stereo samples");
    }
    let mut guard = AUDIO.lock();
    let Some(audio) = guard.as_mut() else {
        return Err("AC'97 device unavailable");
    };
    unsafe {
        ptr::copy_nonoverlapping(
            samples.as_ptr().cast::<u8>(),
            audio.buffer.virt,
            samples.len() * 2,
        );
        ptr::write_volatile(
            audio.bdl.virt.cast::<Bdl>(),
            Bdl {
                address: audio.buffer.phys as u32,
                samples: samples.len() as u16,
                control: 1 << 15,
            },
        );
        fence(Ordering::Release);
        outb(audio.bm + 0x1b, 0x02); // reset channel
        for _ in 0..10_000 {
            if inb(audio.bm + 0x16) & 0x0f == 0 {
                break;
            }
        }
        outl(audio.bm + 0x10, audio.bdl.phys as u32);
        outb(audio.bm + 0x15, 0);
        outb(audio.bm + 0x16, 0x1c); // clear status bits
        outb(audio.bm + 0x1b, 0x01); // RUN
    }
    let deadline = crate::clock::Deadline::after_ms(
        (samples.len() as u64 * 1000 / 96_000).saturating_add(1000),
    );
    loop {
        if unsafe { inb(audio.bm + 0x16) & 1 != 0 } {
            return Ok(());
        }
        if deadline.expired() {
            unsafe { outb(audio.bm + 0x1b, 0) }
            return Err("AC'97 playback timed out");
        }
        core::hint::spin_loop()
    }
}

fn dma(pages: usize) -> Option<Dma> {
    let phys = crate::pmm::alloc_contiguous(pages)?;
    if phys > u32::MAX as u64 {
        crate::pmm::free_frames(phys, pages);
        return None;
    }
    let virt = crate::pmm::phys_to_virt(phys);
    unsafe { ptr::write_bytes(virt, 0, pages * PAGE) }
    Some(Dma { phys, virt })
}
unsafe fn outb(port: u16, value: u8) {
    core::arch::asm!("out dx, al",in("dx")port,in("al")value,options(nomem,nostack,preserves_flags))
}
unsafe fn outw(port: u16, value: u16) {
    core::arch::asm!("out dx, ax",in("dx")port,in("ax")value,options(nomem,nostack,preserves_flags))
}
unsafe fn outl(port: u16, value: u32) {
    core::arch::asm!("out dx, eax",in("dx")port,in("eax")value,options(nomem,nostack,preserves_flags))
}
unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    core::arch::asm!("in al, dx",in("dx")port,out("al")value,options(nomem,nostack,preserves_flags));
    value
}
unsafe fn inw(port: u16) -> u16 {
    let value: u16;
    core::arch::asm!("in ax, dx",in("dx")port,out("ax")value,options(nomem,nostack,preserves_flags));
    value
}
