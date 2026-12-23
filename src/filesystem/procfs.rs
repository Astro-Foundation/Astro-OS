//! `/proc`: read-only, generated on every read.
//!
//! * `/proc/meminfo`, `/proc/cpuinfo`, `/proc/uptime`, `/proc/version`
//! * `/proc/<pid>/status`, `/proc/<pid>/comm` for every known process
//! * `/proc/self` is the calling process's own directory
//!
//! This code runs while the VFS mount table is locked, so it must never call
//! back into the VFS.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::arch::x86_64::{__cpuid, __cpuid_count};
use core::fmt::Write;

use crate::{heap, pit, pmm, process, scheduler};

const FILES: [&str; 7] = [
    "cpuinfo", "cputemp", "meminfo", "memory-modules", "mounts", "uptime", "version",
];
const PID_FILES: [&str; 5] = ["comm", "exe", "maps", "mounts", "status"];

pub enum Node {
    Dir,
    File(String),
    Symlink(String),
}

fn resolve_self(inner: &str) -> String {
    match inner.split_once('/') {
        Some(("self", rest)) => format!("{}/{}", scheduler::current_id(), rest),
        None if inner == "self" => scheduler::current_id().to_string(),
        _ => inner.to_string(),
    }
}

fn known_pid(pid: u64) -> bool {
    pid == scheduler::current_id() || process::list().iter().any(|p| p.pid == pid)
}

/// Looks up a path below `/proc`.
pub fn lookup(inner: &str) -> Option<Node> {
    let path = resolve_self(inner.trim_end_matches('/'));
    if path.is_empty() {
        return Some(Node::Dir);
    }
    match path.split_once('/') {
        None => match path.as_str() {
            "cpuinfo" => Some(Node::File(cpuinfo())),
            "meminfo" => Some(Node::File(meminfo())),
            "cputemp" => Some(Node::File(match crate::drivers::cputemp::read() {
                Some(c) => format!("{} C\n", c),
                None => String::from("unavailable\n"),
            })),
            "memory-modules" => Some(Node::File(crate::drivers::i801_smbus::report())),
            "mounts" => Some(Node::File(crate::vfs::proc_mounts())),
            "uptime" => Some(Node::File(uptime())),
            "version" => Some(Node::File(version())),
            other => {
                let pid = other.parse::<u64>().ok()?;
                known_pid(pid).then_some(Node::Dir)
            }
        },
        Some((pid, file)) => {
            let pid = pid.parse::<u64>().ok()?;
            if !known_pid(pid) {
                return None;
            }
            match file {
                "status" => Some(Node::File(status(pid))),
                "mounts" => Some(Node::File(crate::vfs::proc_mounts())),
                "comm" => Some(Node::File(format!("{}\n", process_name(pid)))),
                "exe" => process::executable_path(pid).map(Node::Symlink),
                "maps" => Some(Node::File(maps(pid))),
                _ => None,
            }
        }
    }
}

/// Directory listing: (name, is_dir).
pub fn list(inner: &str) -> Option<Vec<(String, bool)>> {
    let path = resolve_self(inner.trim_end_matches('/'));
    if path.is_empty() {
        let mut out: Vec<(String, bool)> = FILES.iter().map(|n| (n.to_string(), false)).collect();
        out.push((String::from("self"), true));
        let mut pids: Vec<u64> = process::list().iter().map(|p| p.pid).collect();
        let me = scheduler::current_id();
        if !pids.contains(&me) {
            pids.push(me);
        }
        pids.sort_unstable();
        out.extend(pids.into_iter().map(|pid| (pid.to_string(), true)));
        return Some(out);
    }
    let pid = path.parse::<u64>().ok()?;
    known_pid(pid).then(|| PID_FILES.iter().map(|n| (n.to_string(), false)).collect())
}

fn process_name(pid: u64) -> String {
    process::list()
        .into_iter()
        .find(|p| p.pid == pid)
        .map(|p| p.name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| String::from("?"))
}

fn kb(frames: usize) -> usize {
    frames * (pmm::PAGE_SIZE as usize / 1024)
}

fn meminfo() -> String {
    let total = kb(pmm::usable_frame_count());
    let free = kb(pmm::free_frame_count());
    let heap_total = heap::heap_size() / 1024;
    let heap_used = heap::allocated_bytes() / 1024;
    let mut out = String::new();
    let _ = writeln!(out, "MemTotal:       {:>8} kB", total);
    let _ = writeln!(out, "MemFree:        {:>8} kB", free);
    let _ = writeln!(out, "MemAvailable:   {:>8} kB", free);
    let _ = writeln!(out, "KernelHeap:     {:>8} kB", heap_total);
    let _ = writeln!(out, "KernelHeapUsed: {:>8} kB", heap_used);
    out
}

fn uptime() -> String {
    let ms = pit::uptime_ms();
    format!("{}.{:02} 0.00\n", ms / 1000, (ms % 1000) / 10)
}

fn version() -> String {
    format!("AstroOS version {} (astro)\n", env!("CARGO_PKG_VERSION"))
}

fn status(pid: u64) -> String {
    let state = match process::list().iter().find(|p| p.pid == pid).map(|p| p.exit_status) {
        Some(Some(_)) => "Z (zombie)",
        _ => "R (running)",
    };
    let mut out = String::new();
    let _ = writeln!(out, "Name:\t{}", process_name(pid));
    let _ = writeln!(out, "State:\t{}", state);
    let _ = writeln!(out, "Pid:\t{}", pid);
    let _ = writeln!(out, "PPid:\t{}", process::parent(pid));
    let _ = writeln!(out, "Threads:\t{}", scheduler::thread_count(pid));
    let _ = writeln!(out, "VmMmap:\t{} kB", kb(crate::mm::mapped_pages(pid)));
    if let Some(Some(code)) = process::list().iter().find(|p| p.pid == pid).map(|p| p.exit_status) {
        let _ = writeln!(out, "ExitCode:\t{}", code);
    }
    out
}

fn maps(pid: u64) -> String {
    let mut out = String::new();
    for region in crate::mm::mapped_regions(pid) {
        let mut permissions = [b'-'; 4];
        if region.prot & crate::mm::PROT_READ != 0 { permissions[0] = b'r'; }
        if region.prot & crate::mm::PROT_WRITE != 0 { permissions[1] = b'w'; }
        if region.prot & crate::mm::PROT_EXEC != 0 { permissions[2] = b'x'; }
        permissions[3] = b'p';
        let perms = core::str::from_utf8(&permissions).unwrap_or("----");
        let _ = writeln!(out, "{:016x}-{:016x} {} 00000000 00:00 0 {}",
            region.start, region.end, perms, region.label);
    }
    out
}

/// Dynamic procfs symlinks are resolved by the VFS without creating VFS locks.
pub fn readlink(inner: &str) -> Option<String> {
    let path = resolve_self(inner.trim_end_matches('/'));
    let (pid, leaf) = path.split_once('/')?;
    if leaf != "exe" { return None; }
    process::executable_path(pid.parse().ok()?)
}

fn cpuinfo() -> String {
    let leaf0 = __cpuid(0);
    let mut vendor = [0u8; 12];
    vendor[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
    vendor[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
    vendor[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());

    let mut brand = [0u8; 48];
    if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
        for (i, leaf) in (0x8000_0002u32..=0x8000_0004).enumerate() {
            let r = __cpuid(leaf);
            for (j, reg) in [r.eax, r.ebx, r.ecx, r.edx].iter().enumerate() {
                brand[i * 16 + j * 4..i * 16 + j * 4 + 4].copy_from_slice(&reg.to_le_bytes());
            }
        }
    }
    let brand = core::str::from_utf8(&brand).unwrap_or("").trim_matches(|c: char| c == '\0' || c == ' ');

    let leaf1 = __cpuid(1);
    let base_family = (leaf1.eax >> 8) & 0xF;
    let base_model = (leaf1.eax >> 4) & 0xF;
    let family = if base_family == 0xF { base_family + ((leaf1.eax >> 20) & 0xFF) } else { base_family };
    let model = if base_family == 0x6 || base_family == 0xF {
        base_model | (((leaf1.eax >> 16) & 0xF) << 4)
    } else {
        base_model
    };
    let leaf7 = if leaf0.eax >= 7 { __cpuid_count(7, 0) } else { __cpuid(0) };
    let have7 = leaf0.eax >= 7;
    let ext1_edx = if __cpuid(0x8000_0000).eax >= 0x8000_0001 { __cpuid(0x8000_0001).edx } else { 0 };

    let mut flags: Vec<&str> = Vec::new();
    let mut add = |present: bool, name: &'static str| {
        if present {
            flags.push(name);
        }
    };
    add(leaf1.edx & (1 << 0) != 0, "fpu");
    add(leaf1.edx & (1 << 4) != 0, "tsc");
    add(leaf1.edx & (1 << 6) != 0, "pae");
    add(leaf1.edx & (1 << 9) != 0, "apic");
    add(leaf1.edx & (1 << 23) != 0, "mmx");
    add(leaf1.edx & (1 << 25) != 0, "sse");
    add(leaf1.edx & (1 << 26) != 0, "sse2");
    add(leaf1.ecx & (1 << 0) != 0, "sse3");
    add(leaf1.ecx & (1 << 9) != 0, "ssse3");
    add(leaf1.ecx & (1 << 19) != 0, "sse4_1");
    add(leaf1.ecx & (1 << 20) != 0, "sse4_2");
    add(leaf1.ecx & (1 << 25) != 0, "aes");
    add(leaf1.ecx & (1 << 28) != 0, "avx");
    add(leaf1.ecx & (1 << 30) != 0, "rdrand");
    add(leaf1.ecx & (1 << 31) != 0, "hypervisor");
    add(ext1_edx & (1 << 20) != 0, "nx");
    add(ext1_edx & (1 << 29) != 0, "lm");
    add(have7 && leaf7.ebx & (1 << 5) != 0, "avx2");
    add(have7 && leaf7.ebx & (1 << 7) != 0, "smep");
    add(have7 && leaf7.ebx & (1 << 18) != 0, "rdseed");
    add(have7 && leaf7.ebx & (1 << 20) != 0, "smap");
    add(have7 && leaf7.ecx & (1 << 2) != 0, "umip");

    let mhz = crate::clock::frequency_hz() as f64 / 1_000_000.0;
    let mut out = String::new();
    let _ = writeln!(out, "processor\t: 0");
    let _ = writeln!(out, "vendor_id\t: {}", core::str::from_utf8(&vendor).unwrap_or("?"));
    let _ = writeln!(out, "cpu family\t: {}", family);
    let _ = writeln!(out, "model\t\t: {}", model);
    let _ = writeln!(out, "model name\t: {}", brand);
    let _ = writeln!(out, "stepping\t: {}", leaf1.eax & 0xF);
    if mhz > 0.0 {
        let _ = writeln!(out, "cpu MHz\t\t: {}.{:03}", mhz as u64, ((mhz - (mhz as u64) as f64) * 1000.0) as u64);
    }
    let _ = writeln!(out, "flags\t\t: {}", flags.join(" "));
    out
}

pub fn self_test() {
    let mut buffer = [0u8; 256];
    let meminfo_ok = crate::vfs::read_at("/proc/meminfo", 0, &mut buffer)
        .map(|n| buffer[..n].starts_with(b"MemTotal:"))
        .unwrap_or(false);
    let uptime_ok = crate::vfs::read_at("/proc/uptime", 0, &mut buffer)
        .map(|n| n > 3 && buffer[..n].contains(&b'.'))
        .unwrap_or(false);
    let listing_ok = crate::vfs::list("/proc")
        .map(|entries| entries.iter().any(|e| e.name == "self" && e.is_dir))
        .unwrap_or(false);
    let self_ok = crate::vfs::read_at("/proc/self/status", 0, &mut buffer)
        .map(|n| buffer[..n].starts_with(b"Name:"))
        .unwrap_or(false);
    // /proc/mounts is built from the mount table while the VFS already holds it, so
    // reading it through every VFS entry point guards against a self-deadlock (a
    // regression here hangs the boot right at this line).
    let mut mounts_buffer = [0u8; 1024];
    let mounts_ok = crate::vfs::read_at("/proc/mounts", 0, &mut mounts_buffer)
        .map(|n| {
            let text = &mounts_buffer[..n];
            text.starts_with(b"rootfs / rootfs ")
                && text.windows(12).any(|w| w == b" /proc proc ")
        })
        .unwrap_or(false)
        && crate::vfs::stat("/proc/mounts")
            .map(|s| !s.is_dir && s.size > 0)
            .unwrap_or(false)
        && crate::vfs::file_size("/proc/mounts").map(|n| n > 0).unwrap_or(false)
        && crate::vfs::read_at("/proc/self/mounts", 0, &mut mounts_buffer)
            .map(|n| n > 0)
            .unwrap_or(false);
    if meminfo_ok && uptime_ok && listing_ok && self_ok && mounts_ok {
        crate::log_ok!(
            "Procfs",
            "SelfTest",
            "/proc/meminfo, uptime, mounts, self/status and directory listing verified"
        );
    } else {
        crate::log_fail!(
            "Procfs",
            "SelfTest",
            "meminfo={} uptime={} listing={} self={} mounts={}",
            meminfo_ok, uptime_ok, listing_ok, self_ok, mounts_ok
        );
    }
}