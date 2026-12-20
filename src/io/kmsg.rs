#![allow(dead_code)]

//! Kernel message ring buffer (a `dmesg` equivalent).
//!
//! Every log line is also stored here as plain text with an uptime stamp.
//! It is a fixed static buffer, so it works from the earliest boot stage and
//! inside the panic path. Positions are absolute byte counts since boot.

use crate::sync::IrqMutex;
use alloc::vec::Vec;

pub const CAPACITY: usize = 64 * 1024;

struct Ring {
    buf: [u8; CAPACITY],
    /// Total bytes ever written.
    total: u64,
    /// Bytes before this position were cleared by the user.
    floor: u64,
}

impl Ring {
    fn oldest(&self) -> u64 {
        self.floor.max(self.total.saturating_sub(CAPACITY as u64))
    }
}

static RING: IrqMutex<Ring> = IrqMutex::new(Ring {
    buf: [0; CAPACITY],
    total: 0,
    floor: 0,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The requested position has already been overwritten or cleared.
    Overwritten,
}

/// Appends text. Silently dropped if the buffer is busy (for example when a
/// log call interrupts another one); never blocks.
pub fn push(bytes: &[u8]) {
    let Some(mut ring) = RING.try_lock() else {
        return;
    };
    for &byte in bytes {
        let index = (ring.total % CAPACITY as u64) as usize;
        ring.buf[index] = byte;
        ring.total += 1;
    }
}

pub fn total_written() -> u64 {
    RING.lock().total
}

/// Number of bytes currently retained.
pub fn len() -> usize {
    let ring = RING.lock();
    (ring.total - ring.oldest()) as usize
}

pub fn clear() {
    let mut ring = RING.lock();
    ring.floor = ring.total;
}

/// Reads from absolute position `position`. Returns 0 bytes at the end.
pub fn read_at(position: u64, out: &mut [u8]) -> Result<usize, ReadError> {
    let ring = RING.lock();
    if position < ring.oldest() {
        return Err(ReadError::Overwritten);
    }
    if position >= ring.total {
        return Ok(0);
    }
    let count = out.len().min((ring.total - position) as usize);
    for (offset, slot) in out[..count].iter_mut().enumerate() {
        *slot = ring.buf[((position + offset as u64) % CAPACITY as u64) as usize];
    }
    Ok(count)
}

/// Reads at `offset` bytes after the oldest retained byte, like a plain file
/// whose size is [`len`]. Never fails: shell tools (cat, tail, head) just see
/// the current retained text, even if older text has scrolled out meanwhile.
pub fn read_relative(offset: usize, out: &mut [u8]) -> usize {
    let ring = RING.lock();
    let position = ring.oldest() + offset as u64;
    if position >= ring.total {
        return 0;
    }
    let count = out.len().min((ring.total - position) as usize);
    for (index, slot) in out[..count].iter_mut().enumerate() {
        *slot = ring.buf[((position + index as u64) % CAPACITY as u64) as usize];
    }
    count
}

/// Handles text written to `/dev/kmsg` (`echo hello > /dev/kmsg`).
///
/// Each line becomes one log entry tagged `Userland:Kmsg`. An optional
/// `<N>` prefix picks the level: 0-3 FAIL, 4 BUSY, 5-6 OK, 7 debug; no prefix
/// means OK. Input is limited to 8 lines of 200 printable ASCII characters.
pub fn inject(data: &[u8]) {
    const MAX_LINES: usize = 8;
    const MAX_LINE: usize = 200;
    for raw in data.split(|&b| b == b'\n').filter(|l| !l.is_empty()).take(MAX_LINES) {
        let mut line = raw;
        let mut level = 6u8;
        if line.len() >= 3 && line[0] == b'<' && line[1].is_ascii_digit() && line[2] == b'>' {
            level = line[1] - b'0';
            line = &line[3..];
        }
        let mut text = alloc::string::String::new();
        for &byte in line.iter().take(MAX_LINE) {
            text.push(if (0x20..0x7f).contains(&byte) { byte as char } else { '?' });
        }
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match level {
            0..=3 => crate::log_fail!("Userland", "Kmsg", "{}", text),
            4 => crate::log_busy!("Userland", "Kmsg", "{}", text),
            7..=9 => crate::log_debug!("Userland", "Kmsg", "{}", text),
            _ => crate::log_ok!("Userland", "Kmsg", "{}", text),
        }
    }
}

/// Copies the most recent text into `out`, starting at a line boundary.
/// Uses `try_lock`, so it is safe in the panic path.
pub fn copy_tail(out: &mut [u8]) -> usize {
    let Some(ring) = RING.try_lock() else {
        return 0;
    };
    let available = (ring.total - ring.oldest()) as usize;
    let take = available.min(out.len());
    let start = ring.total - take as u64;
    for (offset, slot) in out[..take].iter_mut().enumerate() {
        *slot = ring.buf[((start + offset as u64) % CAPACITY as u64) as usize];
    }
    if take < available {
        // We cut into the middle of a line; drop the partial first line.
        if let Some(newline) = out[..take].iter().position(|&b| b == b'\n') {
            out.copy_within(newline + 1..take, 0);
            return take - newline - 1;
        }
    }
    take
}

/// Copy of everything retained (heap allocation, so not for the panic path).
pub fn snapshot() -> Vec<u8> {
    let mut data = alloc::vec![0u8; CAPACITY];
    let length = copy_tail(&mut data);
    data.truncate(length);
    data
}

/// Panic path: break a lock held by the context we interrupted.
pub fn force_unlock() {
    unsafe { RING.force_unlock() };
}
