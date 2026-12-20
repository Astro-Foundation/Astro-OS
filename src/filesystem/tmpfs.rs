#![allow(dead_code)]

//! In-memory filesystem (RAM only, lost at reboot) built on inodes.
//!
//! Every file, directory and symbolic link is an inode with a number, a
//! mode, an owner, timestamps and a link count. A directory maps names to
//! inode numbers, so one inode can have several names (hard links) and a
//! rename just moves a directory entry. The public API still takes paths;
//! symbolic links inside a path are *not* followed here (the VFS resolves them
//! before calling in).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::sync::IrqMutex;

const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_NODES: usize = 4096;
const MAX_NAME: usize = 255;
const MAX_LINKS: u32 = 65_000;
const ROOT: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TmpError {
    NotFound,
    NotDirectory,
    IsDirectory,
    AlreadyExists,
    NotEmpty,
    InvalidName,
    NoSpace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
}

/// What `set_times` should do with one timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stamp {
    Omit,
    Now,
    At(u64),
}

/// Everything `stat` reports about an inode. Times are nanoseconds since the
/// Unix epoch.
#[derive(Clone, Copy, Debug)]
pub struct Meta {
    pub ino: u64,
    pub kind: Kind,
    pub size: usize,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub atime_ns: u64,
    pub mtime_ns: u64,
    pub ctime_ns: u64,
}

enum Data {
    File(Vec<u8>),
    Dir(BTreeMap<String, u64>),
    Symlink(String),
}

struct Inode {
    data: Data,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u32,
    /// Open file descriptors; an unlinked inode lives until the last closes.
    opens: u32,
    atime: u64,
    mtime: u64,
    ctime: u64,
}

impl Inode {
    fn new(data: Data, mode: u32, now: u64) -> Self {
        Inode { data, mode, uid: 0, gid: 0, nlink: 1, opens: 0, atime: now, mtime: now, ctime: now }
    }

    fn kind(&self) -> Kind {
        match self.data {
            Data::File(_) => Kind::File,
            Data::Dir(_) => Kind::Dir,
            Data::Symlink(_) => Kind::Symlink,
        }
    }

    fn size(&self) -> usize {
        match &self.data {
            Data::File(bytes) => bytes.len(),
            Data::Dir(_) => 0,
            Data::Symlink(target) => target.len(),
        }
    }
}

struct State {
    inodes: BTreeMap<u64, Inode>,
    next_ino: u64,
    bytes: usize,
}

pub struct Tmpfs {
    state: IrqMutex<State>,
}

fn now() -> u64 {
    crate::syscall::realtime_ns().unwrap_or(0)
}

fn components(path: &str) -> Vec<&str> {
    path.split('/').filter(|part| !part.is_empty()).collect()
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.contains('\0')
        && !name.contains('/')
}

impl State {
    fn inode(&self, ino: u64) -> Result<&Inode, TmpError> {
        self.inodes.get(&ino).ok_or(TmpError::NotFound)
    }

    fn inode_mut(&mut self, ino: u64) -> Result<&mut Inode, TmpError> {
        self.inodes.get_mut(&ino).ok_or(TmpError::NotFound)
    }

    /// Looks `parts` up from the root without following symbolic links.
    fn lookup(&self, parts: &[&str]) -> Result<u64, TmpError> {
        let mut current = ROOT;
        for part in parts {
            match &self.inode(current)?.data {
                Data::Dir(children) => current = *children.get(*part).ok_or(TmpError::NotFound)?,
                _ => return Err(TmpError::NotDirectory),
            }
        }
        Ok(current)
    }

    /// The directory that holds the last component of `parts`, and that name.
    fn parent_of<'a>(&self, parts: &[&'a str]) -> Result<(u64, &'a str), TmpError> {
        let Some((name, parent_parts)) = parts.split_last() else {
            return Err(TmpError::InvalidName);
        };
        let parent = self.lookup(parent_parts)?;
        match self.inode(parent)?.data {
            Data::Dir(_) => Ok((parent, name)),
            _ => Err(TmpError::NotDirectory),
        }
    }

    fn child(&self, parent: u64, name: &str) -> Option<u64> {
        match &self.inodes.get(&parent)?.data {
            Data::Dir(children) => children.get(name).copied(),
            _ => None,
        }
    }

    fn touch_dir(&mut self, dir: u64, stamp: u64) {
        if let Some(inode) = self.inodes.get_mut(&dir) {
            inode.mtime = stamp;
            inode.ctime = stamp;
        }
    }

    fn add_entry(&mut self, parent: u64, name: &str, ino: u64) {
        if let Some(Inode { data: Data::Dir(children), .. }) = self.inodes.get_mut(&parent) {
            children.insert(String::from(name), ino);
        }
    }

    fn remove_entry(&mut self, parent: u64, name: &str) {
        if let Some(Inode { data: Data::Dir(children), .. }) = self.inodes.get_mut(&parent) {
            children.remove(name);
        }
    }

    /// Drops one name of `ino`. The inode (and its bytes) go with the last name,
    /// unless a descriptor still has it open; then the last close frees it.
    fn unlink_inode(&mut self, ino: u64, stamp: u64) {
        let free = match self.inodes.get_mut(&ino) {
            Some(inode) => {
                if matches!(inode.data, Data::Dir(_)) {
                    inode.nlink = 0;
                } else {
                    inode.nlink = inode.nlink.saturating_sub(1);
                }
                inode.ctime = stamp;
                inode.nlink == 0 && inode.opens == 0
            }
            None => return,
        };
        if free {
            self.free_inode(ino);
        }
    }

    fn free_inode(&mut self, ino: u64) {
        if let Some(inode) = self.inodes.remove(&ino) {
            if let Data::File(bytes) = inode.data {
                self.bytes = self.bytes.saturating_sub(bytes.len());
            }
        }
    }

    fn release(&mut self, ino: u64) {
        let free = match self.inodes.get_mut(&ino) {
            Some(inode) => {
                inode.opens = inode.opens.saturating_sub(1);
                inode.nlink == 0 && inode.opens == 0
            }
            None => false,
        };
        if free {
            self.free_inode(ino);
        }
    }

    fn read_ino(&self, ino: u64, offset: usize, out: &mut [u8]) -> Result<usize, TmpError> {
        match &self.inode(ino)?.data {
            Data::File(data) => {
                if offset >= data.len() {
                    return Ok(0);
                }
                let count = out.len().min(data.len() - offset);
                out[..count].copy_from_slice(&data[offset..offset + count]);
                Ok(count)
            }
            Data::Dir(_) => Err(TmpError::IsDirectory),
            Data::Symlink(_) => Err(TmpError::InvalidName),
        }
    }

    fn write_ino(&mut self, ino: u64, offset: usize, data: &[u8]) -> Result<usize, TmpError> {
        let end = offset.checked_add(data.len()).ok_or(TmpError::NoSpace)?;
        if end > MAX_FILE_BYTES {
            return Err(TmpError::NoSpace);
        }
        let growth = match &self.inode(ino)?.data {
            Data::File(file) => end.saturating_sub(file.len()),
            Data::Dir(_) => return Err(TmpError::IsDirectory),
            Data::Symlink(_) => return Err(TmpError::InvalidName),
        };
        if self.bytes.checked_add(growth).ok_or(TmpError::NoSpace)? > MAX_TOTAL_BYTES {
            return Err(TmpError::NoSpace);
        }
        let stamp = now();
        let inode = self.inode_mut(ino)?;
        if let Data::File(file) = &mut inode.data {
            if end > file.len() {
                file.resize(end, 0);
            }
            file[offset..end].copy_from_slice(data);
        }
        inode.mtime = stamp;
        inode.ctime = stamp;
        self.bytes += growth;
        Ok(data.len())
    }

    fn truncate_ino(&mut self, ino: u64) -> Result<(), TmpError> {
        let stamp = now();
        let inode = self.inode_mut(ino)?;
        let Data::File(file) = &mut inode.data else {
            return Err(TmpError::IsDirectory);
        };
        let freed = file.len();
        file.clear();
        file.shrink_to_fit();
        inode.mtime = stamp;
        inode.ctime = stamp;
        self.bytes = self.bytes.saturating_sub(freed);
        Ok(())
    }

    fn list_ino(&self, dir: u64) -> Result<Vec<(String, bool, usize)>, TmpError> {
        match &self.inode(dir)?.data {
            Data::Dir(children) => Ok(children
                .iter()
                .filter_map(|(name, ino)| {
                    let inode = self.inodes.get(ino)?;
                    Some((name.clone(), matches!(inode.data, Data::Dir(_)), inode.size()))
                })
                .collect()),
            _ => Err(TmpError::NotDirectory),
        }
    }

    /// Path of `ino` from the tmpfs root ("" for the root), or None if it has
    /// no name any more.
    fn path_of(&self, target: u64) -> Option<String> {
        if target == ROOT {
            return Some(String::new());
        }
        let mut stack: Vec<(u64, String)> = alloc::vec![(ROOT, String::new())];
        while let Some((dir, prefix)) = stack.pop() {
            let Some(Inode { data: Data::Dir(children), .. }) = self.inodes.get(&dir) else { continue };
            for (name, child) in children {
                let path = alloc::format!("{}/{}", prefix, name);
                if *child == target {
                    return Some(path);
                }
                if matches!(self.inodes.get(child).map(|c| &c.data), Some(Data::Dir(_))) {
                    stack.push((*child, path));
                }
            }
        }
        None
    }

    fn insert(&mut self, path: &str, data: Data, mode: u32) -> Result<u64, TmpError> {
        let parts = components(path);
        let (parent, name) = self.parent_of(&parts).map_err(|e| {
            if parts.is_empty() { TmpError::AlreadyExists } else { e }
        })?;
        if !valid_name(name) {
            return Err(TmpError::InvalidName);
        }
        if self.inodes.len() > MAX_NODES {
            return Err(TmpError::NoSpace);
        }
        if self.child(parent, name).is_some() {
            return Err(TmpError::AlreadyExists);
        }
        let stamp = now();
        let ino = self.next_ino;
        self.next_ino += 1;
        self.inodes.insert(ino, Inode::new(data, mode, stamp));
        self.add_entry(parent, name, ino);
        self.touch_dir(parent, stamp);
        Ok(ino)
    }

    fn meta_of(&self, ino: u64) -> Result<Meta, TmpError> {
        let inode = self.inode(ino)?;
        let nlink = match &inode.data {
            Data::Dir(children) => {
                2 + children
                    .values()
                    .filter(|child| matches!(self.inodes.get(child).map(|c| &c.data), Some(Data::Dir(_))))
                    .count() as u32
            }
            _ => inode.nlink,
        };
        Ok(Meta {
            ino,
            kind: inode.kind(),
            size: inode.size(),
            mode: inode.mode,
            uid: inode.uid,
            gid: inode.gid,
            nlink,
            atime_ns: inode.atime,
            mtime_ns: inode.mtime,
            ctime_ns: inode.ctime,
        })
    }
}

impl Tmpfs {
    pub fn new() -> Self {
        let mut inodes = BTreeMap::new();
        inodes.insert(ROOT, Inode::new(Data::Dir(BTreeMap::new()), 0o1777, now()));
        Self {
            state: IrqMutex::new(State { inodes, next_ino: ROOT + 1, bytes: 0 }),
        }
    }

    /// Returns `(bytes in use, nodes in use)`.
    pub fn usage(&self) -> (usize, usize) {
        let state = self.state.lock();
        (state.bytes, state.inodes.len() - 1)
    }

    /// Returns `(maximum total bytes, maximum nodes)`.
    pub const fn limits() -> (usize, usize) {
        (MAX_TOTAL_BYTES, MAX_NODES)
    }

    /// Returns `(is_dir, size)`. A symbolic link reports its target's length.
    pub fn stat(&self, path: &str) -> Result<(bool, usize), TmpError> {
        let state = self.state.lock();
        let inode = state.inode(state.lookup(&components(path))?)?;
        Ok((matches!(inode.data, Data::Dir(_)), inode.size()))
    }

    /// Full metadata of the inode at `path` (not following a final symlink).
    pub fn meta(&self, path: &str) -> Result<Meta, TmpError> {
        let state = self.state.lock();
        let ino = state.lookup(&components(path))?;
        state.meta_of(ino)
    }

    /// Returns `(name, is_dir, size)` for each child.
    pub fn list(&self, path: &str) -> Result<Vec<(String, bool, usize)>, TmpError> {
        let state = self.state.lock();
        let dir = state.lookup(&components(path))?;
        state.list_ino(dir)
    }

    pub fn read_at(&self, path: &str, offset: usize, out: &mut [u8]) -> Result<usize, TmpError> {
        let state = self.state.lock();
        let ino = state.lookup(&components(path))?;
        state.read_ino(ino, offset, out)
    }

    pub fn write_at(&self, path: &str, offset: usize, data: &[u8]) -> Result<usize, TmpError> {
        let mut state = self.state.lock();
        let ino = state.lookup(&components(path))?;
        state.write_ino(ino, offset, data)
    }

    pub fn create_file(&self, path: &str) -> Result<(), TmpError> {
        self.state.lock().insert(path, Data::File(Vec::new()), 0o644).map(|_| ())
    }

    pub fn create_dir(&self, path: &str) -> Result<(), TmpError> {
        self.state.lock().insert(path, Data::Dir(BTreeMap::new()), 0o755).map(|_| ())
    }

    pub fn symlink(&self, target: &str, path: &str) -> Result<(), TmpError> {
        self.state
            .lock()
            .insert(path, Data::Symlink(String::from(target)), 0o777)
            .map(|_| ())
    }

    pub fn readlink(&self, path: &str) -> Result<String, TmpError> {
        let state = self.state.lock();
        match &state.inode(state.lookup(&components(path))?)?.data {
            Data::Symlink(target) => Ok(target.clone()),
            _ => Err(TmpError::InvalidName),
        }
    }

    /// The first symbolic link on the way to `path`: how many leading path
    /// components name it, and where it points.
    pub fn first_symlink(&self, path: &str) -> Option<(usize, String)> {
        let state = self.state.lock();
        let mut current = ROOT;
        for (index, part) in components(path).into_iter().enumerate() {
            let next = state.child(current, part)?;
            match &state.inodes.get(&next)?.data {
                Data::Symlink(target) => return Some((index + 1, target.clone())),
                Data::Dir(_) => current = next,
                Data::File(_) => return None,
            }
        }
        None
    }

    pub fn remove(&self, path: &str) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let parts = components(path);
        let (parent, name) = state.parent_of(&parts)?;
        let ino = state.child(parent, name).ok_or(TmpError::NotFound)?;
        if let Data::Dir(children) = &state.inode(ino)?.data {
            if !children.is_empty() {
                return Err(TmpError::NotEmpty);
            }
        }
        let stamp = now();
        state.remove_entry(parent, name);
        state.unlink_inode(ino, stamp);
        state.touch_dir(parent, stamp);
        Ok(())
    }

    pub fn truncate(&self, path: &str) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let ino = state.lookup(&components(path))?;
        state.truncate_ino(ino)
    }

    /// Sets the permission bits (the low 12 bits of `mode`).
    pub fn chmod(&self, path: &str, mode: u32) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let ino = state.lookup(&components(path))?;
        let stamp = now();
        let inode = state.inode_mut(ino)?;
        inode.mode = mode & 0o7777;
        inode.ctime = stamp;
        Ok(())
    }

    /// Sets the owner and/or group (`None` leaves it unchanged).
    pub fn chown(&self, path: &str, uid: Option<u32>, gid: Option<u32>) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let ino = state.lookup(&components(path))?;
        let stamp = now();
        let inode = state.inode_mut(ino)?;
        if let Some(uid) = uid {
            inode.uid = uid;
        }
        if let Some(gid) = gid {
            inode.gid = gid;
        }
        inode.ctime = stamp;
        Ok(())
    }

    pub fn set_times(&self, path: &str, atime: Stamp, mtime: Stamp) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let ino = state.lookup(&components(path))?;
        let stamp = now();
        let inode = state.inode_mut(ino)?;
        match atime {
            Stamp::Omit => {}
            Stamp::Now => inode.atime = stamp,
            Stamp::At(ns) => inode.atime = ns,
        }
        match mtime {
            Stamp::Omit => {}
            Stamp::Now => inode.mtime = stamp,
            Stamp::At(ns) => inode.mtime = ns,
        }
        if atime != Stamp::Omit || mtime != Stamp::Omit {
            inode.ctime = stamp;
        }
        Ok(())
    }

    /// Hard link: a second name for the inode at `old`. Directories cannot be linked.
    pub fn link(&self, old: &str, new: &str) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let ino = state.lookup(&components(old))?;
        if matches!(state.inode(ino)?.data, Data::Dir(_)) {
            return Err(TmpError::IsDirectory);
        }
        if state.inode(ino)?.nlink >= MAX_LINKS {
            return Err(TmpError::NoSpace);
        }
        let parts = components(new);
        let (parent, name) = state.parent_of(&parts)?;
        if !valid_name(name) {
            return Err(TmpError::InvalidName);
        }
        if state.child(parent, name).is_some() {
            return Err(TmpError::AlreadyExists);
        }
        let stamp = now();
        state.add_entry(parent, name, ino);
        let inode = state.inode_mut(ino)?;
        inode.nlink += 1;
        inode.ctime = stamp;
        state.touch_dir(parent, stamp);
        Ok(())
    }

    /// Moves `old` to `new` (files, symlinks and whole directories),
    /// replacing a compatible destination.
    pub fn rename(&self, old: &str, new: &str) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let old_parts = components(old);
        let new_parts = components(new);
        let (old_parent, old_name) = state.parent_of(&old_parts)?;
        let ino = state.child(old_parent, old_name).ok_or(TmpError::NotFound)?;
        let (new_parent, new_name) = state.parent_of(&new_parts)?;
        if !valid_name(new_name) {
            return Err(TmpError::InvalidName);
        }
        let source_is_dir = matches!(state.inode(ino)?.data, Data::Dir(_));
        if source_is_dir && new_parts.len() > old_parts.len() && new_parts[..old_parts.len()] == old_parts[..] {
            return Err(TmpError::InvalidName); // a directory into itself
        }
        let existing = state.child(new_parent, new_name);
        if let Some(target) = existing {
            if target == ino {
                return Ok(());
            }
            match (&state.inode(ino)?.data, &state.inode(target)?.data) {
                (Data::Dir(_), Data::Dir(children)) if !children.is_empty() => return Err(TmpError::NotEmpty),
                (Data::Dir(_), Data::Dir(_)) => {}
                (Data::Dir(_), _) => return Err(TmpError::NotDirectory),
                (_, Data::Dir(_)) => return Err(TmpError::IsDirectory),
                _ => {}
            }
        }
        let stamp = now();
        if let Some(target) = existing {
            state.remove_entry(new_parent, new_name);
            state.unlink_inode(target, stamp);
        }
        state.remove_entry(old_parent, old_name);
        state.add_entry(new_parent, new_name, ino);
        state.inode_mut(ino)?.ctime = stamp;
        state.touch_dir(old_parent, stamp);
        state.touch_dir(new_parent, stamp);
        Ok(())
    }

    // ---- Operations on an inode that a descriptor holds open. ----

    /// Looks `path` up and registers one more open descriptor on the inode.
    pub fn open_path(&self, path: &str) -> Option<u64> {
        let mut state = self.state.lock();
        let ino = state.lookup(&components(path)).ok()?;
        state.inode_mut(ino).ok()?.opens += 1;
        Some(ino)
    }

    /// One more descriptor on `ino` (descriptor duplicated or inherited).
    pub fn retain(&self, ino: u64) {
        if let Some(inode) = self.state.lock().inodes.get_mut(&ino) {
            inode.opens += 1;
        }
    }

    /// One descriptor less; the last close of an unlinked inode frees it.
    pub fn release(&self, ino: u64) {
        self.state.lock().release(ino);
    }

    pub fn read_ino(&self, ino: u64, offset: usize, out: &mut [u8]) -> Result<usize, TmpError> {
        self.state.lock().read_ino(ino, offset, out)
    }

    pub fn write_ino(&self, ino: u64, offset: usize, data: &[u8]) -> Result<usize, TmpError> {
        self.state.lock().write_ino(ino, offset, data)
    }

    pub fn truncate_ino(&self, ino: u64) -> Result<(), TmpError> {
        self.state.lock().truncate_ino(ino)
    }

    pub fn size_ino(&self, ino: u64) -> Result<usize, TmpError> {
        let state = self.state.lock();
        Ok(state.inode(ino)?.size())
    }

    pub fn list_ino(&self, ino: u64) -> Result<Vec<(String, bool, usize)>, TmpError> {
        self.state.lock().list_ino(ino)
    }

    pub fn meta_ino(&self, ino: u64) -> Result<Meta, TmpError> {
        self.state.lock().meta_of(ino)
    }

    pub fn chmod_ino(&self, ino: u64, mode: u32) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let stamp = now();
        let inode = state.inode_mut(ino)?;
        inode.mode = mode & 0o7777;
        inode.ctime = stamp;
        Ok(())
    }

    pub fn chown_ino(&self, ino: u64, uid: Option<u32>, gid: Option<u32>) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let stamp = now();
        let inode = state.inode_mut(ino)?;
        if let Some(uid) = uid {
            inode.uid = uid;
        }
        if let Some(gid) = gid {
            inode.gid = gid;
        }
        inode.ctime = stamp;
        Ok(())
    }

    pub fn set_times_ino(&self, ino: u64, atime: Stamp, mtime: Stamp) -> Result<(), TmpError> {
        let mut state = self.state.lock();
        let stamp = now();
        let inode = state.inode_mut(ino)?;
        match atime {
            Stamp::Omit => {}
            Stamp::Now => inode.atime = stamp,
            Stamp::At(ns) => inode.atime = ns,
        }
        match mtime {
            Stamp::Omit => {}
            Stamp::Now => inode.mtime = stamp,
            Stamp::At(ns) => inode.mtime = ns,
        }
        if atime != Stamp::Omit || mtime != Stamp::Omit {
            inode.ctime = stamp;
        }
        Ok(())
    }

    /// Where `ino` is now, relative to this filesystem's root; None once unlinked.
    pub fn path_of(&self, ino: u64) -> Option<String> {
        self.state.lock().path_of(ino)
    }
}