#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::pmm::{self, PAGE_SIZE};
use crate::vmm::{self, AddressSpace};

pub const LOAD_MIN: u64 = 0x1000;

pub const LOAD_MAX: u64 = 0x0000_4000_0000_0000;

const MAX_SEGMENTS: usize = 16;
const MAX_PHDRS: u16 = 64;

const MAX_PAGES: u64 = 16 * 1024;

const EHDR_SIZE: usize = 64;
const PHDR_SIZE: usize = 56;

const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_DYNAMIC: u32 = 2;
const DT_NULL: i64 = 0;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;
const R_X86_64_RELATIVE: u32 = 8;

const PF_X: u32 = 1;
const PF_W: u32 = 2;

/// What the process loader needs to build the initial stack (auxiliary vector).
#[derive(Clone, Debug)]
pub struct LoadInfo {
    pub entry: u64,
    pub load_base: u64,
    /// User address of the program header table, or 0 if no loaded segment contains it.
    pub phdr: u64,
    pub phent: u64,
    pub phnum: u64,
    pub interpreter: Option<String>,
    pub mappings: Vec<LoadRegion>,
}

#[derive(Clone, Copy, Debug)]
pub struct LoadRegion {
    pub start: u64,
    pub pages: usize,
    pub prot: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ElfError {
    TooShort,

    BadMagic,

    NotElf64Le,

    NotExecutable,

    WrongArch,

    BadHeader,

    Dynamic,

    Truncated,

    BadSegment,

    TooManySegments,

    Overlap,

    WritableExecutable,

    TooLarge,

    NoLoadable,

    BadEntry,

    NoMemory,
}

impl ElfError {
    pub fn as_str(self) -> &'static str {
        match self {
            ElfError::TooShort => "file too short for an ELF header",
            ElfError::BadMagic => "not an ELF file (bad magic)",
            ElfError::NotElf64Le => "not a 64-bit little-endian ELF",
            ElfError::NotExecutable => "not a supported executable (ET_EXEC or ET_DYN)",
            ElfError::WrongArch => "not an x86-64 executable",
            ElfError::BadHeader => "bad program header table",
            ElfError::Dynamic => "unsupported ELF relocation or interpreter configuration",
            ElfError::Truncated => "header or segment extends past the end of the file",
            ElfError::BadSegment => "segment size or address is invalid",
            ElfError::TooManySegments => "too many loadable segments",
            ElfError::Overlap => "loadable segments overlap",
            ElfError::WritableExecutable => "segment is both writable and executable",
            ElfError::TooLarge => "image is too large",
            ElfError::NoLoadable => "no loadable segments",
            ElfError::BadEntry => "entry point is not inside an executable segment",
            ElfError::NoMemory => "out of memory",
        }
    }
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

struct Segment {
    vaddr: u64,
    offset: u64,
    filesz: u64,
    memsz: u64,
    flags: u32,
}

struct Page {
    phys: u64,
    writable: bool,
    executable: bool,
}

const fn align_down(v: u64) -> u64 {
    v & !(PAGE_SIZE - 1)
}

const fn align_up(v: u64) -> u64 {
    (v + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

fn rd16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn rd64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o],
        b[o + 1],
        b[o + 2],
        b[o + 3],
        b[o + 4],
        b[o + 5],
        b[o + 6],
        b[o + 7],
    ])
}

struct ParsedElf {
    entry: u64,
    segments: Vec<Segment>,
    phdr: u64,
    phnum: u64,
    interpreter: Option<String>,
    dynamic: Vec<(u64, u64)>,
}

fn parse(image: &[u8], load_base: u64) -> Result<ParsedElf, ElfError> {
    if image.len() < EHDR_SIZE {
        return Err(ElfError::TooShort);
    }
    if &image[0..4] != b"\x7fELF" {
        return Err(ElfError::BadMagic);
    }

    if image[4] != 2 || image[5] != 1 {
        return Err(ElfError::NotElf64Le);
    }
    let elf_type = rd16(image, 16);
    if elf_type != ET_EXEC && elf_type != ET_DYN {
        return Err(ElfError::NotExecutable);
    }
    if elf_type == ET_EXEC && load_base != 0 {
        return Err(ElfError::BadSegment);
    }
    if rd16(image, 18) != EM_X86_64 {
        return Err(ElfError::WrongArch);
    }

    let entry = rd64(image, 24)
        .checked_add(load_base)
        .ok_or(ElfError::BadEntry)?;
    let phoff = rd64(image, 32);
    let phentsize = rd16(image, 54) as usize;
    let phnum = rd16(image, 56);

    if phentsize != PHDR_SIZE || phnum == 0 || phnum > MAX_PHDRS {
        return Err(ElfError::BadHeader);
    }
    let table_end = phoff
        .checked_add(phnum as u64 * PHDR_SIZE as u64)
        .ok_or(ElfError::Truncated)?;
    if table_end > image.len() as u64 {
        return Err(ElfError::Truncated);
    }

    let mut segments: Vec<Segment> = Vec::new();
    let mut total_pages = 0u64;
    let mut interpreter = None;
    let mut dynamic = Vec::new();

    for i in 0..phnum as usize {
        let o = phoff as usize + i * PHDR_SIZE;
        let p_type = rd32(image, o);
        let p_flags = rd32(image, o + 4);
        let p_offset = rd64(image, o + 8);
        let raw_vaddr = rd64(image, o + 16);
        let p_filesz = rd64(image, o + 32);
        let p_memsz = rd64(image, o + 40);

        if p_type == PT_DYNAMIC {
            let file_end = p_offset.checked_add(p_filesz).ok_or(ElfError::Truncated)?;
            if p_filesz % 16 != 0 || file_end > image.len() as u64 || dynamic.len() != 0 {
                return Err(ElfError::BadHeader);
            }
            dynamic.push((p_offset, p_filesz));
            continue;
        }

        if p_type == PT_INTERP {
            if interpreter.is_some() || p_filesz < 2 || p_filesz > 4096 {
                return Err(ElfError::BadHeader);
            }
            let file_end = p_offset.checked_add(p_filesz).ok_or(ElfError::Truncated)?;
            if file_end > image.len() as u64 {
                return Err(ElfError::Truncated);
            }
            let bytes = &image[p_offset as usize..file_end as usize];
            if bytes.last() != Some(&0) || bytes[..bytes.len() - 1].contains(&0) {
                return Err(ElfError::BadHeader);
            }
            let path =
                core::str::from_utf8(&bytes[..bytes.len() - 1]).map_err(|_| ElfError::BadHeader)?;
            if !path.starts_with('/') {
                return Err(ElfError::BadHeader);
            }
            interpreter = Some(String::from(path));
            continue;
        }
        if p_type != PT_LOAD || p_memsz == 0 {
            continue;
        }

        let p_vaddr = raw_vaddr
            .checked_add(load_base)
            .ok_or(ElfError::BadSegment)?;
        if p_filesz > p_memsz {
            return Err(ElfError::BadSegment);
        }
        let end = p_vaddr.checked_add(p_memsz).ok_or(ElfError::BadSegment)?;
        if (elf_type == ET_EXEC && p_vaddr < LOAD_MIN) || end > LOAD_MAX {
            return Err(ElfError::BadSegment);
        }
        let file_end = p_offset.checked_add(p_filesz).ok_or(ElfError::Truncated)?;
        if file_end > image.len() as u64 {
            return Err(ElfError::Truncated);
        }
        if p_flags & PF_W != 0 && p_flags & PF_X != 0 {
            return Err(ElfError::WritableExecutable);
        }
        if segments.len() == MAX_SEGMENTS {
            return Err(ElfError::TooManySegments);
        }

        total_pages += (align_up(end) - align_down(p_vaddr)) / PAGE_SIZE;
        if total_pages > MAX_PAGES {
            return Err(ElfError::TooLarge);
        }

        segments.push(Segment {
            vaddr: p_vaddr,
            offset: p_offset,
            filesz: p_filesz,
            memsz: p_memsz,
            flags: p_flags,
        });
    }

    if segments.is_empty() {
        return Err(ElfError::NoLoadable);
    }

    for i in 0..segments.len() {
        for j in (i + 1)..segments.len() {
            let a = &segments[i];
            let b = &segments[j];
            if a.vaddr < b.vaddr + b.memsz && b.vaddr < a.vaddr + a.memsz {
                return Err(ElfError::Overlap);
            }
        }
    }

    let entry_ok = segments
        .iter()
        .any(|s| s.flags & PF_X != 0 && entry >= s.vaddr && entry < s.vaddr + s.memsz);
    if !entry_ok {
        return Err(ElfError::BadEntry);
    }

    // AT_PHDR must be a user address. Find the loaded segment that holds the
    // program header table in the file and translate its file offset.
    let phdr_addr = segments
        .iter()
        .find(|s| phoff >= s.offset && table_end <= s.offset + s.filesz)
        .map(|s| s.vaddr + (phoff - s.offset))
        .unwrap_or(0);

    Ok(ParsedElf {
        entry,
        segments,
        phdr: phdr_addr,
        phnum: phnum as u64,
        interpreter,
        dynamic,
    })
}

fn apply_static_pie_relocations(
    image: &[u8],
    dynamic: &[(u64, u64)],
    load_base: u64,
    pages: &BTreeMap<u64, Page>,
) -> Result<(), ElfError> {
    for &(offset, size) in dynamic {
        let mut rela_addr = None;
        let mut rela_size = 0u64;
        let mut rela_entry = 24u64;
        let mut at = offset;
        while at + 16 <= offset + size {
            let tag = i64::from_le_bytes(image[at as usize..at as usize + 8].try_into().unwrap());
            let value = rd64(image, at as usize + 8);
            match tag {
                DT_NULL => break,
                DT_RELA => rela_addr = Some(value),
                DT_RELASZ => rela_size = value,
                DT_RELAENT => rela_entry = value,
                _ => {}
            }
            at += 16;
        }
        let Some(rela_addr) = rela_addr else {
            if rela_size != 0 {
                return Err(ElfError::Dynamic);
            }
            continue;
        };
        if rela_entry != 24 || rela_size % rela_entry != 0 || rela_size > 1024 * 1024 {
            return Err(ElfError::Dynamic);
        }
        let table = rela_addr.checked_add(load_base).ok_or(ElfError::Dynamic)?;
        for i in 0..rela_size / rela_entry {
            let entry = table.checked_add(i * rela_entry).ok_or(ElfError::Dynamic)?;
            let raw = read_loaded(pages, entry, 24)?;
            let target = u64::from_le_bytes(raw[0..8].try_into().unwrap())
                .checked_add(load_base)
                .ok_or(ElfError::Dynamic)?;
            let info = u64::from_le_bytes(raw[8..16].try_into().unwrap());
            let addend = i64::from_le_bytes(raw[16..24].try_into().unwrap());
            if info as u32 == 0 {
                continue;
            }
            if info as u32 != R_X86_64_RELATIVE || info >> 32 != 0 {
                return Err(ElfError::Dynamic);
            }
            let value = (load_base as i128)
                .checked_add(addend as i128)
                .ok_or(ElfError::Dynamic)?;
            if !(0..=u64::MAX as i128).contains(&value) {
                return Err(ElfError::Dynamic);
            }
            write_loaded(pages, target, &(value as u64).to_le_bytes())?;
        }
    }
    Ok(())
}

fn read_loaded(pages: &BTreeMap<u64, Page>, address: u64, len: usize) -> Result<Vec<u8>, ElfError> {
    let mut out = alloc::vec![0u8; len];
    let mut done = 0;
    while done < len {
        let va = address.checked_add(done as u64).ok_or(ElfError::Dynamic)?;
        let page_va = align_down(va);
        let page = pages.get(&page_va).ok_or(ElfError::Dynamic)?;
        let in_page = (va - page_va) as usize;
        let n = (len - done).min(PAGE_SIZE as usize - in_page);
        unsafe {
            core::ptr::copy_nonoverlapping(
                pmm::phys_to_virt(page.phys).add(in_page),
                out.as_mut_ptr().add(done),
                n,
            )
        };
        done += n;
    }
    Ok(out)
}

fn write_loaded(pages: &BTreeMap<u64, Page>, address: u64, bytes: &[u8]) -> Result<(), ElfError> {
    let mut done = 0;
    while done < bytes.len() {
        let va = address.checked_add(done as u64).ok_or(ElfError::Dynamic)?;
        let page_va = align_down(va);
        let page = pages.get(&page_va).ok_or(ElfError::Dynamic)?;
        if !page.writable || page.executable {
            return Err(ElfError::Dynamic);
        }
        let in_page = (va - page_va) as usize;
        let n = (bytes.len() - done).min(PAGE_SIZE as usize - in_page);
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr().add(done),
                pmm::phys_to_virt(page.phys).add(in_page),
                n,
            )
        };
        done += n;
    }
    Ok(())
}

fn populate(
    image: &[u8],
    segments: &[Segment],
    pages: &mut BTreeMap<u64, Page>,
) -> Result<(), ElfError> {
    for seg in segments {
        let writable = seg.flags & PF_W != 0;
        let executable = seg.flags & PF_X != 0;

        let mut va = align_down(seg.vaddr);
        let last = align_up(seg.vaddr + seg.memsz);
        while va < last {
            if let Some(page) = pages.get_mut(&va) {
                page.writable |= writable;
                page.executable |= executable;
            } else {
                let phys = pmm::alloc_frame_zeroed().ok_or(ElfError::NoMemory)?;
                pages.insert(
                    va,
                    Page {
                        phys,
                        writable,
                        executable,
                    },
                );
            }
            va += PAGE_SIZE;
        }

        let mut copied = 0u64;
        while copied < seg.filesz {
            let dst_va = seg.vaddr + copied;
            let page_va = align_down(dst_va);
            let in_page = dst_va - page_va;
            let n = (seg.filesz - copied).min(PAGE_SIZE - in_page);
            let Some(page) = pages.get(&page_va) else {
                return Err(ElfError::BadSegment);
            };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    image.as_ptr().add((seg.offset + copied) as usize),
                    pmm::phys_to_virt(page.phys).add(in_page as usize),
                    n as usize,
                );
            }
            copied += n;
        }
    }

    if pages.values().any(|p| p.writable && p.executable) {
        return Err(ElfError::WritableExecutable);
    }
    Ok(())
}

fn free_pages(pages: &BTreeMap<u64, Page>) {
    for page in pages.values() {
        pmm::free_frame(page.phys);
    }
}

pub fn load(image: &[u8], aspace: &AddressSpace) -> Result<u64, ElfError> {
    load_with_info(image, aspace).map(|info| info.entry)
}

pub fn load_with_info(image: &[u8], aspace: &AddressSpace) -> Result<LoadInfo, ElfError> {
    load_at(image, aspace, 0)
}

/// Loads an ELF image at `load_base`. ET_EXEC images use base zero, while
/// ET_DYN segment addresses and the entry point are relocated by this bias.
pub fn load_at(image: &[u8], aspace: &AddressSpace, load_base: u64) -> Result<LoadInfo, ElfError> {
    let parsed = parse(image, load_base)?;

    let mut pages: BTreeMap<u64, Page> = BTreeMap::new();
    if let Err(e) = populate(image, &parsed.segments, &mut pages) {
        free_pages(&pages);
        return Err(e);
    }

    if image
        .get(16..18)
        .is_some_and(|ty| u16::from_le_bytes([ty[0], ty[1]]) == ET_DYN)
        && parsed.interpreter.is_none()
    {
        if let Err(e) = apply_static_pie_relocations(image, &parsed.dynamic, load_base, &pages) {
            free_pages(&pages);
            return Err(e);
        }
    }

    for (&va, page) in pages.iter() {
        let flags = match (page.writable, page.executable) {
            (false, false) => vmm::USER_RO,
            (true, false) => vmm::USER_RW,
            (false, true) => vmm::USER_RX,

            (true, true) => vmm::USER_RO,
        };
        aspace.map(va, page.phys, flags);
    }

    let mut mappings: Vec<LoadRegion> = Vec::new();
    for (&va, page) in pages.iter() {
        let prot = if page.writable {
            crate::mm::PROT_READ | crate::mm::PROT_WRITE
        } else if page.executable {
            crate::mm::PROT_READ | crate::mm::PROT_EXEC
        } else {
            crate::mm::PROT_READ
        };
        if let Some(last) = mappings.last_mut() {
            if last.start + last.pages as u64 * PAGE_SIZE == va && last.prot == prot {
                last.pages += 1;
                continue;
            }
        }
        mappings.push(LoadRegion {
            start: va,
            pages: 1,
            prot,
        });
    }

    Ok(LoadInfo {
        entry: parsed.entry,
        load_base,
        phdr: parsed.phdr,
        phent: PHDR_SIZE as u64,
        phnum: parsed.phnum,
        interpreter: parsed.interpreter,
        mappings,
    })
}
