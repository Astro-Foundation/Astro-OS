#![allow(dead_code)]

//! Kernel symbol table for readable backtraces.
//!
//! `run.sh` writes `kernel.sym` (one `ADDRESS NAME` pair per line, sorted by
//! address, produced by `nm`) and Limine loads it as a boot module.

use alloc::vec::Vec;
use core::fmt::{self, Write};
use spin::Once;

use crate::{log_ok, log_busy};

struct Symbol {
    addr: u64,
    name: &'static str,
}

static SYMBOLS: Once<Vec<Symbol>> = Once::new();

/// Largest distance from a symbol start we still call "inside" it.
const MAX_OFFSET: u64 = 0x10_0000;

pub fn init() {
    let Some(bytes) = crate::initramfs::module_bytes("kernel.sym") else {
        log_busy!(
            "Symbols",
            "Init",
            "No kernel.sym module (empty or missing); backtraces show raw addresses"
        );
        return;
    };
    let Ok(text) = core::str::from_utf8(bytes) else {
        log_busy!("Symbols", "Init", "kernel.sym is not valid text; ignoring it");
        return;
    };

    let mut symbols = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let (Some(address), Some(name)) = (fields.next(), fields.next()) else {
            continue;
        };
        if let Ok(addr) = u64::from_str_radix(address, 16) {
            symbols.push(Symbol { addr, name });
        }
    }
    symbols.sort_by_key(|symbol| symbol.addr);
    let count = symbols.len();
    SYMBOLS.call_once(|| symbols);
    log_ok!("Symbols", "Init", "{} kernel symbols loaded", count);
}

pub fn count() -> usize {
    SYMBOLS.get().map(|symbols| symbols.len()).unwrap_or(0)
}

/// Finds the symbol containing `addr` and the offset into it.
pub fn lookup(addr: u64) -> Option<(&'static str, u64)> {
    let symbols = SYMBOLS.get()?;
    let index = symbols.partition_point(|symbol| symbol.addr <= addr);
    let symbol = symbols.get(index.checked_sub(1)?)?;
    let offset = addr - symbol.addr;
    (offset <= MAX_OFFSET).then_some((symbol.name, offset))
}

/// Writes `name+0xoffset` for an address, or nothing if it is unknown.
pub fn write_symbol<W: Write>(out: &mut W, addr: u64) {
    if let Some((name, offset)) = lookup(addr) {
        let _ = write!(out, "{}+{:#x}", Demangled(name), offset);
    }
}

/// Displays a Rust symbol (legacy or v0 mangling) in readable form, without
/// the trailing hash. Names it does not recognise are printed unchanged.
pub struct Demangled<'a>(pub &'a str);

impl fmt::Display for Demangled<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `{:#}` omits the hash suffix of legacy symbols.
        write!(f, "{:#}", rustc_demangle::demangle(self.0))
    }
}
