//! Simulated persistent filesystem ("disk") for the deterministic simulator.
//!
//! The world is a small in-memory POSIX-shaped tree: inodes (regular files,
//! directories, symlinks) addressed by normalized absolute paths. File data
//! persists in the inode across open/close/reopen for the whole simulator run,
//! so a workload can exercise create/write/close/reopen durability semantics
//! without any real disk.
//!
//! Design notes:
//! * Paths are resolved from the simulator's virtual working directory (`/`)
//!   or from a directory descriptor's path; `AT_FDCWD` is the common anchor.
//! * Symlinks are followed during `open`/`stat`/xattr and not followed for
//!   `unlink`/`rename`/`link` source names. `open_at2` honours
//!   `RESOLVE_NO_SYMLINKS` (`ELOOP`) and rejects unbounded `..`/absolute paths
//!   under `RESOLVE_BENEATH` (`EXDEV`); other resolve bits are accepted as
//!   no-ops (no mounts, magic links, or page cache exist here).
//! * Permissions are stored in `st_mode` but not enforced (the simulator runs
//!   as a privileged user); access mode (`O_RDONLY`/`O_WRONLY`/`O_RDWR`) is
//!   enforced by the kernel layer.
//! * Timestamps are the simulator's virtual microseconds, so metadata models
//!   stay deterministic.
//! * Unlinked inodes stay in the table while any open descriptor may still
//!   name them (POSIX open-file semantics); paths no longer resolve to them.

use std::collections::BTreeMap;

use crate::fs::{
    FileMetadata, AT_REMOVEDIR, FALLOC_FL_KEEP_SIZE, FALLOC_FL_PUNCH_HOLE, POSIX_FADV_DONTNEED,
    POSIX_FADV_NOREUSE, POSIX_FADV_NORMAL, POSIX_FADV_RANDOM, POSIX_FADV_SEQUENTIAL,
    POSIX_FADV_WILLNEED, RESOLVE_BENEATH, RESOLVE_CACHED, RESOLVE_IN_ROOT, RESOLVE_NO_MAGICLINKS,
    RESOLVE_NO_SYMLINKS, RESOLVE_NO_XDEV, STATX_BASIC_STATS, STATX_BTIME, STATX_SIZE,
};

/// The simulated working directory (`AT_FDCWD` anchor).
pub(crate) const SIM_CWD: &str = "/";
const ROOT_INODE: u64 = 1;
const MAX_SYMLINK_DEPTH: u32 = 40;
const MAX_NAME_LEN: usize = 255;
const KNOWN_RESOLVE: u64 = RESOLVE_NO_XDEV
    | RESOLVE_NO_MAGICLINKS
    | RESOLVE_NO_SYMLINKS
    | RESOLVE_BENEATH
    | RESOLVE_IN_ROOT
    | RESOLVE_CACHED;
/// Simulated Linux xattr flag values (`XATTR_CREATE` / `XATTR_REPLACE`).
const SIM_XATTR_CREATE: i32 = 1;
const SIM_XATTR_REPLACE: i32 = 2;

const S_IFREG: u16 = 0o100000;
const S_IFDIR: u16 = 0o040000;
const S_IFLNK: u16 = 0o120000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessMode {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

impl AccessMode {
    pub(crate) fn can_read(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadWrite)
    }

    pub(crate) fn can_write(self) -> bool {
        matches!(self, Self::WriteOnly | Self::ReadWrite)
    }
}

/// What an `open` returned: the inode plus the open-file-description flags
/// the kernel keeps per descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpenSpec {
    pub(crate) inode: u64,
    pub(crate) access: AccessMode,
    pub(crate) append: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeKind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug)]
struct Inode {
    kind: NodeKind,
    /// Permission bits (`0o7777`); the file type comes from `kind`.
    perms: u16,
    data: Vec<u8>,
    target: String,
    xattrs: BTreeMap<String, Vec<u8>>,
    created_us: u64,
    modified_us: u64,
    changed_us: u64,
    accessed_us: u64,
}

#[derive(Debug)]
pub(crate) struct SimFs {
    inodes: BTreeMap<u64, Inode>,
    names: BTreeMap<String, u64>,
    next_inode: u64,
    /// Bytes that reached stable storage: the value of an inode's data as of
    /// its last successful `fsync`/`fdatasync`. Writes after the last sync
    /// live only in `Inode::data` (the page cache), so a power loss rolls the
    /// inode back to this snapshot and a never-synced file has none at all.
    durable: BTreeMap<u64, Vec<u8>>,
}

impl SimFs {
    pub(crate) fn new() -> Self {
        let mut inodes = BTreeMap::new();
        inodes.insert(
            ROOT_INODE,
            Inode {
                kind: NodeKind::Dir,
                perms: 0o755,
                data: Vec::new(),
                target: String::new(),
                xattrs: BTreeMap::new(),
                created_us: 0,
                modified_us: 0,
                changed_us: 0,
                accessed_us: 0,
            },
        );
        let mut names = BTreeMap::new();
        names.insert("/".to_string(), ROOT_INODE);
        Self {
            inodes,
            names,
            next_inode: ROOT_INODE + 1,
            durable: BTreeMap::new(),
        }
    }

    /// `fsync`/`fdatasync` an inode: its current bytes become durable.
    pub(crate) fn sync_inode(&mut self, inode: u64) -> Result<(), i32> {
        let data = self.inodes.get(&inode).ok_or(libc::EBADF)?.data.clone();
        self.durable.insert(inode, data);
        Ok(())
    }

    /// The durable disk contents: every named file that was synced at least
    /// once, with the bytes that were stable at its last sync. Unsynced
    /// writes (and files created after the last sync) are absent — they were
    /// only ever in the page cache and do not survive a power loss.
    pub(crate) fn durable_image(&self) -> BTreeMap<String, Vec<u8>> {
        let mut image = BTreeMap::new();
        for (path, inode) in &self.names {
            if let Some(data) = self.durable.get(inode) {
                image.insert(path.clone(), data.clone());
            }
        }
        image
    }

    /// Power off and restart: roll every inode back to its last synced bytes
    /// and drop the page-cache contents that never reached stable storage.
    pub(crate) fn power_cycle(&mut self) {
        let durable = std::mem::take(&mut self.durable);
        for (inode, node) in self.inodes.iter_mut() {
            node.data = durable.get(inode).cloned().unwrap_or_default();
        }
        self.durable = durable;
    }

    /// Build a fresh filesystem from a durable image (a restarted machine).
    pub(crate) fn from_durable_image(image: &BTreeMap<String, Vec<u8>>) -> Result<Self, i32> {
        let mut fs = Self::new();
        for (path, data) in image {
            let comps: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
            if comps.is_empty() {
                continue;
            }
            let mut prefix = String::new();
            for dir in &comps[..comps.len() - 1] {
                prefix.push('/');
                prefix.push_str(dir);
                let _ = fs.mkdir("/", &prefix, 0o755, 0);
            }
            let spec = fs.open("/", path, libc::O_RDWR | libc::O_CREAT, 0o644, 0, 0)?;
            fs.write(spec.inode, 0, data, false, 0)?;
            fs.sync_inode(spec.inode)?;
        }
        Ok(fs)
    }

    fn path_key(comps: &[String]) -> String {
        if comps.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", comps.join("/"))
        }
    }

    fn root_inode(&self) -> u64 {
        ROOT_INODE
    }

    /// Lexically normalizes `path` against `base` (absolute if `path` starts
    /// with `/`). Returns `(components, escaped_root)`; `escaped_root` tracks a
    /// relative `..` that tried to climb above the root.
    fn lexical_components(&self, base: &str, path: &str) -> Result<(Vec<String>, bool), i32> {
        if path.is_empty() {
            return Err(libc::ENOENT);
        }
        let mut comps: Vec<String> = if path.starts_with('/') {
            Vec::new()
        } else {
            base.split('/')
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect()
        };
        let mut escaped = false;
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if comps.pop().is_none() {
                        escaped = true;
                    }
                }
                name => {
                    if name.len() > MAX_NAME_LEN {
                        return Err(libc::ENAMETOOLONG);
                    }
                    comps.push(name.to_string());
                }
            }
        }
        Ok((comps, escaped))
    }

    /// Resolves existing components from the root, following symlinks subject
    /// to `follow_final` and the `RESOLVE_*` policy. Returns the canonical
    /// path components and the inode they name.
    fn resolve(
        &self,
        comps: Vec<String>,
        follow_final: bool,
        resolve: u64,
        depth: u32,
    ) -> Result<(Vec<String>, u64), i32> {
        if depth > MAX_SYMLINK_DEPTH {
            return Err(libc::ELOOP);
        }
        let mut resolved: Vec<String> = Vec::new();
        for (index, name) in comps.iter().enumerate() {
            let is_last = index + 1 == comps.len();
            let mut next = resolved.clone();
            match name.as_str() {
                "." => {}
                ".." => {
                    next.pop();
                }
                name => next.push(name.to_string()),
            }
            let key = Self::path_key(&next);
            let Some(&ino) = self.names.get(&key) else {
                return Err(libc::ENOENT);
            };
            let inode = self.inodes.get(&ino).ok_or(libc::ENOENT)?;
            if inode.kind == NodeKind::Symlink && (!is_last || follow_final) {
                if resolve & RESOLVE_NO_SYMLINKS != 0 {
                    return Err(libc::ELOOP);
                }
                if resolve & RESOLVE_BENEATH != 0 && inode.target.starts_with('/') {
                    return Err(libc::EXDEV);
                }
                let mut combined = inode.target.clone();
                for part in &comps[index + 1..] {
                    combined.push('/');
                    combined.push_str(part);
                }
                let target_base = if inode.target.starts_with('/') {
                    "/".to_string()
                } else {
                    Self::path_key(&resolved)
                };
                let (new_comps, escaped) = self.lexical_components(&target_base, &combined)?;
                if resolve & RESOLVE_BENEATH != 0 && escaped {
                    return Err(libc::EXDEV);
                }
                return self.resolve(new_comps, follow_final, resolve, depth + 1);
            }
            resolved = next;
        }
        let ino = *self
            .names
            .get(&Self::path_key(&resolved))
            .ok_or(libc::ENOENT)?;
        Ok((resolved, ino))
    }

    fn resolve_parent(
        &self,
        comps: &[String],
        resolve: u64,
    ) -> Result<(Vec<String>, String, u64), i32> {
        let Some((name, parent_comps)) = comps.split_last() else {
            return Err(libc::EEXIST);
        };
        let (parent_real, parent_ino) = if parent_comps.is_empty() {
            (Vec::new(), self.root_inode())
        } else {
            self.resolve(parent_comps.to_vec(), true, resolve, 0)?
        };
        if self.inodes.get(&parent_ino).map(|inode| inode.kind) != Some(NodeKind::Dir) {
            return Err(libc::ENOTDIR);
        }
        if name.is_empty() || name == "." || name == ".." {
            return Err(libc::EINVAL);
        }
        Ok((parent_real, name.clone(), parent_ino))
    }

    fn new_inode(&mut self, kind: NodeKind, perms: u16, now_us: u64) -> u64 {
        let ino = self.next_inode;
        self.next_inode += 1;
        self.inodes.insert(
            ino,
            Inode {
                kind,
                perms: perms & 0o7777,
                data: Vec::new(),
                target: String::new(),
                xattrs: BTreeMap::new(),
                created_us: now_us,
                modified_us: now_us,
                changed_us: now_us,
                accessed_us: now_us,
            },
        );
        ino
    }

    fn mode_word(inode: &Inode) -> u16 {
        let kind_bits = match inode.kind {
            NodeKind::File => S_IFREG,
            NodeKind::Dir => S_IFDIR,
            NodeKind::Symlink => S_IFLNK,
        };
        kind_bits | inode.perms
    }

    fn path_for_inode(&self, inode: u64) -> Option<String> {
        self.names
            .iter()
            .find_map(|(path, &value)| (value == inode).then(|| path.clone()))
    }

    fn nlink(&self, inode: u64) -> u32 {
        let Some(node) = self.inodes.get(&inode) else {
            return 0;
        };
        match node.kind {
            NodeKind::Dir => {
                let Some(dir) = self.path_for_inode(inode) else {
                    return 0;
                };
                let prefix = if dir == "/" {
                    "/".to_string()
                } else {
                    format!("{dir}/")
                };
                let mut count = 2u32;
                for (path, &child) in &self.names {
                    if let Some(rest) = path.strip_prefix(&prefix) {
                        if !rest.contains('/')
                            && self
                                .inodes
                                .get(&child)
                                .map(|node| node.kind == NodeKind::Dir)
                                .unwrap_or(false)
                        {
                            count += 1;
                        }
                    }
                }
                count
            }
            NodeKind::File | NodeKind::Symlink => {
                self.names.values().filter(|&&value| value == inode).count() as u32
            }
        }
    }

    fn dir_has_children(&self, dir_path: &str) -> bool {
        let prefix = format!("{dir_path}/");
        self.names
            .keys()
            .any(|path| path.starts_with(&prefix) && path.len() > prefix.len())
    }

    /// Resolves a path that must exist (for path-based xattr operations).
    pub(crate) fn resolve_existing(
        &self,
        base: &str,
        path: &str,
        resolve: u64,
    ) -> Result<u64, i32> {
        if resolve & !KNOWN_RESOLVE != 0 {
            return Err(libc::EINVAL);
        }
        let (comps, escaped) = self.lexical_components(base, path)?;
        if resolve & RESOLVE_BENEATH != 0 && escaped {
            return Err(libc::EXDEV);
        }
        self.resolve(comps, true, resolve, 0).map(|(_, ino)| ino)
    }

    /// Returns the canonical path of the first name for `inode`, or `None` for
    /// an unlinked inode. Used to resolve a non-`AT_FDCWD` directory anchor.
    pub(crate) fn directory_path(&self, inode: u64) -> Option<String> {
        self.inodes.get(&inode)?;
        self.path_for_inode(inode)
    }

    pub(crate) fn kind_of(&self, inode: u64) -> Option<NodeKind> {
        self.inodes.get(&inode).map(|inode| inode.kind)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        &mut self,
        base: &str,
        path: &str,
        flags: i32,
        mode: u32,
        resolve: u64,
        now_us: u64,
    ) -> Result<OpenSpec, i32> {
        if resolve & !KNOWN_RESOLVE != 0 {
            return Err(libc::EINVAL);
        }
        let access = match flags & libc::O_ACCMODE {
            libc::O_RDONLY => AccessMode::ReadOnly,
            libc::O_WRONLY => AccessMode::WriteOnly,
            libc::O_RDWR => AccessMode::ReadWrite,
            _ => return Err(libc::EINVAL),
        };
        if resolve & RESOLVE_BENEATH != 0 && resolve & RESOLVE_IN_ROOT == 0 && path.starts_with('/')
        {
            return Err(libc::EXDEV);
        }
        let (comps, escaped) = self.lexical_components(base, path)?;
        if resolve & RESOLVE_BENEATH != 0 && escaped {
            return Err(libc::EXDEV);
        }
        let create = flags & libc::O_CREAT != 0;
        let exclusive = flags & libc::O_EXCL != 0;
        let truncate = flags & libc::O_TRUNC != 0;
        let directory = flags & libc::O_DIRECTORY != 0;
        let append = flags & libc::O_APPEND != 0;

        let ino = match self.resolve(comps.clone(), true, resolve, 0) {
            Ok((_, ino)) => {
                if create && exclusive {
                    return Err(libc::EEXIST);
                }
                let kind = self
                    .inodes
                    .get(&ino)
                    .map(|node| node.kind)
                    .ok_or(libc::ENOENT)?;
                if directory && kind != NodeKind::Dir {
                    return Err(libc::ENOTDIR);
                }
                if kind == NodeKind::Dir && (access != AccessMode::ReadOnly || truncate) {
                    return Err(libc::EISDIR);
                }
                if kind == NodeKind::File && truncate && access.can_write() {
                    let inode = self.inodes.get_mut(&ino).ok_or(libc::ENOENT)?;
                    inode.data.clear();
                    inode.modified_us = now_us;
                    inode.changed_us = now_us;
                }
                ino
            }
            Err(libc::ENOENT) if create => {
                if comps.is_empty() {
                    return Err(libc::EEXIST);
                }
                let (parent_real, name, _parent_ino) = self.resolve_parent(&comps, resolve)?;
                let mut new_comps = parent_real;
                new_comps.push(name);
                let new_path = Self::path_key(&new_comps);
                if self.names.contains_key(&new_path) {
                    // The final name exists (for example a dangling symlink):
                    // report the unresolved target as missing rather than
                    // silently replacing the entry.
                    return Err(libc::ENOENT);
                }
                let ino = self.new_inode(NodeKind::File, mode as u16, now_us);
                self.names.insert(new_path, ino);
                ino
            }
            Err(err) => return Err(err),
        };
        Ok(OpenSpec {
            inode: ino,
            access,
            append,
        })
    }

    pub(crate) fn read(
        &mut self,
        inode: u64,
        offset: u64,
        len: usize,
        now_us: u64,
    ) -> Result<Vec<u8>, i32> {
        let node = self.inodes.get_mut(&inode).ok_or(libc::EBADF)?;
        if node.kind != NodeKind::File {
            return Err(libc::EISDIR);
        }
        node.accessed_us = now_us;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start >= node.data.len() || len == 0 {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(len).min(node.data.len());
        Ok(node.data[start..end].to_vec())
    }

    pub(crate) fn write(
        &mut self,
        inode: u64,
        offset: u64,
        data: &[u8],
        append: bool,
        now_us: u64,
    ) -> Result<usize, i32> {
        let node = self.inodes.get_mut(&inode).ok_or(libc::EBADF)?;
        if node.kind != NodeKind::File {
            return Err(libc::EISDIR);
        }
        let start = if append {
            node.data.len() as u64
        } else {
            offset
        };
        let start = usize::try_from(start).map_err(|_| libc::EFBIG)?;
        let end = start.checked_add(data.len()).ok_or(libc::EFBIG)?;
        if end > node.data.len() {
            node.data.resize(end, 0);
        }
        node.data[start..end].copy_from_slice(data);
        node.modified_us = now_us;
        node.changed_us = now_us;
        Ok(data.len())
    }

    pub(crate) fn truncate(&mut self, inode: u64, len: u64, now_us: u64) -> Result<(), i32> {
        let node = self.inodes.get_mut(&inode).ok_or(libc::EBADF)?;
        if node.kind != NodeKind::File {
            return Err(libc::EISDIR);
        }
        let new_len = usize::try_from(len).map_err(|_| libc::EFBIG)?;
        node.data.resize(new_len, 0);
        node.modified_us = now_us;
        node.changed_us = now_us;
        Ok(())
    }

    pub(crate) fn fallocate(
        &mut self,
        inode: u64,
        offset: u64,
        len: u64,
        mode: i32,
        now_us: u64,
    ) -> Result<(), i32> {
        let node = self.inodes.get_mut(&inode).ok_or(libc::EBADF)?;
        if node.kind != NodeKind::File {
            return Err(libc::EISDIR);
        }
        if len == 0 {
            return Err(libc::EINVAL);
        }
        let end = offset.checked_add(len).ok_or(libc::EFBIG)?;
        if mode == 0 {
            let end_usize = usize::try_from(end).map_err(|_| libc::EFBIG)?;
            if end_usize > node.data.len() {
                node.data.resize(end_usize, 0);
            }
            node.modified_us = now_us;
            node.changed_us = now_us;
            Ok(())
        } else if mode == (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE) {
            let size = node.data.len() as u64;
            if offset < size {
                let zero_end = end.min(size);
                let start = usize::try_from(offset).map_err(|_| libc::EFBIG)?;
                let stop = usize::try_from(zero_end).map_err(|_| libc::EFBIG)?;
                node.data[start..stop].fill(0);
                node.modified_us = now_us;
                node.changed_us = now_us;
            }
            Ok(())
        } else {
            Err(libc::EOPNOTSUPP)
        }
    }

    pub(crate) fn fadvise(&self, inode: u64, advice: i32) -> Result<(), i32> {
        if !self.inodes.contains_key(&inode) {
            return Err(libc::EBADF);
        }
        match advice {
            POSIX_FADV_NORMAL
            | POSIX_FADV_RANDOM
            | POSIX_FADV_SEQUENTIAL
            | POSIX_FADV_WILLNEED
            | POSIX_FADV_DONTNEED
            | POSIX_FADV_NOREUSE => Ok(()),
            _ => Err(libc::EINVAL),
        }
    }

    pub(crate) fn file_len(&self, inode: u64) -> Result<u64, i32> {
        let node = self.inodes.get(&inode).ok_or(libc::EBADF)?;
        if node.kind != NodeKind::File {
            return Err(libc::EISDIR);
        }
        Ok(node.data.len() as u64)
    }

    pub(crate) fn metadata(&self, inode: u64, mask: u32) -> Result<FileMetadata, i32> {
        let node = self.inodes.get(&inode).ok_or(libc::EBADF)?;
        let supported = STATX_BASIC_STATS | STATX_BTIME;
        let mask_out = mask & supported;
        let size = if node.kind == NodeKind::File {
            node.data.len() as u64
        } else {
            0
        };
        let to_parts = |us: u64| -> (i64, u32) {
            ((us / 1_000_000) as i64, ((us % 1_000_000) * 1_000) as u32)
        };
        let blocks = size.div_ceil(512);
        Ok(FileMetadata::from_raw(
            mask_out,
            Self::mode_word(node),
            if mask_out & STATX_SIZE != 0 { size } else { 0 },
            inode,
            self.nlink(inode),
            0,
            0,
            blocks,
            to_parts(node.accessed_us),
            to_parts(node.modified_us),
            to_parts(node.changed_us),
            to_parts(node.created_us),
        ))
    }

    pub(crate) fn unlink(
        &mut self,
        base: &str,
        path: &str,
        flags: i32,
        now_us: u64,
    ) -> Result<(), i32> {
        if flags & !AT_REMOVEDIR != 0 {
            return Err(libc::EINVAL);
        }
        let (comps, _) = self.lexical_components(base, path)?;
        if comps.is_empty() {
            return Err(libc::EBUSY);
        }
        let (parent_real, name, _parent_ino) = self.resolve_parent(&comps, 0)?;
        let mut target_comps = parent_real;
        target_comps.push(name);
        let key = Self::path_key(&target_comps);
        let Some(&ino) = self.names.get(&key) else {
            return Err(libc::ENOENT);
        };
        let node = self.inodes.get(&ino).ok_or(libc::ENOENT)?;
        if flags & AT_REMOVEDIR != 0 {
            if node.kind != NodeKind::Dir {
                return Err(libc::ENOTDIR);
            }
            if self.dir_has_children(&key) {
                return Err(libc::ENOTEMPTY);
            }
        } else if node.kind == NodeKind::Dir {
            return Err(libc::EISDIR);
        }
        let parent_ino = self.parent_inode(&target_comps);
        self.names.remove(&key);
        if let Some(parent) = self.inodes.get_mut(&parent_ino) {
            parent.modified_us = now_us;
            parent.changed_us = now_us;
        }
        Ok(())
    }

    fn parent_inode(&self, comps: &[String]) -> u64 {
        if comps.len() <= 1 {
            return self.root_inode();
        }
        self.names
            .get(&Self::path_key(&comps[..comps.len() - 1]))
            .copied()
            .unwrap_or(ROOT_INODE)
    }

    pub(crate) fn mkdir(
        &mut self,
        base: &str,
        path: &str,
        mode: u32,
        now_us: u64,
    ) -> Result<(), i32> {
        let (comps, _) = self.lexical_components(base, path)?;
        if comps.is_empty() {
            return Err(libc::EEXIST);
        }
        let (parent_real, name, _parent_ino) = self.resolve_parent(&comps, 0)?;
        let mut target = parent_real;
        target.push(name);
        let key = Self::path_key(&target);
        if self.names.contains_key(&key) {
            return Err(libc::EEXIST);
        }
        let ino = self.new_inode(NodeKind::Dir, mode as u16, now_us);
        self.names.insert(key, ino);
        Ok(())
    }

    pub(crate) fn rename(
        &mut self,
        old_base: &str,
        old_path: &str,
        new_base: &str,
        new_path: &str,
        now_us: u64,
    ) -> Result<(), i32> {
        let (old_comps, _) = self.lexical_components(old_base, old_path)?;
        let (new_comps, _) = self.lexical_components(new_base, new_path)?;
        if old_comps.is_empty() || new_comps.is_empty() {
            return Err(libc::EBUSY);
        }
        let (old_parent, old_name, _) = self.resolve_parent(&old_comps, 0)?;
        let (new_parent, new_name, _) = self.resolve_parent(&new_comps, 0)?;
        let mut old_key_comps = old_parent;
        old_key_comps.push(old_name);
        let mut new_key_comps = new_parent;
        new_key_comps.push(new_name);
        let old_key = Self::path_key(&old_key_comps);
        let new_key = Self::path_key(&new_key_comps);
        let Some(&old_ino) = self.names.get(&old_key) else {
            return Err(libc::ENOENT);
        };
        if old_key == new_key {
            return Ok(());
        }
        let old_kind = self
            .inodes
            .get(&old_ino)
            .map(|n| n.kind)
            .ok_or(libc::ENOENT)?;
        if old_kind == NodeKind::Dir && new_key.starts_with(&format!("{old_key}/")) {
            return Err(libc::EINVAL);
        }
        if let Some(&new_ino) = self.names.get(&new_key) {
            if new_ino == old_ino {
                // Two names for the same inode: POSIX rename does nothing.
                return Ok(());
            }
            let new_kind = self
                .inodes
                .get(&new_ino)
                .map(|n| n.kind)
                .ok_or(libc::ENOENT)?;
            match (old_kind, new_kind) {
                (NodeKind::Dir, NodeKind::Dir) => {
                    if self.dir_has_children(&new_key) {
                        return Err(libc::ENOTEMPTY);
                    }
                }
                (NodeKind::Dir, _) => return Err(libc::ENOTDIR),
                (_, NodeKind::Dir) => return Err(libc::EISDIR),
                _ => {}
            }
            self.names.remove(&new_key);
        }
        if old_kind == NodeKind::Dir {
            let old_prefix = format!("{old_key}/");
            let moved: Vec<(String, u64)> = self
                .names
                .range(old_prefix.clone()..)
                .take_while(|(path, _)| path.starts_with(&old_prefix))
                .map(|(path, &ino)| (path.clone(), ino))
                .collect();
            for (path, ino) in moved {
                self.names.remove(&path);
                let suffix = &path[old_key.len()..];
                self.names.insert(format!("{new_key}{suffix}"), ino);
            }
        }
        self.names.remove(&old_key);
        self.names.insert(new_key, old_ino);
        if let Some(node) = self.inodes.get_mut(&old_ino) {
            node.changed_us = now_us;
        }
        Ok(())
    }

    pub(crate) fn link(
        &mut self,
        old_base: &str,
        old_path: &str,
        new_base: &str,
        new_path: &str,
        now_us: u64,
    ) -> Result<(), i32> {
        let (old_comps, _) = self.lexical_components(old_base, old_path)?;
        let (new_comps, _) = self.lexical_components(new_base, new_path)?;
        if old_comps.is_empty() || new_comps.is_empty() {
            return Err(libc::EEXIST);
        }
        // linkat(2) with flags 0 links the source name itself (no symlink
        // following on the final component).
        let (_, old_ino) = self.resolve(old_comps, false, 0, 0)?;
        let kind = self
            .inodes
            .get(&old_ino)
            .map(|n| n.kind)
            .ok_or(libc::ENOENT)?;
        if kind == NodeKind::Dir {
            return Err(libc::EPERM);
        }
        let (new_parent, new_name, _) = self.resolve_parent(&new_comps, 0)?;
        let mut new_key_comps = new_parent;
        new_key_comps.push(new_name);
        let new_key = Self::path_key(&new_key_comps);
        if self.names.contains_key(&new_key) {
            return Err(libc::EEXIST);
        }
        self.names.insert(new_key, old_ino);
        if let Some(node) = self.inodes.get_mut(&old_ino) {
            node.changed_us = now_us;
        }
        Ok(())
    }

    pub(crate) fn symlink(
        &mut self,
        target: &str,
        base: &str,
        linkpath: &str,
        now_us: u64,
    ) -> Result<(), i32> {
        let (comps, _) = self.lexical_components(base, linkpath)?;
        if comps.is_empty() {
            return Err(libc::EEXIST);
        }
        let (parent_real, name, _) = self.resolve_parent(&comps, 0)?;
        let mut target_comps = parent_real;
        target_comps.push(name);
        let key = Self::path_key(&target_comps);
        if self.names.contains_key(&key) {
            return Err(libc::EEXIST);
        }
        let ino = self.new_inode(NodeKind::Symlink, 0o777, now_us);
        if let Some(node) = self.inodes.get_mut(&ino) {
            node.target = target.to_string();
        }
        self.names.insert(key, ino);
        Ok(())
    }

    pub(crate) fn set_xattr(
        &mut self,
        inode: u64,
        name: &str,
        value: &[u8],
        flags: i32,
        now_us: u64,
    ) -> Result<(), i32> {
        if name.is_empty() || flags & !(SIM_XATTR_CREATE | SIM_XATTR_REPLACE) != 0 {
            return Err(libc::EINVAL);
        }
        let node = self.inodes.get_mut(&inode).ok_or(libc::EBADF)?;
        let present = node.xattrs.contains_key(name);
        if flags & SIM_XATTR_CREATE != 0 && present {
            return Err(libc::EEXIST);
        }
        if flags & SIM_XATTR_REPLACE != 0 && !present {
            return Err(libc::ENODATA);
        }
        node.xattrs.insert(name.to_string(), value.to_vec());
        node.changed_us = now_us;
        Ok(())
    }

    pub(crate) fn get_xattr(&self, inode: u64, name: &str, buf_len: usize) -> Result<Vec<u8>, i32> {
        let node = self.inodes.get(&inode).ok_or(libc::EBADF)?;
        let value = node.xattrs.get(name).ok_or(libc::ENODATA)?;
        size_probe_or_copy(value, buf_len)
    }

    pub(crate) fn remove_xattr(&mut self, inode: u64, name: &str, now_us: u64) -> Result<(), i32> {
        let node = self.inodes.get_mut(&inode).ok_or(libc::EBADF)?;
        if node.xattrs.remove(name).is_none() {
            return Err(libc::ENODATA);
        }
        node.changed_us = now_us;
        Ok(())
    }

    pub(crate) fn list_xattr(&self, inode: u64, buf_len: usize) -> Result<Vec<u8>, i32> {
        let node = self.inodes.get(&inode).ok_or(libc::EBADF)?;
        let mut joined = Vec::new();
        for name in node.xattrs.keys() {
            joined.extend_from_slice(name.as_bytes());
            joined.push(0);
        }
        size_probe_or_copy(&joined, buf_len)
    }

    /// Structural invariants for the simulator oracle.
    pub(crate) fn check_invariants(&self) -> Result<(), &'static str> {
        if self.names.get("/") != Some(&ROOT_INODE) {
            return Err("fs_root_missing");
        }
        for (path, ino) in &self.names {
            if !path.starts_with('/') {
                return Err("fs_path_not_absolute");
            }
            if path != "/" {
                for part in path[1..].split('/') {
                    if part.is_empty() || part == "." || part == ".." {
                        return Err("fs_path_unnormalized");
                    }
                }
            }
            if !self.inodes.contains_key(ino) {
                return Err("fs_dangling_name");
            }
        }
        for (ino, node) in &self.inodes {
            if node.kind != NodeKind::File && !node.data.is_empty() {
                return Err("fs_nonfile_data");
            }
            if node.kind != NodeKind::Symlink && !node.target.is_empty() {
                return Err("fs_nonsymlink_target");
            }
            let _ = ino;
        }
        Ok(())
    }
}

fn size_probe_or_copy(value: &[u8], buf_len: usize) -> Result<Vec<u8>, i32> {
    if buf_len == 0 {
        return Ok(vec![0u8; value.len()]);
    }
    if buf_len < value.len() {
        return Err(libc::ERANGE);
    }
    Ok(value.to_vec())
}
