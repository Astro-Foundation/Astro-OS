#![allow(dead_code)]

//! Anonymous memory mappings (`mmap`, `munmap`, `mprotect`, `madvise`) and
//! the randomized per-process heap layout.
//!
//! Pages are allocated eagerly and zeroed. Mappings are private to the
//! process. File-backed mappings copy the file into the pages when they are
//! made; `MAP_SHARED` + `PROT_WRITE` ones are written back by `msync`,
//! `munmap` and process exit. W^X is enforced: a page
//! can be writable or executable, never both. All user pages are freed when
//! the process's address space is dropped, so only the bookkeeping here needs
//! cleaning up at exit.

use alloc::vec::Vec;

use crate::pmm::{self, PAGE_SIZE};
use crate::sync::IrqMutex;
use crate::{scheduler, vmm};

pub const PROT_READ: u64 = 1;
pub const PROT_WRITE: u64 = 2;
pub const PROT_EXEC: u64 = 4;

const MAP_SHARED: u64 = 0x01;
const MAP_PRIVATE: u64 = 0x02;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;

const MMAP_BASE: u64 = 0x0000_5000_0000_0000;
const MMAP_END: u64 = 0x0000_5800_0000_0000;
const BRK_REGION: u64 = 0x0000_6000_0000_0000;
pub const BRK_SIZE: u64 = 0x1000_0000;

/// Up to 4 GiB of random slide (in pages) for the heap and mmap bases.
const SLIDE_PAGES: u64 = 1 << 20;
const MAX_PAGES_PER_PROCESS: usize = 256 * 1024;
const MAX_REGIONS_PER_PROCESS: usize = 4096;
const MIN_FIXED_ADDRESS: u64 = 0x1_0000;

const EACCES: i64 = 13;
const ENOMEM: i64 = 12;
const EINVAL: i64 = 22;
const ENODEV: i64 = 19;
const EFAULT: i64 = 14;

#[derive(Clone, Copy)]
struct Region {
    pid: u64,
    start: u64,
    pages: usize,
    prot: u64,
    label: &'static str,
}

impl Region {
    fn end(&self) -> u64 {
        self.start + self.pages as u64 * PAGE_SIZE
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MappedRegion {
    pub start: u64,
    pub end: u64,
    pub prot: u64,
    pub label: &'static str,
}

pub fn register_image_region(pid: u64, start: u64, pages: usize, prot: u64, label: &'static str) {
    if pages != 0 {
        REGIONS.lock().push(Region { pid, start, pages, prot, label });
    }
}

pub fn mapped_regions(pid: u64) -> Vec<MappedRegion> {
    let regions = REGIONS.lock();
    let mut out: Vec<MappedRegion> = regions.iter().filter(|r| r.pid == pid)
        .map(|r| MappedRegion { start: r.start, end: r.end(), prot: r.prot, label: r.label })
        .collect();
    out.sort_by_key(|r| r.start);
    out
}

struct Layout {
    pid: u64,
    brk_base: u64,
    mmap_base: u64,
}

/// A shared, writable file mapping that must be written back.
struct FileMap {
    pid: u64,
    start: u64,
    pages: usize,
    /// The open file (a tmpfs inode stays valid even if it is unlinked).
    file: crate::vfs::FileRef,
    offset: u64,
}

static FILE_MAPS: IrqMutex<Vec<FileMap>> = IrqMutex::new(Vec::new());

static REGIONS: IrqMutex<Vec<Region>> = IrqMutex::new(Vec::new());
static LAYOUTS: IrqMutex<Vec<Layout>> = IrqMutex::new(Vec::new());

fn random_slide() -> u64 {
    let mut bytes = [0u8; 8];
    crate::syscall::fill_urandom(&mut bytes);
    (u64::from_le_bytes(bytes) % SLIDE_PAGES) * PAGE_SIZE
}

/// (brk base, mmap base) of a process, chosen at random on first use.
fn layout(pid: u64) -> (u64, u64) {
    {
        let layouts = LAYOUTS.lock();
        if let Some(entry) = layouts.iter().find(|l| l.pid == pid) {
            return (entry.brk_base, entry.mmap_base);
        }
    }
    // Draw the random numbers without holding the lock.
    let brk_base = BRK_REGION + random_slide();
    let mmap_base = MMAP_BASE + random_slide();
    let mut layouts = LAYOUTS.lock();
    if let Some(entry) = layouts.iter().find(|l| l.pid == pid) {
        return (entry.brk_base, entry.mmap_base);
    }
    layouts.push(Layout { pid, brk_base, mmap_base });
    (brk_base, mmap_base)
}

/// Start of this process's heap (`brk`). Randomized per process.
pub fn brk_base(pid: u64) -> u64 {
    layout(pid).0
}

/// `fork`: the child gets the same mmap regions and heap layout (its pages
/// were copied by the address-space clone).
pub fn fork_process(parent: u64, child: u64) {
    let copies: Vec<Region> = REGIONS
        .lock()
        .iter()
        .filter(|r| r.pid == parent)
        .map(|r| Region { pid: child, ..*r })
        .collect();
    REGIONS.lock().extend(copies);
    let (brk_base, mmap_base) = layout(parent);
    LAYOUTS.lock().push(Layout { pid: child, brk_base, mmap_base });
}

pub fn process_exit(pid: u64) {
    // Shared file mappings are written back while the address space is still
    // ours; if another process is killing this one, they cannot be read.
    if pid == scheduler::current_id() && vmm::current_cr3() != vmm::kernel_cr3() {
        sync_file_maps(pid, 0, vmm::USER_SPACE_END, true);
    }
    FILE_MAPS.lock().retain(|m| m.pid != pid);
    REGIONS.lock().retain(|r| r.pid != pid);
    LAYOUTS.lock().retain(|l| l.pid != pid);
}

fn flags_for(prot: u64) -> Result<u64, i64> {
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 {
        return Err(EINVAL);
    }
    if prot & PROT_WRITE != 0 && prot & PROT_EXEC != 0 {
        return Err(EACCES); // W^X
    }
    Ok(if prot == 0 {
        vmm::KERNEL_RO // present but not user-accessible: PROT_NONE
    } else if prot & PROT_WRITE != 0 {
        vmm::USER_RW
    } else if prot & PROT_EXEC != 0 {
        vmm::USER_RX
    } else {
        vmm::USER_RO
    })
}

fn page_count(len: u64) -> Option<usize> {
    let rounded = len.checked_add(PAGE_SIZE - 1)? & !(PAGE_SIZE - 1);
    let pages = (rounded / PAGE_SIZE) as usize;
    (pages != 0 && pages <= MAX_PAGES_PER_PROCESS).then_some(pages)
}

fn free_range(start: u64, pages: usize) {
    for i in 0..pages {
        if let Some(phys) = vmm::unmap_current_user_page_any(start + i as u64 * PAGE_SIZE) {
            pmm::free_frame(phys);
        }
    }
}

/// Splits any region of `pid` that straddles `address` into two.
fn split_at(regions: &mut Vec<Region>, pid: u64, address: u64) {
    if let Some(index) = regions
        .iter()
        .position(|r| r.pid == pid && r.start < address && address < r.end())
    {
        let region = regions[index];
        let head_pages = ((address - region.start) / PAGE_SIZE) as usize;
        regions[index].pages = head_pages;
        regions.push(Region {
            start: address,
            pages: region.pages - head_pages,
            ..region
        });
    }
}

fn find_gap(regions: &[Region], pid: u64, base: u64, bytes: u64) -> Option<u64> {
    let mut mine: Vec<&Region> = regions.iter().filter(|r| r.pid == pid).collect();
    mine.sort_by_key(|r| r.start);
    let mut candidate = base;
    for region in mine {
        if region.end() <= candidate {
            continue;
        }
        if candidate + bytes <= region.start {
            break;
        }
        candidate = region.end();
    }
    (candidate.checked_add(bytes)? <= MMAP_END).then_some(candidate)
}

pub fn mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, offset: u64) -> Result<u64, i64> {
    let page_flags = flags_for(prot)?;
    let pages = page_count(len).ok_or(if len == 0 { EINVAL } else { ENOMEM })?;
    if (flags & (MAP_PRIVATE | MAP_SHARED)).count_ones() != 1 {
        return Err(EINVAL);
    }
    let backing: Option<crate::vfs::FileRef> = if flags & MAP_ANONYMOUS != 0 {
        None
    } else {
        if offset & (PAGE_SIZE - 1) != 0 {
            return Err(EINVAL);
        }
        let (file, _readable, writable) = crate::syscall::mmap_file_info(fd & 0xFFFF_FFFF)?;
        if flags & MAP_SHARED != 0 && prot & PROT_WRITE != 0 && !writable {
            return Err(EACCES);
        }
        Some(file)
    };
    if vmm::current_cr3() == vmm::kernel_cr3() {
        return Err(ENOMEM);
    }
    let pid = scheduler::current_id();
    let bytes = pages as u64 * PAGE_SIZE;
    let (_, mmap_base) = layout(pid);

    let start = if flags & MAP_FIXED != 0 {
        let end = addr.checked_add(bytes).ok_or(EINVAL)?;
        if addr & (PAGE_SIZE - 1) != 0 || addr < MIN_FIXED_ADDRESS || end > vmm::USER_SPACE_END {
            return Err(EINVAL);
        }
        // MAP_FIXED replaces earlier mappings made by mmap, nothing else.
        munmap(addr, bytes)?;
        addr
    } else {
        let regions = REGIONS.lock();
        let total: usize = regions.iter().filter(|r| r.pid == pid).map(|r| r.pages).sum();
        let count = regions.iter().filter(|r| r.pid == pid).count();
        if total + pages > MAX_PAGES_PER_PROCESS || count >= MAX_REGIONS_PER_PROCESS {
            return Err(ENOMEM);
        }
        find_gap(&regions, pid, mmap_base, bytes).ok_or(ENOMEM)?
    };

    // Map without holding the lock: zeroing a large range takes a while.
    for i in 0..pages {
        let address = start + i as u64 * PAGE_SIZE;
        let phys = pmm::alloc_frame_zeroed();
        if let (Some(file), Some(frame)) = (&backing, phys) {
            // Fill the page with file data before it is mapped; bytes past the
            // end of the file stay zero.
            let page = unsafe { core::slice::from_raw_parts_mut(pmm::phys_to_virt(frame), PAGE_SIZE as usize) };
            let _ = file.read_at((offset + i as u64 * PAGE_SIZE) as usize, page);
        }
        let mapped = phys.is_some_and(|phys| {
            let ok = vmm::map_current_user_page_flags(address, phys, page_flags);
            if !ok {
                pmm::free_frame(phys);
            }
            ok
        });
        if !mapped {
            free_range(start, i);
            return Err(ENOMEM);
        }
    }
    let label = if backing.is_some() { "[file]" } else { "[anon]" };
    REGIONS.lock().push(Region { pid, start, pages, prot, label });
    if let Some(file) = backing {
        if flags & MAP_SHARED != 0 && prot & PROT_WRITE != 0 {
            FILE_MAPS.lock().push(FileMap { pid, start, pages, file, offset });
        }
    }
    Ok(start)
}

/// Writes the pages of `map` in [from, to) back to its file (never past the
/// file's current end).
fn write_back_pages(map: &FileMap, from: u64, to: u64) {
    let size = map.file.size().unwrap_or(0) as u64;
    let mut page = [0u8; PAGE_SIZE as usize];
    let mut address = from;
    while address < to {
        let file_offset = map.offset + (address - map.start);
        if file_offset < size {
            let count = (size - file_offset).min(PAGE_SIZE) as usize;
            if vmm::copy_from_user(&mut page[..count], address) {
                let _ = map.file.write_at(file_offset as usize, &page[..count]);
            }
        }
        address += PAGE_SIZE;
    }
}

/// Writes back shared file mappings of `pid` that overlap [addr, end). With
/// `remove`, the overlapped part is forgotten (the pages are being unmapped).
fn sync_file_maps(pid: u64, addr: u64, end: u64, remove: bool) {
    let mut work: Vec<FileMap> = Vec::new();
    {
        let mut maps = FILE_MAPS.lock();
        let mut keep: Vec<FileMap> = Vec::new();
        for map in maps.drain(..) {
            let map_end = map.start + map.pages as u64 * PAGE_SIZE;
            if map.pid != pid || map_end <= addr || map.start >= end {
                keep.push(map);
            } else {
                work.push(map);
            }
        }
        *maps = keep;
    }
    for map in work {
        let map_end = map.start + map.pages as u64 * PAGE_SIZE;
        let low = map.start.max(addr);
        let high = map_end.min(end);
        write_back_pages(&map, low, high);
        let mut back: Vec<FileMap> = Vec::new();
        if remove {
            if map.start < low {
                back.push(FileMap {
                    pid,
                    start: map.start,
                    pages: ((low - map.start) / PAGE_SIZE) as usize,
                    file: map.file.clone(),
                    offset: map.offset,
                });
            }
            if map_end > high {
                back.push(FileMap {
                    pid,
                    start: high,
                    pages: ((map_end - high) / PAGE_SIZE) as usize,
                    file: map.file.clone(),
                    offset: map.offset + (high - map.start),
                });
            }
        } else {
            back.push(map);
        }
        FILE_MAPS.lock().extend(back);
    }
}

/// msync(addr, len, flags): writes shared file mappings back to their files.
pub fn msync(addr: u64, len: u64, flags: u64) -> Result<u64, i64> {
    const MS_ASYNC: u64 = 1;
    const MS_SYNC: u64 = 4;
    if addr & (PAGE_SIZE - 1) != 0 || flags & !7 != 0 || (flags & MS_ASYNC != 0 && flags & MS_SYNC != 0) {
        return Err(EINVAL);
    }
    let rounded = len.checked_add(PAGE_SIZE - 1).ok_or(EINVAL)? & !(PAGE_SIZE - 1);
    let end = addr.checked_add(rounded).ok_or(EINVAL)?;
    sync_file_maps(scheduler::current_id(), addr, end, false);
    Ok(0)
}

pub fn munmap(addr: u64, len: u64) -> Result<u64, i64> {
    if addr & (PAGE_SIZE - 1) != 0 || len == 0 {
        return Err(EINVAL);
    }
    let end = addr
        .checked_add(len.checked_add(PAGE_SIZE - 1).ok_or(EINVAL)? & !(PAGE_SIZE - 1))
        .ok_or(EINVAL)?;
    if end > vmm::USER_SPACE_END {
        return Err(EINVAL);
    }
    let pid = scheduler::current_id();
    sync_file_maps(pid, addr, end, true);
    let mut doomed: Vec<Region> = Vec::new();
    {
        let mut regions = REGIONS.lock();
        split_at(&mut regions, pid, addr);
        split_at(&mut regions, pid, end);
        regions.retain(|r| {
            let inside = r.pid == pid && r.start >= addr && r.end() <= end;
            if inside {
                doomed.push(*r);
            }
            !inside
        });
    }
    for region in doomed {
        free_range(region.start, region.pages);
    }
    Ok(0)
}

pub fn mprotect(addr: u64, len: u64, prot: u64) -> Result<u64, i64> {
    if addr & (PAGE_SIZE - 1) != 0 {
        return Err(EINVAL);
    }
    let page_flags = flags_for(prot)?;
    if len == 0 {
        return Ok(0);
    }
    let end = addr
        .checked_add(len.checked_add(PAGE_SIZE - 1).ok_or(EINVAL)? & !(PAGE_SIZE - 1))
        .ok_or(EINVAL)?;
    if end > vmm::USER_SPACE_END {
        return Err(ENOMEM);
    }
    let pid = scheduler::current_id();
    let mut changed: Vec<Region> = Vec::new();
    {
        let mut regions = REGIONS.lock();
        // The whole range must be covered by this process's mappings.
        let mut covered = addr;
        let mut mine: Vec<Region> = regions.iter().filter(|r| r.pid == pid).copied().collect();
        mine.sort_by_key(|r| r.start);
        for r in &mine {
            if r.start <= covered && r.end() > covered {
                covered = r.end();
            }
        }
        if covered < end {
            // ELF PT_LOAD pages are owned by the process address space, not
            // by the mmap-region table. Dynamic linkers use mprotect on
            // PT_GNU_RELRO ranges, so accept a range only when every page is
            // actually mapped in the current user address space.
            drop(regions);
            let mut page = addr;
            while page < end {
                if !vmm::current_user_page_mapped(page) {
                    return Err(ENOMEM);
                }
                page += PAGE_SIZE;
            }
            page = addr;
            while page < end {
                if !vmm::protect_current_user_page(page, page_flags) {
                    return Err(ENOMEM);
                }
                page += PAGE_SIZE;
            }
            return Ok(0);
        }
        split_at(&mut regions, pid, addr);
        split_at(&mut regions, pid, end);
        for r in regions.iter_mut() {
            if r.pid == pid && r.start >= addr && r.end() <= end {
                r.prot = prot;
                changed.push(*r);
            }
        }
    }
    for region in changed {
        for i in 0..region.pages {
            vmm::protect_current_user_page(region.start + i as u64 * PAGE_SIZE, page_flags);
        }
    }
    Ok(0)
}

const MREMAP_MAYMOVE: u64 = 1;
const MREMAP_FIXED: u64 = 2;

/// Protection of the mapping that contains `addr` in `pid`, if any.
fn region_prot(pid: u64, addr: u64) -> Option<u64> {
    REGIONS
        .lock()
        .iter()
        .find(|r| r.pid == pid && r.start <= addr && addr < r.end())
        .map(|r| r.prot)
}

/// `mremap`: shrinks in place; grows by moving (needs MREMAP_MAYMOVE) to a
/// fresh mapping, copying the old contents and unmapping the old range.
pub fn mremap(old_addr: u64, old_len: u64, new_len: u64, flags: u64) -> Result<u64, i64> {
    if flags & MREMAP_FIXED != 0 || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0 {
        return Err(EINVAL);
    }
    if old_addr & (PAGE_SIZE - 1) != 0 || old_len == 0 || new_len == 0 {
        return Err(EINVAL);
    }
    let old_bytes = old_len.checked_add(PAGE_SIZE - 1).ok_or(EINVAL)? & !(PAGE_SIZE - 1);
    let new_bytes = new_len.checked_add(PAGE_SIZE - 1).ok_or(ENOMEM)? & !(PAGE_SIZE - 1);
    let pid = scheduler::current_id();
    let prot = region_prot(pid, old_addr).ok_or(EINVAL)?;

    if new_bytes == old_bytes {
        return Ok(old_addr);
    }
    if new_bytes < old_bytes {
        munmap(old_addr + new_bytes, old_bytes - new_bytes)?;
        return Ok(old_addr);
    }
    if flags & MREMAP_MAYMOVE == 0 {
        return Err(ENOMEM);
    }

    // Map writable first so the copy can use the user-copy helpers.
    let new_addr = mmap(0, new_bytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, u64::MAX, 0)?;
    let mut chunk = alloc::vec![0u8; PAGE_SIZE as usize];
    let mut offset = 0u64;
    while offset < old_bytes {
        if !vmm::copy_from_user(&mut chunk, old_addr + offset)
            || !vmm::copy_to_user(new_addr + offset, &chunk)
        {
            let _ = munmap(new_addr, new_bytes);
            return Err(EFAULT);
        }
        offset += PAGE_SIZE;
    }
    if prot != (PROT_READ | PROT_WRITE) {
        mprotect(new_addr, new_bytes, prot)?;
    }
    munmap(old_addr, old_bytes)?;
    Ok(new_addr)
}

/// Advice is accepted and ignored.
pub fn madvise(_addr: u64, _len: u64, _advice: u64) -> Result<u64, i64> {
    Ok(0)
}

/// Pages currently mapped through `mmap` by `pid`.
pub fn mapped_pages(pid: u64) -> usize {
    REGIONS.lock().iter().filter(|r| r.pid == pid).map(|r| r.pages).sum()
}

/// Checks the region bookkeeping (gap search and splitting) on synthetic data.
pub fn self_test() {
    let page = PAGE_SIZE;
    let a = MMAP_BASE;
    let b = MMAP_BASE + 8 * page;
    let mut regions = alloc::vec![
        Region { pid: 1, start: a, pages: 4, prot: PROT_READ, label: "[anon]" },
        Region { pid: 1, start: b, pages: 4, prot: PROT_READ | PROT_WRITE, label: "[anon]" },
        Region { pid: 2, start: a, pages: 100, prot: PROT_READ, label: "[anon]" },
    ];
    let fits_gap = find_gap(&regions, 1, MMAP_BASE, 4 * page) == Some(a + 4 * page);
    let skips_gap = find_gap(&regions, 1, MMAP_BASE, 5 * page) == Some(b + 4 * page);
    let other_pid = find_gap(&regions, 3, MMAP_BASE, page) == Some(MMAP_BASE);
    split_at(&mut regions, 1, a + 2 * page);
    let pieces: usize = regions.iter().filter(|r| r.pid == 1 && r.start < b).count();
    let sizes_ok = regions
        .iter()
        .filter(|r| r.pid == 1 && r.start < b)
        .all(|r| r.pages == 2 && r.prot == PROT_READ);
    let untouched = regions.iter().any(|r| r.pid == 2 && r.pages == 100);
    let flags_ok = flags_for(PROT_READ | PROT_WRITE | PROT_EXEC).is_err()
        && flags_for(PROT_READ) == Ok(vmm::USER_RO)
        && flags_for(PROT_READ | PROT_EXEC) == Ok(vmm::USER_RX)
        && flags_for(0) == Ok(vmm::KERNEL_RO);
    if fits_gap && skips_gap && other_pid && pieces == 2 && sizes_ok && untouched && flags_ok {
        crate::log_ok!("Mmap", "SelfTest", "Gap search, region splitting and W^X protection flags verified");
    } else {
        crate::log_fail!(
            "Mmap",
            "SelfTest",
            "gap={} {} {} split={} {} {} flags={}",
            fits_gap, skips_gap, other_pid, pieces, sizes_ok, untouched, flags_ok
        );
    }
}
