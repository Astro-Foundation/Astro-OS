#![allow(dead_code)]

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::block::{BlockDevice, PartitionDevice};
use crate::fat32::{DirEntry, Fat32};
use crate::sync::IrqMutex;
use crate::{log_busy, log_ok};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    NotFound,
    NotDirectory,
    IsDirectory,
    Io,
    InvalidPath,
    TooLarge,
    ReadOnly,
    NoSpace,
    InvalidName,
    AlreadyExists,
    DirectoryNotEmpty,
    /// The filesystem cannot do this (for example a hard link on FAT32).
    NotSupported,
    /// The two paths are on different mounts.
    CrossDevice,
}

enum Filesystem {
    Initramfs,
    Fat32(Fat32),
    Tmpfs(Arc<crate::tmpfs::Tmpfs>),
    Devfs,
    Procfs,
    Sysfs,
}

/// Device nodes exposed by devfs. The syscall layer maps opens of these
/// paths to dedicated descriptor kinds; the VFS side serves stat/list and
/// simple reads and writes.
const DEV_NODES: [&str; 11] = [
    "console", "full", "kmsg", "null", "random", "stderr", "stdin", "stdout", "tty", "urandom", "zero",
];

#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub is_dir: bool,
    pub size: usize,
}
struct Mount {
    prefix: String,
    fs: Filesystem,
    source_device: Option<String>,
}
static MOUNTS: IrqMutex<Vec<Mount>> = IrqMutex::new(Vec::new());
static SYMLINKS: IrqMutex<Vec<(String, String)>> = IrqMutex::new(Vec::new());
/// Text of `/proc/mounts`, rebuilt whenever the mount table changes. procfs is
/// read while `MOUNTS` is already held (stat, read_at, ...), so building the text
/// from `MOUNTS` on demand would lock it twice and hang the machine with
/// interrupts off.
static MOUNTS_TEXT: IrqMutex<String> = IrqMutex::new(String::new());
const MAX_READ_ALL: usize = 16 * 1024 * 1024;

fn normalize(path: &str) -> Result<String, FsError> {
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(FsError::InvalidPath);
                }
            }
            _ => parts.push(p),
        }
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    Ok(out)
}

/// Finds the first symbolic link on the way to `resolved`: (link path, target).
/// Links on tmpfs are inodes; links elsewhere live in a global table.
fn find_link(resolved: &str) -> Option<(String, String)> {
    {
        let links = SYMLINKS.lock();
        let hit = links.iter().find(|(link, _)| {
            resolved == link.as_str() || resolved.strip_prefix(link.as_str()).is_some_and(|rest| rest.starts_with('/'))
        });
        if let Some((link, target)) = hit {
            return Some((link.clone(), target.clone()));
        }
    }
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, resolved)?;
    match &mount.fs {
        Filesystem::Tmpfs(fs) => {
            let (count, target) = fs.first_symlink(inner)?;
            let joined = inner.split('/').filter(|p| !p.is_empty()).take(count).collect::<Vec<_>>().join("/");
            let link = if mount.prefix == "/" { alloc::format!("/{}", joined) }
                else { alloc::format!("{}/{}", mount.prefix, joined) };
            Some((link, target))
        }
        Filesystem::Procfs => crate::procfs::readlink(inner).map(|target| (String::from(resolved), target)),
        _ => None,
    }
}

pub fn resolve_path(path: &str, cwd: &str) -> Result<String, FsError> {
    let mut resolved = normalize_path(path, cwd)?;
    for _ in 0..16 {
        let Some((link, target)) = find_link(&resolved) else { return Ok(resolved); };
        let suffix = resolved.strip_prefix(link.as_str()).unwrap_or("").to_string();
        let base = if target.starts_with('/') {
            target
        } else {
            let parent = link.rsplit_once('/').map(|x| x.0).unwrap_or("/");
            alloc::format!("{}/{}", parent, target)
        };
        resolved = normalize(&alloc::format!("{}{}", base, suffix))?;
    }
    Err(FsError::InvalidPath)
}

/// Like `resolve_path`, but a symbolic link in the final component is kept
/// (what `lstat`, `readlink` and `unlink` need).
pub fn resolve_path_lstat(path: &str, cwd: &str) -> Result<String, FsError> {
    let normalized = normalize_path(path, cwd)?;
    let Some((parent, name)) = normalized.rsplit_once('/') else { return Ok(normalized); };
    if name.is_empty() {
        return Ok(normalized);
    }
    let parent = resolve_path(if parent.is_empty() { "/" } else { parent }, "/")?;
    Ok(if parent == "/" { alloc::format!("/{}", name) } else { alloc::format!("{}/{}", parent, name) })
}

/// Normalizes an absolute or cwd-relative path without following symlinks.
pub fn resolve_path_nofollow(path: &str, cwd: &str) -> Result<String, FsError> {
    normalize_path(path, cwd)
}

fn normalize_path(path: &str, cwd: &str) -> Result<String, FsError> {
    if path.starts_with('/') {
        normalize(path)
    } else if cwd.starts_with('/') {
        normalize(&alloc::format!("{}/{}", cwd.trim_end_matches('/'), path))
    } else {
        Err(FsError::InvalidPath)
    }
}

pub fn create_symlink(target: &str, link_path: &str) -> Result<(), FsError> {
    if target.is_empty() || target.len() > 1024 || target.contains('\0') { return Err(FsError::InvalidPath); }
    let link_path = normalize(link_path)?;
    {
        let mounts = MOUNTS.lock();
        if let Some((mount, inner)) = route(&mounts, &link_path) {
            if let Filesystem::Tmpfs(fs) = &mount.fs {
                return fs.symlink(target, inner).map_err(map_tmp_error);
            }
        }
    }
    if stat(&link_path).is_ok() || SYMLINKS.lock().iter().any(|(p, _)| p == &link_path) { return Err(FsError::AlreadyExists); }
    let parent = link_path.rsplit_once('/').map(|v| if v.0.is_empty() { "/" } else { v.0 }).unwrap_or("/");
    if !stat(parent)?.is_dir { return Err(FsError::NotDirectory); }
    SYMLINKS.lock().push((link_path, String::from(target)));
    Ok(())
}

/// Removes the symbolic link at `path` (the link itself, not its target).
pub fn remove_symlink(path: &str) -> Result<(), FsError> {
    let path = normalize(path)?;
    {
        let mounts = MOUNTS.lock();
        if let Some((mount, inner)) = route(&mounts, &path) {
            if let Filesystem::Tmpfs(fs) = &mount.fs {
                if fs.readlink(inner).is_ok() {
                    return fs.remove(inner).map_err(map_tmp_error);
                }
            }
        }
    }
    let mut links = SYMLINKS.lock();
    match links.iter().position(|(link, _)| link == &path) {
        Some(index) => {
            links.remove(index);
            Ok(())
        }
        None => Err(FsError::NotFound),
    }
}

/// Moves the symbolic link `old` to `new`, replacing a link already at `new`.
pub fn rename_symlink(old: &str, new: &str) -> Result<(), FsError> {
    let old = normalize(old)?;
    let new = normalize(new)?;
    let parent = new.rsplit_once('/').map(|v| if v.0.is_empty() { "/" } else { v.0 }).unwrap_or("/");
    if !stat(parent)?.is_dir { return Err(FsError::NotDirectory); }
    let mut links = SYMLINKS.lock();
    let Some(index) = links.iter().position(|(link, _)| link == &old) else { return Err(FsError::NotFound); };
    let (_, target) = links.remove(index);
    links.retain(|(link, _)| link != &new);
    links.push((new, target));
    Ok(())
}

pub fn readlink(path: &str) -> Result<String, FsError> {
    let path = normalize(path)?;
    {
        let mounts = MOUNTS.lock();
        if let Some((mount, inner)) = route(&mounts, &path) {
            match &mount.fs {
                Filesystem::Tmpfs(fs) => return fs.readlink(inner).map_err(map_tmp_error),
                Filesystem::Procfs => return crate::procfs::readlink(inner).ok_or(FsError::NotFound),
                _ => {}
            }
        }
    }
    SYMLINKS.lock().iter().find(|(link, _)| link == &path).map(|(_, target)| target.clone()).ok_or(FsError::NotFound)
}

fn route<'m, 'p>(mounts: &'m [Mount], path: &'p str) -> Option<(&'m Mount, &'p str)> {
    mounts
        .iter()
        .filter_map(|m| {
            if m.prefix == "/" {
                Some((m, path.trim_start_matches('/')))
            } else if path == m.prefix {
                Some((m, ""))
            } else if path
                .strip_prefix(&m.prefix)
                .is_some_and(|tail| tail.starts_with('/'))
            {
                Some((
                    m,
                    path.strip_prefix(&m.prefix)
                        .unwrap()
                        .trim_start_matches('/'),
                ))
            } else {
                None
            }
        })
        .max_by_key(|(m, _)| m.prefix.len())
}

pub fn init() {
    let mut mounts = MOUNTS.lock();
    mounts.clear();
    mounts.push(Mount {
        prefix: String::from("/"),
        fs: Filesystem::Initramfs,
        source_device: None,
    });
    for (prefix, fs) in [
        ("/dev", Filesystem::Devfs),
        ("/proc", Filesystem::Procfs),
        ("/sys", Filesystem::Sysfs),
        ("/tmp", Filesystem::Tmpfs(Arc::new(crate::tmpfs::Tmpfs::new()))),
    ] {
        mounts.push(Mount {
            prefix: String::from(prefix),
            fs,
            source_device: None,
        });
    }
    publish_mounts_text(&mounts);
}

/// Mounts the first FAT32 volume found on any block device at `/disk`
/// (whole-disk first, then partitions). The kernel crash report is written
/// there, so this is what makes saved crash dumps possible.
pub fn automount_disks() {
    if MOUNTS.lock().iter().any(|mount| mount.prefix == "/disk") {
        return;
    }
    for entry in crate::block::devices() {
        let device = entry.device;
        let mounted = if crate::fs_probe::detect(device) == crate::fs_probe::FsType::Fat32 {
            mount_fat32_device("/disk", entry.name, device).is_ok()
        } else if let Ok(partitions) = crate::partition::scan(device) {
            partitions.iter().any(|part| {
                mount_fat32_partition_device(
                    "/disk",
                    entry.name,
                    device,
                    part.start_lba,
                    part.sectors,
                )
                .is_ok()
            })
        } else {
            false
        };
        if mounted {
            log_ok!("VFS", "Automount", "{} mounted at /disk (FAT32)", entry.name);
            if let Ok(size) = file_size("/disk/crashlog.txt") {
                log_busy!(
                    "Crash",
                    "Report",
                    "Previous crash report found: /disk/crashlog.txt ({} bytes)",
                    size
                );
            }
            return;
        }
    }
    log_ok!("VFS", "Automount", "No FAT32 volume found; /disk not mounted");
}

fn mount_virtual(prefix: &str, fs: Filesystem) -> Result<(), FsError> {
    if !prefix.starts_with('/') {
        return Err(FsError::InvalidPath);
    }
    let prefix = normalize(prefix)?;
    if prefix == "/" {
        return Err(FsError::InvalidPath);
    }
    let mut mounts = MOUNTS.lock();
    if mounts.iter().any(|mount| mount.prefix == prefix) {
        return Err(FsError::AlreadyExists);
    }
    mounts.push(Mount {
        prefix,
        fs,
        source_device: None,
    });
    publish_mounts_text(&mounts);
    Ok(())
}

pub fn mount_tmpfs(prefix: &str) -> Result<(), FsError> {
    mount_virtual(prefix, Filesystem::Tmpfs(Arc::new(crate::tmpfs::Tmpfs::new())))
}

pub fn mount_devfs(prefix: &str) -> Result<(), FsError> {
    mount_virtual(prefix, Filesystem::Devfs)
}

fn map_tmp_error(error: crate::tmpfs::TmpError) -> FsError {
    use crate::tmpfs::TmpError as T;
    match error {
        T::NotFound => FsError::NotFound,
        T::NotDirectory => FsError::NotDirectory,
        T::IsDirectory => FsError::IsDirectory,
        T::AlreadyExists => FsError::AlreadyExists,
        T::NotEmpty => FsError::DirectoryNotEmpty,
        T::InvalidName => FsError::InvalidName,
        T::NoSpace => FsError::NoSpace,
    }
}

fn dev_node(inner: &str) -> Result<&'static str, FsError> {
    if inner.is_empty() {
        return Err(FsError::IsDirectory);
    }
    DEV_NODES
        .iter()
        .copied()
        .find(|node| *node == inner)
        .ok_or(FsError::NotFound)
}

/// Metadata for any path: files, directories, mount points and the
/// intermediate directories leading to them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
}

pub use crate::tmpfs::Stamp;

/// Inode metadata as reported by `stat`. Times are nanoseconds since the epoch.
#[derive(Clone, Copy, Debug)]
pub struct Meta {
    pub dev: u64,
    pub ino: u64,
    pub kind: FileKind,
    pub size: usize,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub atime_ns: u64,
    pub mtime_ns: u64,
    pub ctime_ns: u64,
}

/// Real inode metadata for paths on tmpfs and for symbolic links kept in the
/// global table. Other filesystems keep no such data: `Ok(None)` tells the
/// caller to synthesize it. A final symbolic link is reported as a link.
pub fn inode_meta(path: &str) -> Result<Option<Meta>, FsError> {
    let path = normalize(path)?;
    {
        let mounts = MOUNTS.lock();
        if let Some((mount, inner)) = route(&mounts, &path) {
            if matches!(&mount.fs, Filesystem::Procfs) {
                if let Some(target) = crate::procfs::readlink(inner) {
                    let mut ino: u64 = 0xcbf2_9ce4_8422_2325;
                    for byte in path.bytes() { ino = (ino ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3); }
                    let dev = mounts.iter().position(|m| core::ptr::eq(m, mount)).map_or(1, |i| i as u64 + 1);
                    return Ok(Some(Meta { dev, ino: ino | 1, kind: FileKind::Symlink,
                        size: target.len(), mode: 0o777, uid: 0, gid: 0, nlink: 1,
                        atime_ns: 0, mtime_ns: 0, ctime_ns: 0 }));
                }
            }
            if let Filesystem::Tmpfs(fs) = &mount.fs {
                let dev = mounts.iter().position(|m| core::ptr::eq(m, mount)).map_or(1, |i| i as u64 + 1);
                let meta = fs.meta(inner).map_err(map_tmp_error)?;
                return Ok(Some(Meta {
                    dev,
                    ino: meta.ino,
                    kind: match meta.kind {
                        crate::tmpfs::Kind::File => FileKind::File,
                        crate::tmpfs::Kind::Dir => FileKind::Dir,
                        crate::tmpfs::Kind::Symlink => FileKind::Symlink,
                    },
                    size: meta.size,
                    mode: meta.mode,
                    uid: meta.uid,
                    gid: meta.gid,
                    nlink: meta.nlink,
                    atime_ns: meta.atime_ns,
                    mtime_ns: meta.mtime_ns,
                    ctime_ns: meta.ctime_ns,
                }));
            }
        }
    }
    let target = SYMLINKS.lock().iter().find(|(link, _)| link == &path).map(|(_, t)| t.len());
    if let Some(size) = target {
        let mut ino: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in path.bytes() {
            ino = (ino ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
        return Ok(Some(Meta {
            dev: 1, ino: ino | 1, kind: FileKind::Symlink, size, mode: 0o777,
            uid: 0, gid: 0, nlink: 1, atime_ns: 0, mtime_ns: 0, ctime_ns: 0,
        }));
    }
    Ok(None)
}

/// Sets permission bits. Filesystems that keep none (FAT32, initramfs, ...)
/// accept the call and change nothing, as long as the path exists.
pub fn chmod(path: &str, mode: u32) -> Result<(), FsError> {
    let path = normalize(path)?;
    {
        let mounts = MOUNTS.lock();
        if let Some((mount, inner)) = route(&mounts, &path) {
            if let Filesystem::Tmpfs(fs) = &mount.fs {
                return fs.chmod(inner, mode).map_err(map_tmp_error);
            }
        }
    }
    stat(&path).map(|_| ())
}

/// Sets owner and/or group (`None` = leave alone). Same rules as `chmod`.
pub fn chown(path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<(), FsError> {
    let path = normalize(path)?;
    {
        let mounts = MOUNTS.lock();
        if let Some((mount, inner)) = route(&mounts, &path) {
            if let Filesystem::Tmpfs(fs) = &mount.fs {
                return fs.chown(inner, uid, gid).map_err(map_tmp_error);
            }
        }
    }
    stat(&path).map(|_| ())
}

/// Sets access and modification times. Same rules as `chmod`.
pub fn set_times(path: &str, atime: Stamp, mtime: Stamp) -> Result<(), FsError> {
    let path = normalize(path)?;
    {
        let mounts = MOUNTS.lock();
        if let Some((mount, inner)) = route(&mounts, &path) {
            if let Filesystem::Tmpfs(fs) = &mount.fs {
                return fs.set_times(inner, atime, mtime).map_err(map_tmp_error);
            }
        }
    }
    stat(&path).map(|_| ())
}

/// Hard link. Only tmpfs has inodes; FAT32 reports `NotSupported`, read-only
/// filesystems `ReadOnly`, and two different mounts `CrossDevice`.
pub fn link(old: &str, new: &str) -> Result<(), FsError> {
    let old = normalize(old)?;
    let new = normalize(new)?;
    stat(&old)?;
    if stat(&new).is_ok() {
        return Err(FsError::AlreadyExists);
    }
    let mounts = MOUNTS.lock();
    let (old_mount, old_inner) = route(&mounts, &old).ok_or(FsError::NotFound)?;
    let (new_mount, new_inner) = route(&mounts, &new).ok_or(FsError::NotFound)?;
    if !core::ptr::eq(old_mount, new_mount) {
        return Err(FsError::CrossDevice);
    }
    match &old_mount.fs {
        Filesystem::Tmpfs(fs) => fs.link(old_inner, new_inner).map_err(map_tmp_error),
        Filesystem::Fat32(_) => Err(FsError::NotSupported),
        Filesystem::Initramfs | Filesystem::Devfs | Filesystem::Procfs | Filesystem::Sysfs => Err(FsError::ReadOnly),
    }
}

/// Renames within one tmpfs (files, links and directories alike). Other
/// filesystems return `NotSupported` and different mounts `CrossDevice`, so
/// the caller can fall back to copying.
pub fn rename(old: &str, new: &str) -> Result<(), FsError> {
    let old = normalize(old)?;
    let new = normalize(new)?;
    let mounts = MOUNTS.lock();
    let (old_mount, old_inner) = route(&mounts, &old).ok_or(FsError::NotFound)?;
    let (new_mount, new_inner) = route(&mounts, &new).ok_or(FsError::NotFound)?;
    if !core::ptr::eq(old_mount, new_mount) {
        return Err(FsError::CrossDevice);
    }
    match &old_mount.fs {
        Filesystem::Tmpfs(fs) => fs.rename(old_inner, new_inner).map_err(map_tmp_error),
        _ => Err(FsError::NotSupported),
    }
}

fn meta_from_tmp(dev: u64, meta: crate::tmpfs::Meta) -> Meta {
    Meta {
        dev,
        ino: meta.ino,
        kind: match meta.kind {
            crate::tmpfs::Kind::File => FileKind::File,
            crate::tmpfs::Kind::Dir => FileKind::Dir,
            crate::tmpfs::Kind::Symlink => FileKind::Symlink,
        },
        size: meta.size,
        mode: meta.mode,
        uid: meta.uid,
        gid: meta.gid,
        nlink: meta.nlink,
        atime_ns: meta.atime_ns,
        mtime_ns: meta.mtime_ns,
        ctime_ns: meta.ctime_ns,
    }
}

/// An open tmpfs inode. It stays valid when the file is renamed, moved to
/// another directory or unlinked: the inode (and its data) lives until the
/// last handle is dropped. Cloning a handle (dup, fork) counts as another open.
pub struct Handle {
    fs: Arc<crate::tmpfs::Tmpfs>,
    ino: u64,
    prefix: String,
    dev: u64,
}

impl Clone for Handle {
    fn clone(&self) -> Self {
        self.fs.retain(self.ino);
        Handle { fs: self.fs.clone(), ino: self.ino, prefix: self.prefix.clone(), dev: self.dev }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.fs.release(self.ino);
    }
}

impl Handle {
    /// Where the inode is now (None once it has been unlinked).
    pub fn current_path(&self) -> Option<String> {
        let inner = self.fs.path_of(self.ino)?;
        Some(if self.prefix == "/" {
            if inner.is_empty() { String::from("/") } else { inner }
        } else {
            alloc::format!("{}{}", self.prefix, inner)
        })
    }
}

/// Opens the tmpfs inode at `path` (already resolved), if it is on tmpfs.
pub fn open_handle(path: &str) -> Option<Handle> {
    let path = normalize(path).ok()?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path)?;
    let Filesystem::Tmpfs(fs) = &mount.fs else { return None; };
    let dev = mounts.iter().position(|m| core::ptr::eq(m, mount)).map_or(1, |i| i as u64 + 1);
    let ino = fs.open_path(inner)?;
    Some(Handle { fs: fs.clone(), ino, prefix: mount.prefix.clone(), dev })
}

/// What an open descriptor refers to: a tmpfs inode, or (everywhere else) a path.
#[derive(Clone)]
pub enum FileRef {
    Path(String),
    Inode(Handle),
}

impl FileRef {
    pub fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<usize, FsError> {
        match self {
            FileRef::Path(path) => read_at(path, offset, out),
            FileRef::Inode(h) => h.fs.read_ino(h.ino, offset, out).map_err(map_tmp_error),
        }
    }

    pub fn write_at(&self, offset: usize, data: &[u8]) -> Result<usize, FsError> {
        match self {
            FileRef::Path(path) => write_at(path, offset, data),
            FileRef::Inode(h) => h.fs.write_ino(h.ino, offset, data).map_err(map_tmp_error),
        }
    }

    pub fn size(&self) -> Result<usize, FsError> {
        match self {
            FileRef::Path(path) => file_size(path),
            FileRef::Inode(h) => h.fs.size_ino(h.ino).map_err(map_tmp_error),
        }
    }

    pub fn truncate(&self) -> Result<(), FsError> {
        match self {
            FileRef::Path(path) => truncate(path),
            FileRef::Inode(h) => h.fs.truncate_ino(h.ino).map_err(map_tmp_error),
        }
    }

    pub fn list(&self) -> Result<Vec<DirEntry>, FsError> {
        match self {
            FileRef::Path(path) => list(path),
            FileRef::Inode(h) => h
                .fs
                .list_ino(h.ino)
                .map(|entries| {
                    entries
                        .into_iter()
                        .map(|(name, is_dir, size)| DirEntry { name, is_dir, size: size as u32 })
                        .collect()
                })
                .map_err(map_tmp_error),
        }
    }

    /// Inode metadata; `Ok(None)` on filesystems that keep none.
    pub fn meta(&self) -> Result<Option<Meta>, FsError> {
        match self {
            FileRef::Path(path) => inode_meta(path),
            FileRef::Inode(h) => h
                .fs
                .meta_ino(h.ino)
                .map(|m| Some(meta_from_tmp(h.dev, m)))
                .map_err(map_tmp_error),
        }
    }

    pub fn chmod(&self, mode: u32) -> Result<(), FsError> {
        match self {
            FileRef::Path(path) => chmod(path, mode),
            FileRef::Inode(h) => h.fs.chmod_ino(h.ino, mode).map_err(map_tmp_error),
        }
    }

    pub fn chown(&self, uid: Option<u32>, gid: Option<u32>) -> Result<(), FsError> {
        match self {
            FileRef::Path(path) => chown(path, uid, gid),
            FileRef::Inode(h) => h.fs.chown_ino(h.ino, uid, gid).map_err(map_tmp_error),
        }
    }

    pub fn set_times(&self, atime: Stamp, mtime: Stamp) -> Result<(), FsError> {
        match self {
            FileRef::Path(path) => set_times(path, atime, mtime),
            FileRef::Inode(h) => h.fs.set_times_ino(h.ino, atime, mtime).map_err(map_tmp_error),
        }
    }

    /// Current path, if the file still has one.
    pub fn path(&self) -> Option<String> {
        match self {
            FileRef::Path(path) => Some(path.clone()),
            FileRef::Inode(h) => h.current_path(),
        }
    }
}

pub fn stat(path: &str) -> Result<Stat, FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let direct = match route(&mounts, &path) {
        Some((mount, inner)) => match &mount.fs {
            _ if inner.is_empty() => Ok(Stat { is_dir: true, size: 0 }),
            Filesystem::Initramfs => {
                if let Some(data) = crate::initramfs::find(inner) {
                    Ok(Stat { is_dir: false, size: data.len() })
                } else {
                    let prefix = alloc::format!("{}/", inner.trim_end_matches('/'));
                    if crate::initramfs::entries()
                        .any(|entry| entry.name.starts_with(&prefix))
                    {
                        Ok(Stat { is_dir: true, size: 0 })
                    } else {
                        Err(FsError::NotFound)
                    }
                }
            }
            Filesystem::Fat32(fs) => fs
                .stat(inner)
                .map(|entry| Stat {
                    is_dir: entry.is_dir,
                    size: if entry.is_dir { 0 } else { entry.size as usize },
                })
                .map_err(map_fat_error),
            Filesystem::Tmpfs(fs) => fs
                .stat(inner)
                .map(|(is_dir, size)| Stat { is_dir, size })
                .map_err(map_tmp_error),
            Filesystem::Devfs => dev_node(inner).map(|node| Stat { is_dir: false, size: dev_size(node) }),
            Filesystem::Procfs => match crate::procfs::lookup(inner) {
                Some(crate::procfs::Node::Dir) => Ok(Stat { is_dir: true, size: 0 }),
                Some(crate::procfs::Node::File(text)) => Ok(Stat { is_dir: false, size: text.len() }),
                Some(crate::procfs::Node::Symlink(target)) => Ok(Stat { is_dir: false, size: target.len() }),
                None => Err(FsError::NotFound),
            },
            Filesystem::Sysfs => match crate::sysfs::lookup(inner) { Some(crate::sysfs::Node::Dir)=>Ok(Stat{is_dir:true,size:0}),Some(crate::sysfs::Node::File(text))=>Ok(Stat{is_dir:false,size:text.len()}),None=>Err(FsError::NotFound) },
        },
        None => Err(FsError::NotFound),
    };
    match direct {
        Err(FsError::NotFound) => {
            // A directory that only exists because a mount lives below it.
            let below = alloc::format!("{}/", path.trim_end_matches('/'));
            if mounts.iter().any(|mount| mount.prefix.starts_with(&below)) {
                Ok(Stat { is_dir: true, size: 0 })
            } else {
                Err(FsError::NotFound)
            }
        }
        other => other,
    }
}

pub fn mount_fat32(prefix: &str, device: &'static dyn BlockDevice) -> Result<(), FsError> {
    mount_fat32_inner(prefix, None, device)
}

pub fn mount_fat32_device(
    prefix: &str,
    device_name: &str,
    device: &'static dyn BlockDevice,
) -> Result<(), FsError> {
    mount_fat32_inner(prefix, Some(device_name), device)
}

fn mount_fat32_inner(
    prefix: &str,
    source_device: Option<&str>,
    device: &'static dyn BlockDevice,
) -> Result<(), FsError> {
    if !prefix.starts_with('/') {
        return Err(FsError::InvalidPath);
    }
    let prefix = normalize(prefix)?;
    if prefix == "/" {
        return Err(FsError::InvalidPath);
    }
    let fs = Fat32::mount(device).map_err(|_| FsError::Io)?;
    let mut mounts = MOUNTS.lock();
    if mounts.iter().any(|mount| {
        mount.prefix == prefix
            || source_device.is_some_and(|device| mount.source_device.as_deref() == Some(device))
    }) {
        return Err(FsError::InvalidPath);
    }
    mounts.push(Mount {
        prefix,
        fs: Filesystem::Fat32(fs),
        source_device: source_device.map(String::from),
    });
    publish_mounts_text(&mounts);
    Ok(())
}

pub fn mountpoint_for_device(device_name: &str) -> Option<String> {
    MOUNTS
        .lock()
        .iter()
        .find(|mount| mount.source_device.as_deref() == Some(device_name))
        .map(|mount| mount.prefix.clone())
}

/// `/proc/mounts` in the Linux format: device, mount point, type, options.
/// Returns the text published by the last mount-table change (see `MOUNTS_TEXT`).
pub fn proc_mounts() -> String {
    MOUNTS_TEXT.lock().clone()
}

/// Rebuilds the `/proc/mounts` text; the caller holds the `MOUNTS` guard.
fn publish_mounts_text(mounts: &[Mount]) {
    use core::fmt::Write;

    let mut output = String::new();
    for mount in mounts.iter() {
        let (device, kind, options) = match (&mount.fs, &mount.source_device) {
            (Filesystem::Initramfs, _) => ("rootfs", "rootfs", "ro"),
            (Filesystem::Fat32(_), Some(device)) => (device.as_str(), "vfat", "rw"),
            (Filesystem::Fat32(_), None) => ("none", "vfat", "rw"),
            (Filesystem::Tmpfs(_), _) => ("tmpfs", "tmpfs", "rw"),
            (Filesystem::Devfs, _) => ("devtmpfs", "devtmpfs", "rw"),
            (Filesystem::Procfs, _) => ("proc", "proc", "rw"),
            (Filesystem::Sysfs, _) => ("sysfs", "sysfs", "ro"),
        };
        let _ = writeln!(output, "{} {} {} {} 0 0", device, mount.prefix, kind, options);
    }
    *MOUNTS_TEXT.lock() = output;
}

/// A per-mount device number for `st_dev` (1 + the mount's position).
pub fn dev_of(path: &str) -> u64 {
    let Ok(path) = normalize(path) else { return 1; };
    let mounts = MOUNTS.lock();
    match route(&mounts, &path) {
        Some((mount, _)) => mounts.iter().position(|m| core::ptr::eq(m, mount)).map_or(1, |i| i as u64 + 1),
        None => 1,
    }
}

pub fn mount_listing() -> String {
    use core::fmt::Write;

    let mounts = MOUNTS.lock();
    let mut output = String::from("TARGET  TYPE      SOURCE\n");
    for mount in mounts.iter() {
        let (kind, source) = match (&mount.fs, &mount.source_device) {
            (Filesystem::Initramfs, _) => ("initramfs", "boot module"),
            (Filesystem::Fat32(_), Some(device)) => ("FAT32", device.as_str()),
            (Filesystem::Fat32(_), None) => ("FAT32", "block device"),
            (Filesystem::Tmpfs(_), _) => ("tmpfs", "memory"),
            (Filesystem::Devfs, _) => ("devfs", "kernel"),
            (Filesystem::Procfs, _) => ("procfs", "kernel"),
            (Filesystem::Sysfs, _) => ("sysfs", "kernel"),
        };
        let _ = writeln!(output, "{:<7} {:<9} {}", mount.prefix, kind, source);
    }
    output
}

pub fn is_writable_mountpoint(prefix: &str) -> bool {
    let Ok(prefix) = normalize(prefix) else { return false; };
    MOUNTS.lock().iter().any(|mount| {
        mount.prefix == prefix
            && matches!(&mount.fs, Filesystem::Fat32(_) | Filesystem::Tmpfs(_))
    })
}

pub fn mount_fat32_partition(
    prefix: &str,
    parent: &'static dyn BlockDevice,
    start_lba: u64,
    sectors: u64,
) -> Result<(), FsError> {
    let partition = PartitionDevice::new(parent, start_lba, sectors).ok_or(FsError::InvalidPath)?;
    let partition: &'static dyn BlockDevice =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(partition));
    mount_fat32(prefix, partition)
}

pub fn mount_fat32_partition_device(
    prefix: &str,
    device_name: &str,
    parent: &'static dyn BlockDevice,
    start_lba: u64,
    sectors: u64,
) -> Result<(), FsError> {
    let partition = PartitionDevice::new(parent, start_lba, sectors).ok_or(FsError::InvalidPath)?;
    if crate::fs_probe::detect(&partition) != crate::fs_probe::FsType::Fat32 {
        return Err(FsError::Io);
    }
    let partition: &'static dyn BlockDevice = alloc::boxed::Box::leak(alloc::boxed::Box::new(partition));
    mount_fat32_device(prefix, device_name, partition)
}

pub fn read_all(path: &str) -> Result<Vec<u8>, FsError> {
    let size = file_size(path)?;
    if size > MAX_READ_ALL {
        return Err(FsError::TooLarge);
    }
    let mut data = alloc::vec![0; size];
    let n = read_at(path, 0, &mut data)?;
    if n != size {
        return Err(FsError::Io);
    }
    Ok(data)
}

pub fn read_at(path: &str, offset: usize, out: &mut [u8]) -> Result<usize, FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    match &mount.fs {
        Filesystem::Initramfs => {
            let data = crate::initramfs::find(inner).ok_or(FsError::NotFound)?;
            if offset >= data.len() {
                return Ok(0);
            }
            let n = out.len().min(data.len() - offset);
            out[..n].copy_from_slice(&data[offset..offset + n]);
            Ok(n)
        }
        Filesystem::Fat32(fs) => fs.read_at(inner, offset, out).map_err(map_fat_error),
        Filesystem::Tmpfs(fs) => fs.read_at(inner, offset, out).map_err(map_tmp_error),
        Filesystem::Procfs => match crate::procfs::lookup(inner) {
            Some(crate::procfs::Node::File(text)) => {
                let bytes = text.as_bytes();
                if offset >= bytes.len() {
                    return Ok(0);
                }
                let n = out.len().min(bytes.len() - offset);
                out[..n].copy_from_slice(&bytes[offset..offset + n]);
                Ok(n)
            }
            Some(crate::procfs::Node::Dir) => Err(FsError::IsDirectory),
            Some(crate::procfs::Node::Symlink(target)) => {
                let bytes = target.as_bytes();
                if offset >= bytes.len() { return Ok(0); }
                let n = out.len().min(bytes.len() - offset);
                out[..n].copy_from_slice(&bytes[offset..offset + n]);
                Ok(n)
            }
            None => Err(FsError::NotFound),
        },
        Filesystem::Sysfs => match crate::sysfs::lookup(inner) { Some(crate::sysfs::Node::File(text))=>{let b=text.as_bytes();if offset>=b.len(){Ok(0)}else{let n=out.len().min(b.len()-offset);out[..n].copy_from_slice(&b[offset..offset+n]);Ok(n)}},Some(crate::sysfs::Node::Dir)=>Err(FsError::IsDirectory),None=>Err(FsError::NotFound) },
        Filesystem::Devfs => match dev_node(inner)? {
            "null" => Ok(0),
            "full" => { out.fill(0); Ok(out.len()) }
            "zero" => {
                out.fill(0);
                Ok(out.len())
            }
            "urandom" | "random" => {
                crate::syscall::fill_urandom(out);
                Ok(out.len())
            }
            // Offsets count from the oldest retained byte, so it reads like a file.
            "kmsg" => Ok(crate::kmsg::read_relative(offset, out)),
            _ => Err(FsError::Io),
        },
    }
}

pub fn create_file(path: &str) -> Result<(), FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    match &mount.fs {
        Filesystem::Initramfs => Err(FsError::ReadOnly),
        Filesystem::Fat32(fs) => {
            fs.create_file(inner).map_err(map_fat_error)?;
            flush_filesystem(fs)?;
            Ok(())
        }
        Filesystem::Tmpfs(fs) => fs.create_file(inner).map_err(map_tmp_error),
        Filesystem::Devfs | Filesystem::Procfs | Filesystem::Sysfs => Err(FsError::ReadOnly),
    }
}

pub fn create_dir(path: &str) -> Result<(), FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    match &mount.fs {
        Filesystem::Initramfs => Err(FsError::ReadOnly),
        Filesystem::Fat32(fs) => {
            fs.create_dir(inner).map_err(map_fat_error)?;
            flush_filesystem(fs)?;
            Ok(())
        }
        Filesystem::Tmpfs(fs) => fs.create_dir(inner).map_err(map_tmp_error),
        Filesystem::Devfs | Filesystem::Procfs | Filesystem::Sysfs => Err(FsError::ReadOnly),
    }
}

pub fn remove(path: &str) -> Result<(), FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    match &mount.fs {
        Filesystem::Initramfs => Err(FsError::ReadOnly),
        Filesystem::Fat32(fs) => {
            fs.remove(inner).map_err(map_fat_error)?;
            flush_filesystem(fs)?;
            Ok(())
        }
        Filesystem::Tmpfs(fs) => fs.remove(inner).map_err(map_tmp_error),
        Filesystem::Devfs | Filesystem::Procfs | Filesystem::Sysfs => Err(FsError::ReadOnly),
    }
}

pub fn truncate(path: &str) -> Result<(), FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    match &mount.fs {
        Filesystem::Initramfs => Err(FsError::ReadOnly),
        Filesystem::Fat32(fs) => {
            fs.truncate(inner).map_err(map_fat_error)?;
            flush_filesystem(fs)?;
            Ok(())
        }
        Filesystem::Tmpfs(fs) => fs.truncate(inner).map_err(map_tmp_error),
        Filesystem::Devfs => dev_node(inner).and(Ok(())),
        Filesystem::Procfs | Filesystem::Sysfs => Err(FsError::ReadOnly),
    }
}

pub fn write_at(path: &str, offset: usize, data: &[u8]) -> Result<usize, FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    match &mount.fs {
        Filesystem::Initramfs => Err(FsError::ReadOnly),
        Filesystem::Fat32(fs) => {
            let written = fs.write_at(inner, offset, data).map_err(map_fat_error)?;
            flush_filesystem(fs)?;
            Ok(written)
        }
        Filesystem::Tmpfs(fs) => fs.write_at(inner, offset, data).map_err(map_tmp_error),
        Filesystem::Procfs | Filesystem::Sysfs => Err(FsError::ReadOnly),
        Filesystem::Devfs => match dev_node(inner)? {
            "null" | "zero" | "urandom" | "random" => Ok(data.len()),
            "kmsg" => {
                crate::kmsg::inject(data);
                Ok(data.len())
            }
            _ => Err(FsError::ReadOnly),
        },
    }
}

pub fn try_write_crashlog(data: &[u8]) -> Result<(), FsError> {
    let mounts = MOUNTS.try_lock().ok_or(FsError::Io)?;
    let mount = mounts
        .iter()
        .find(|mount| mount.prefix == "/disk")
        .ok_or(FsError::NotFound)?;
    let Filesystem::Fat32(fs) = &mount.fs else {
        return Err(FsError::ReadOnly);
    };

    match fs.stat("crashlog.txt") {
        Ok(entry) if entry.is_dir => return Err(FsError::IsDirectory),
        Ok(_) => fs.truncate("crashlog.txt").map_err(map_fat_error)?,
        Err(crate::fat32::FatError::NotFound) => {
            fs.create_file("crashlog.txt").map_err(map_fat_error)?;
        }
        Err(error) => return Err(map_fat_error(error)),
    }
    let written = fs
        .write_at("crashlog.txt", 0, data)
        .map_err(map_fat_error)?;
    if written != data.len() {
        return Err(FsError::Io);
    }
    flush_filesystem(fs)
}

/// Size reported for a device node; `kmsg` reports the retained text length.
fn dev_size(node: &str) -> usize {
    if node == "kmsg" {
        crate::kmsg::len()
    } else {
        0
    }
}

pub fn file_size(path: &str) -> Result<usize, FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    match &mount.fs {
        Filesystem::Initramfs => crate::initramfs::find(inner)
            .map(|b| b.len())
            .ok_or(FsError::NotFound),
        Filesystem::Fat32(fs) => {
            let e = fs.stat(inner).map_err(map_fat_error)?;
            if e.is_dir {
                Err(FsError::IsDirectory)
            } else {
                Ok(e.size as usize)
            }
        }
        Filesystem::Tmpfs(fs) => match fs.stat(inner).map_err(map_tmp_error)? {
            (true, _) => Err(FsError::IsDirectory),
            (false, size) => Ok(size),
        },
        Filesystem::Devfs => dev_node(inner).map(dev_size),
        Filesystem::Procfs => match crate::procfs::lookup(inner) {
            Some(crate::procfs::Node::File(text)) => Ok(text.len()),
            Some(crate::procfs::Node::Symlink(target)) => Ok(target.len()),
            Some(crate::procfs::Node::Dir) => Err(FsError::IsDirectory),
            None => Err(FsError::NotFound),
        },
        Filesystem::Sysfs => match crate::sysfs::lookup(inner){Some(crate::sysfs::Node::File(text))=>Ok(text.len()),Some(crate::sysfs::Node::Dir)=>Err(FsError::IsDirectory),None=>Err(FsError::NotFound)},
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    Initramfs,
    Fat32,
    Tmpfs,
    Devfs,
    Procfs,
    Sysfs,
}

/// Capacity information for the filesystem holding a path (see `statfs`).
/// Block counts are in units of `block_size`.
#[derive(Clone, Copy, Debug)]
pub struct FsStats {
    pub kind: FsKind,
    pub block_size: u64,
    pub blocks: u64,
    pub blocks_free: u64,
    pub files: u64,
    pub files_free: u64,
    pub read_only: bool,
    pub fsid: u64,
}

/// Capacity of the mount that serves `path`. FAT32 free space is found by
/// scanning the FAT, so this reads the disk.
pub fn statfs(path: &str) -> Result<FsStats, FsError> {
    const PAGE: u64 = 4096;
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, _) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    let fsid = mount
        .prefix
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3));
    let mut stats = FsStats {
        kind: FsKind::Procfs,
        block_size: PAGE,
        blocks: 0,
        blocks_free: 0,
        files: 0,
        files_free: 0,
        read_only: false,
        fsid,
    };
    match &mount.fs {
        Filesystem::Initramfs => {
            let (count, bytes) = crate::initramfs::entries()
                .fold((0u64, 0u64), |(n, t), e| (n + 1, t + e.data.len() as u64));
            stats.kind = FsKind::Initramfs;
            stats.blocks = bytes.div_ceil(PAGE);
            stats.files = count;
            stats.read_only = true;
        }
        Filesystem::Fat32(fs) => {
            let (cluster_bytes, clusters) = fs.geometry();
            stats.kind = FsKind::Fat32;
            stats.block_size = cluster_bytes;
            stats.blocks = clusters;
            stats.blocks_free = fs.free_clusters().map_err(|_| FsError::Io)?;
        }
        Filesystem::Tmpfs(fs) => {
            let (max_bytes, max_nodes) = crate::tmpfs::Tmpfs::limits();
            let (bytes, nodes) = fs.usage();
            let blocks = (max_bytes as u64).div_ceil(PAGE);
            stats.kind = FsKind::Tmpfs;
            stats.blocks = blocks;
            stats.blocks_free = blocks.saturating_sub((bytes as u64).div_ceil(PAGE));
            stats.files = max_nodes as u64;
            stats.files_free = (max_nodes as u64).saturating_sub(nodes as u64);
        }
        Filesystem::Devfs => stats.kind = FsKind::Devfs,
        Filesystem::Procfs => {
            stats.kind = FsKind::Procfs;
            stats.read_only = true;
        }
        Filesystem::Sysfs => { stats.kind=FsKind::Sysfs; stats.read_only=true; }
    }
    Ok(stats)
}

pub fn sync() -> Result<(), FsError> {
    let mounts = MOUNTS.lock();
    for mount in mounts.iter() {
        if let Filesystem::Fat32(fs) = &mount.fs {
            flush_filesystem(fs)?;
        }
    }

    Ok(())
}

fn flush_filesystem(fs: &Fat32) -> Result<(), FsError> {
    fs.flush().map_err(|error| match error {
        crate::block::BlockError::ReadOnly => FsError::ReadOnly,
        _ => FsError::Io,
    })
}

pub fn list(path: &str) -> Result<Vec<DirEntry>, FsError> {
    let path = normalize(path)?;
    let mounts = MOUNTS.lock();
    let (mount, inner) = route(&mounts, &path).ok_or(FsError::NotFound)?;
    let mut out = match &mount.fs {
        Filesystem::Fat32(fs) => fs.list(inner).map_err(map_fat_error),
        Filesystem::Tmpfs(fs) => fs
            .list(inner)
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|(name, is_dir, size)| DirEntry {
                        name,
                        is_dir,
                        size: size as u32,
                    })
                    .collect()
            })
            .map_err(map_tmp_error),
        Filesystem::Sysfs => match crate::sysfs::list(inner){Some(entries)=>Ok(entries.into_iter().map(|(name,is_dir)|DirEntry{name,is_dir,size:0}).collect()),None=>match crate::sysfs::lookup(inner){Some(_)=>Err(FsError::NotDirectory),None=>Err(FsError::NotFound)}},
        Filesystem::Procfs => match crate::procfs::list(inner) {
            Some(entries) => Ok(entries
                .into_iter()
                .map(|(name, is_dir)| DirEntry { name, is_dir, size: 0 })
                .collect()),
            None => match crate::procfs::lookup(inner) {
                Some(_) => Err(FsError::NotDirectory),
                None => Err(FsError::NotFound),
            },
        },
        Filesystem::Devfs => {
            if inner.is_empty() {
                Ok(DEV_NODES
                    .iter()
                    .map(|name| DirEntry {
                        name: name.to_string(),
                        is_dir: false,
                        size: 0,
                    })
                    .collect())
            } else if DEV_NODES.contains(&inner) {
                Err(FsError::NotDirectory)
            } else {
                Err(FsError::NotFound)
            }
        }
        Filesystem::Initramfs => {
            let prefix = if inner.is_empty() {
                String::new()
            } else {
                alloc::format!("{}/", inner.trim_end_matches('/'))
            };
            let mut out = Vec::new();
            for e in crate::initramfs::entries() {
                let Some(rest) = e.name.strip_prefix(&prefix) else {
                    continue;
                };
                if rest.is_empty() {
                    continue;
                }
                let name = rest.split('/').next().unwrap_or(rest);
                if !out.iter().any(|entry: &DirEntry| entry.name == name) {
                    let is_dir = rest.contains('/');
                    out.push(DirEntry {
                        name: name.to_string(),
                        is_dir,
                        size: if is_dir { 0 } else { e.data.len() as u32 },
                    });
                }
            }
            if !inner.is_empty() && crate::initramfs::find(inner).is_some() {
                return Err(FsError::NotDirectory);
            }
            if out.is_empty() && !inner.is_empty() {
                return Err(FsError::NotFound);
            }
            Ok(out)
        }
    }?;

    for child_mount in mounts.iter() {
        if child_mount.prefix == path {
            continue;
        }
        let rest = if path == "/" {
            child_mount.prefix.trim_start_matches('/')
        } else if let Some(tail) = child_mount.prefix.strip_prefix(path.trim_end_matches('/')) {
            tail.trim_start_matches('/')
        } else {
            continue;
        };
        let Some(name) = rest.split('/').next().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !out.iter().any(|e| e.name == name) {
            out.push(DirEntry {
                name: name.to_string(),
                is_dir: true,
                size: 0,
            });
        }
    }
    Ok(out)
}

pub fn list_files() -> Vec<String> {
    fn walk(path: &str, out: &mut Vec<String>, depth: usize) {
        if depth >= 32 || out.len() >= 4096 {
            return;
        }
        let Ok(entries) = list(path) else { return };
        for e in entries {
            let child = if path == "/" {
                alloc::format!("/{}", e.name)
            } else {
                alloc::format!("{}/{}", path.trim_end_matches('/'), e.name)
            };
            if e.is_dir {
                walk(&child, out, depth + 1);
            } else {
                out.push(child);
                if out.len() >= 4096 {
                    break;
                }
            }
        }
    }
    let mut out = Vec::new();
    walk("/", &mut out, 0);
    out
}

fn map_fat_error(e: crate::fat32::FatError) -> FsError {
    use crate::fat32::FatError as F;
    match e {
        F::NotFound => FsError::NotFound,
        F::NotDirectory => FsError::NotDirectory,
        F::IsDirectory => FsError::IsDirectory,
        F::Io => FsError::Io,
        F::TooLarge => FsError::TooLarge,
        F::NoSpace => FsError::NoSpace,
        F::InvalidName => FsError::InvalidName,
        F::AlreadyExists => FsError::AlreadyExists,
        F::DirectoryNotEmpty => FsError::DirectoryNotEmpty,
        _ => FsError::Io,
    }
}