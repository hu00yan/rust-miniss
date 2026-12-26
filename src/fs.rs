//! Async file I/O for miniss.
//!
//! High-level file operations over the runtime's I/O backends: `io_uring` on
//! Linux, and the `mio` readiness backend (`epoll` on Linux, `kqueue` on macOS)
//! elsewhere. See `crate::io` for the per-backend lifecycle rules.
//!
//! ## Copy cost
//!
//! No file path is zero-copy: there is no `O_DIRECT`, no registered buffers and
//! no fixed-file table. Reads cost one kernel copy into a pooled `Buffer`;
//! writes cost one copy from the caller's slice into a `Buffer` plus one
//! kernel copy out. The `mio` backend additionally copies each payload a
//! second time when it hands the write to its thread pool.

use crate::cpu::with_io_state;
use crate::io::{future::IoFuture, CompletionKind, Op, RegisteredDescriptor};
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::io::{AsRawFd, IntoRawFd, RawFd};
use std::path::Path;

/// `fallocate(2)` mode bit: keep the file size unchanged.
pub const FALLOC_FL_KEEP_SIZE: i32 = 0x01;
/// `fallocate(2)` mode bit: deallocate the range (punch a hole).
pub const FALLOC_FL_PUNCH_HOLE: i32 = 0x02;
/// `sync_file_range(2)` flag: wait for writeback of the range before loading it.
pub const SYNC_FILE_RANGE_WAIT_BEFORE: u32 = 1;
/// `sync_file_range(2)` flag: wait for writeback of the range to complete.
pub const SYNC_FILE_RANGE_WAIT_AFTER: u32 = 2;
/// `sync_file_range(2)` flag: queue writeback of the range (dirty pages only).
pub const SYNC_FILE_RANGE_WRITE: u32 = 4;

/// `SPLICE_F_MOVE`: splice hints the kernel to perform a true move
/// rather than a copy (no-op where the kernel cannot move).
pub const SPLICE_F_MOVE: u32 = 0x01;
/// `SPLICE_F_NONBLOCK`: do not block waiting for data on `fd_in`.
pub const SPLICE_F_NONBLOCK: u32 = 0x02;
/// `SPLICE_F_MORE`: advertise that more data is coming (socket targets).
pub const SPLICE_F_MORE: u32 = 0x04;
/// `SPLICE_F_GIFT`: user memory is being donated after the call.
pub const SPLICE_F_GIFT: u32 = 0x08;
/// Upper bound on shards accepted by [`AsyncFile::write_vectored_at`] in one
/// call. Equals POSIX `IOV_MAX` and Linux `UIO_MAXIOV`, so the bound is
/// identical on every backend and kernel instead of backend specific.
pub const IOV_MAX: usize = 1024;
/// `statx(2)` mask bit: file type is present in the snapshot.
pub const STATX_TYPE: u32 = 0x0001;
/// `statx(2)` mask bit: file mode is present in the snapshot.
pub const STATX_MODE: u32 = 0x0002;
/// `statx(2)` mask bit: link count is present in the snapshot.
pub const STATX_NLINK: u32 = 0x0004;
/// `statx(2)` mask bit: user id is present in the snapshot.
pub const STATX_UID: u32 = 0x0008;
/// `statx(2)` mask bit: group id is present in the snapshot.
pub const STATX_GID: u32 = 0x0010;
/// `statx(2)` mask bit: last access time is present in the snapshot.
pub const STATX_ATIME: u32 = 0x0020;
/// `statx(2)` mask bit: last modification time is present in the snapshot.
pub const STATX_MTIME: u32 = 0x0040;
/// `statx(2)` mask bit: last status change time is present in the snapshot.
pub const STATX_CTIME: u32 = 0x0080;
/// `statx(2)` mask bit: inode number is present in the snapshot.
pub const STATX_INO: u32 = 0x0100;
/// `statx(2)` mask bit: file size is present in the snapshot.
pub const STATX_SIZE: u32 = 0x0200;
/// `statx(2)` mask bit: allocated blocks are present in the snapshot.
pub const STATX_BLOCKS: u32 = 0x0400;
/// `statx(2)` mask bit: creation time is present in the snapshot.
pub const STATX_BTIME: u32 = 0x0800;
/// `statx(2)` basic-stats mask: every field of `std::fs::Metadata` plus btime.
pub const STATX_BASIC_STATS: u32 = 0x07ff;
/// `statx(2)` mount id is present in the snapshot.
pub const STATX_MNT_ID: u32 = 0x1000;
/// `posix_fadvise(2)` advice: no special behaviour expected.
pub const POSIX_FADV_NORMAL: i32 = 0;
/// `posix_fadvise(2)` advice: random access pattern expected.
pub const POSIX_FADV_RANDOM: i32 = 1;
/// `posix_fadvise(2)` advice: sequential access pattern expected.
pub const POSIX_FADV_SEQUENTIAL: i32 = 2;
/// `posix_fadvise(2)` advice: data will be needed soon.
pub const POSIX_FADV_WILLNEED: i32 = 3;
/// `posix_fadvise(2)` advice: data will not be needed soon.
pub const POSIX_FADV_DONTNEED: i32 = 4;
/// `posix_fadvise(2)` advice: access pattern is random within the range.
pub const POSIX_FADV_NOREUSE: i32 = 5;
/// `madvise(2)` advice: normal access pattern expected.
pub const MADV_NORMAL: i32 = 0;
/// `madvise(2)` advice: random access pattern expected.
pub const MADV_RANDOM: i32 = 1;
/// `madvise(2)` advice: sequential access pattern expected.
pub const MADV_SEQUENTIAL: i32 = 2;
/// `madvise(2)` advice: access in the near future is likely.
pub const MADV_WILLNEED: i32 = 3;
/// `madvise(2)` advice: access is unlikely (pages may be dropped).
pub const MADV_DONTNEED: i32 = 4;
/// `madvise(2)` advice: data has been used and will not be reused.
pub const MADV_FREE: i32 = 8;
/// `madvise(2)` advice: prevent fall-through to the next VMA.
pub const MADV_NOHUGEPAGE: i32 = 15;
/// `madvise(2)` advice: enable transparent-huge-page use in the range.
pub const MADV_HUGEPAGE: i32 = 14;

/// Asynchronous `madvise(2)` over `[addr, addr + len)`.
///
/// This is a free function, not an `AsyncFile` method: memory advice has
/// no descriptor, so it cannot take a descriptor lease, and it must never
/// be piggy-backed onto a file operation's fd. The range must stay valid
/// and unmoved for the whole call; the caller owns that proof, exactly as
/// with `libc::madvise`.
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `madvise(addr, len, advice)` returns 0 only after the advice is registered (negative errno on failure) | `Ok(())` only after the terminal completion for the same range; an invalid advice word surfaces its kernel error kind instead of being swallowed | io_uring: one `IORING_OP_MADVISE` through the ring (no fd, no lease); mio/epoll: one `madvise` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_madvise_completes_and_validates` |
///
/// Architecture audit: shard-local pending op only; no descriptor lease,
/// no shared state, locks, atomics, runtime creation, blocking calls on
/// the shard thread, or cross-core traffic.
/// `unlinkat(2)` flag: remove a directory (must be empty) instead of a file.
pub const AT_REMOVEDIR: i32 = 0x200;

/// Read-only open access (`O_RDONLY` = 0 on Linux; named here so flag
/// combinations read as words, not numbers).
pub const OPEN_READ_ONLY: i32 = 0o0;
/// Write-only open access (`O_WRONLY`).
pub const OPEN_WRITE_ONLY: i32 = libc::O_WRONLY;
/// Read-write open access (`O_RDWR`).
pub const OPEN_READ_WRITE: i32 = libc::O_RDWR;
/// Create the file if it does not exist (`O_CREAT`); `mode` applies.
pub const OPEN_CREATE: i32 = libc::O_CREAT;
/// Truncate an existing regular file on open (`O_TRUNC`).
pub const OPEN_TRUNCATE: i32 = libc::O_TRUNC;
/// Append writes at end of file (`O_APPEND`).
pub const OPEN_APPEND: i32 = libc::O_APPEND;
/// Always added to every async-open request (see `AsyncFile::open_at`):
/// the `AsyncFile` nonblocking invariant holds from birth regardless
/// of what the caller passed, because every later operation assumes it.
pub(crate) const OPEN_FORCE_NONBLOCK: i32 = libc::O_NONBLOCK;
/// Permissions for an async-open creation, subject to umask (matches
/// `std::fs::File::create`'s 0o666 policy).
pub const OPEN_MODE_DEFAULT: u32 = 0o666;

/// `openat2(2)` resolver flag: block mount-point crossings.
pub const RESOLVE_NO_XDEV: u64 = 0x01;
/// `openat2(2)` resolver flag: block procfs-style magic links.
pub const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
/// `openat2(2)` resolver flag: block traversal through all symlinks.
pub const RESOLVE_NO_SYMLINKS: u64 = 0x04;
/// `openat2(2)` resolver flag: block lexical `..` tricks escaping the dirfd.
pub const RESOLVE_BENEATH: u64 = 0x08;
/// `openat2(2)` resolver flag: treat the dirfd as a fake root.
pub const RESOLVE_IN_ROOT: u64 = 0x10;
/// `openat2(2)` resolver flag: only complete if resolution needs no IO.
pub const RESOLVE_CACHED: u64 = 0x20;

/// Resolver policy for [`AsyncFile::open_at2`]: a mirror of
/// `struct open_how`. `flags` is the open flag word (the `OPEN_*`
/// constants, as `u64`), `mode` applies only with `O_CREAT`, and
/// `resolve` is a `RESOLVE_*` bit word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenHow {
    pub flags: u64,
    pub mode: u64,
    pub resolve: u64,
}

/// Convert a path to the owned NUL-terminated bytes every backend
/// carries. Interior NULs are rejected at the API boundary with
/// `InvalidInput` before anything is submitted.
fn name_cstring(name: &str) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "xattr name contains interior NUL",
        )
    })
}

fn path_cstring(path: &Path) -> io::Result<std::ffi::CString> {
    let bytes = path.as_os_str().as_encoded_bytes();
    std::ffi::CString::new(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))
}

/// Asynchronous `unlinkat(2)`: delete `path` relative to the current
/// working directory (absolute paths ignore the anchor entirely).
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `unlinkat(AT_FDCWD, path, 0)` removes the name before returning; a directory without `AT_REMOVEDIR` is `EISDIR`, a missing name is `ENOENT` | `Ok(())` only after the terminal completion for the same path; the kernel error kind surfaces unchanged | io_uring: one `IORING_OP_UNLINKAT` through the ring (path bytes owned by the pending op); mio/epoll: one `unlinkat` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_unlink_and_mkdir_at`, `test_async_file_path_ops_match_name_model` |
///
/// Architecture audit: shard-local pending op plus owned path bytes
/// only; no descriptor lease (the anchor is `AT_FDCWD`), no shared
/// state, locks, atomics, runtime creation, blocking calls on the
/// shard thread, or cross-core traffic.
pub async fn remove_file_at(path: &Path) -> io::Result<()> {
    let op = Op::UnlinkAt {
        dirfd: libc::AT_FDCWD,
        path: path_cstring(path)?,
        flags: 0,
    };
    run_path_op(op, CompletionKind::UnlinkAt).await
}

/// Asynchronous `unlinkat(AT_REMOVEDIR)`: remove an empty directory.
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `unlinkat(AT_FDCWD, path, AT_REMOVEDIR)` removes the empty directory before returning; a non-empty directory is `ENOTEMPTY` | `Ok(())` only after the terminal completion; the kernel error kind surfaces unchanged | Same shape as [`remove_file_at`] with the `AT_REMOVEDIR` flag word | `test_async_file_unlink_and_mkdir_at` |
///
/// Architecture audit: same as [`remove_file_at`].
pub async fn remove_dir_at(path: &Path) -> io::Result<()> {
    let op = Op::UnlinkAt {
        dirfd: libc::AT_FDCWD,
        path: path_cstring(path)?,
        flags: AT_REMOVEDIR,
    };
    run_path_op(op, CompletionKind::UnlinkAt).await
}

/// Asynchronous `mkdirat(2)`: create `path` as a directory with `mode`
/// permissions (subject to umask) relative to the current working
/// directory.
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `mkdirat(AT_FDCWD, path, mode)` creates the directory before returning; an existing name is `EEXIST` | `Ok(())` only after the terminal completion; the kernel error kind surfaces unchanged | io_uring: one `IORING_OP_MKDIRAT` through the ring (path bytes owned by the pending op); mio/epoll: one `mkdirat` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_unlink_and_mkdir_at` |
///
/// Architecture audit: same as [`remove_file_at`].
pub async fn create_dir_at(path: &Path, mode: u32) -> io::Result<()> {
    let op = Op::MkdirAt {
        dirfd: libc::AT_FDCWD,
        path: path_cstring(path)?,
        mode,
    };
    run_path_op(op, CompletionKind::MkdirAt).await
}

/// Submit a path op and require its exact terminal completion kind.
async fn run_path_op(op: Op, expect: CompletionKind) -> io::Result<()> {
    let token = with_io_state(|state| state.io_backend.submit(op));
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    if std::mem::discriminant(&completion) == std::mem::discriminant(&expect) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unexpected completion kind",
        ))
    }
}

/// Asynchronous `renameat2(AT_FDCWD, old, AT_FDCWD, new, 0)`: move a
/// name, atomically replacing a file destination (directories keep
/// their usual `rename(2)` rules).
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `renameat2` moves the name before returning; a missing source is `ENOENT` | `Ok(())` only after the terminal completion; the kernel error kind surfaces unchanged | io_uring: one `IORING_OP_RENAMEAT` through the ring (both path allocations owned by the pending op); mio/epoll: one `renameat` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_rename_link_symlink_at`, `test_async_file_two_path_ops_match_name_model` |
///
/// Architecture audit: shard-local pending op plus two owned path
/// allocations only; no lease, shared state, locks, atomics, runtime
/// creation, blocking calls on the shard thread, or cross-core traffic.
pub async fn rename_at(oldpath: &Path, newpath: &Path) -> io::Result<()> {
    let op = Op::RenameAt {
        olddirfd: libc::AT_FDCWD,
        oldpath: path_cstring(oldpath)?,
        newdirfd: libc::AT_FDCWD,
        newpath: path_cstring(newpath)?,
    };
    run_path_op(op, CompletionKind::RenameAt).await
}

/// Asynchronous `linkat(AT_FDCWD, old, AT_FDCWD, new, 0)`: create a
/// hard link; the new name shares the source inode and survives its
/// unlink.
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `linkat` creates the second name before returning; an existing destination is `EEXIST` | `Ok(())` only after the terminal completion; the kernel error kind surfaces unchanged | Same shape as [`rename_at`] with `IORING_OP_LINKAT` / thread-pool `linkat` | `test_async_file_rename_link_symlink_at`, `test_async_file_two_path_ops_match_name_model` |
///
/// Architecture audit: same as [`rename_at`].
pub async fn hard_link_at(oldpath: &Path, newpath: &Path) -> io::Result<()> {
    let op = Op::LinkAt {
        olddirfd: libc::AT_FDCWD,
        oldpath: path_cstring(oldpath)?,
        newdirfd: libc::AT_FDCWD,
        newpath: path_cstring(newpath)?,
    };
    run_path_op(op, CompletionKind::LinkAt).await
}

/// Asynchronous `symlinkat(target, AT_FDCWD, linkpath)`: create a
/// symbolic link whose contents are exactly `target`'s bytes (never
/// resolved or validated here).
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `symlinkat` stores the target bytes and returns; the referent need not exist | `Ok(())` only after the terminal completion; `read_link` returns the stored bytes unchanged | Same shape as [`rename_at`] with `IORING_OP_SYMLINKAT` / thread-pool `symlinkat` | `test_async_file_rename_link_symlink_at` |
///
/// Architecture audit: same as [`rename_at`].
pub async fn sym_link_at(target: &Path, linkpath: &Path) -> io::Result<()> {
    let op = Op::SymlinkAt {
        target: path_cstring(target)?,
        newdirfd: libc::AT_FDCWD,
        linkpath: path_cstring(linkpath)?,
    };
    run_path_op(op, CompletionKind::SymlinkAt).await
}

/// Asynchronous `setxattr(2)`: set `name` to `value` on the file at
/// `path`, following symlinks (the syscall resolves the final
/// component; `lsetxattr` is not exposed). `flags` is a raw xattr
/// flag word (`XATTR_CREATE`/`XATTR_REPLACE`); 0 is the common case.
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `setxattr` stores the value on the resolved target before returning; a missing path is `ENOENT` | `Ok(())` only after the terminal completion; path/name/value copies ride the pending op; kernel errno surfaces unchanged | io_uring: one `IORING_OP_SETXATTR` through the ring; mio/epoll: one `setxattr` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_path_xattr_round_trip` |
///
/// Architecture audit: shard-local pending op plus owned
/// path/name/value allocations only; no descriptor lease (no
/// caller-owned descriptor exists), no shared state, locks, atomics,
/// runtime creation, blocking calls on the shard thread, or cross-core
/// traffic.
pub async fn set_xattr_at(path: &Path, name: &str, value: &[u8], flags: i32) -> io::Result<()> {
    let op = Op::SetXattrAt {
        path: path_cstring(path)?,
        name: name_cstring(name)?,
        value: value.to_vec(),
        flags,
    };
    let token = with_io_state(|state| state.io_backend.submit(op));
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    match completion {
        CompletionKind::SetXattr => Ok(()),
        other => Err(io::Error::other(format!(
            "set_xattr_at completed with a foreign completion kind: {other:?}"
        ))),
    }
}

/// Asynchronous `getxattr(2)`: read `name` from the file at `path`,
/// following symlinks. `buf_len == 0` is the size probe (the returned
/// vector's length is the required size). An absent attribute is
/// `ENODATA(61)`; an absent path is `ENOENT(2)` — the two stay
/// distinguishable (measured VM probe). An undersized buffer is
/// `ERANGE(34)`.
///
/// Semantics mapping (AGENTS.md MUST #10):
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
/// |---|---|---|---|
/// | `getxattr` copies the value into the caller's buffer before returning | `Ok(Vec<u8>)` carrying the copied-out value only after the terminal completion; `buf_len == 0` returns a zero-filled vector of the required length; `ENODATA`/`ENOENT`/`ERANGE` surface unchanged | io_uring: one `IORING_OP_GETXATTR` with a backend-owned buffer (boxed before the SQE); mio/epoll: one `getxattr` on the file thread pool; macOS: `ErrorKind::Unsupported` | `test_async_file_path_xattr_round_trip` |
///
/// Architecture audit: same shard-local pending-op shape as
/// `set_xattr_at`; the result buffer is backend-owned until terminal.
pub async fn get_xattr_at(path: &Path, name: &str, buf_len: usize) -> io::Result<Vec<u8>> {
    let op = Op::GetXattrAt {
        path: path_cstring(path)?,
        name: name_cstring(name)?,
        buf_len,
    };
    let token = with_io_state(|state| state.io_backend.submit(op));
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    match completion {
        CompletionKind::GetXattr { value } => Ok(value),
        other => Err(io::Error::other(format!(
            "get_xattr_at completed with a foreign completion kind: {other:?}"
        ))),
    }
}

/// The four `siginfo_t` fields a `waitid` caller consumes, copied
/// out of backend-owned kernel storage at the terminal completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitIdInfo {
    pub signo: i32,
    pub code: i32,
    pub status: i32,
    pub pid: i32,
}

/// Wait for the process named by `pidfd` (`waitid(P_PIDFD, ...)`).
///
/// Semantics mapping:
///
/// | source semantics | miniss semantics | blocking/wait difference | pinning test |
/// |---|---|---|---|
/// | `waitid(P_PIDFD, fd, infop, options)` blocks until a state change | `wait_pidfd` submits one `Op::WaitId`; the pidfd rides the primary lease and the kernel fills backend-owned `siginfo_t` storage | never blocks the shard thread; the wait completes as a normal completion | `test_async_file_wait_pidfd_reports_exit_status` |
///
/// Architecture audit: one leased op on the existing shard backend;
/// the `siginfo_t` storage is a boxed pending-op field owned by the
/// slab slot (no heap sharing, no cross-core traffic, no locks or
/// atomics, no runtime creation).
pub async fn wait_pidfd(pidfd: &AsyncFile, options: i32) -> io::Result<WaitIdInfo> {
    let op = Op::WaitId {
        fd: pidfd.descriptor.as_raw_fd(),
        options,
    };
    let token = with_io_state(|state| {
        state
            .io_backend
            .submit_with_descriptor(op, pidfd.descriptor.lease())
    });
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    match completion {
        CompletionKind::WaitId {
            signo,
            code,
            status,
            pid,
        } => Ok(WaitIdInfo {
            signo,
            code,
            status,
            pid,
        }),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unexpected completion kind",
        )),
    }
}

/// futex2 size flag: 8-bit futex word.
pub const FUTEX_SIZE_U8: u32 = 0x00;
/// futex2 size flag: 16-bit futex word.
pub const FUTEX_SIZE_U16: u32 = 0x01;
/// futex2 size flag: 32-bit futex word (the only form the epoll
/// backend bridges; io_uring accepts the others natively).
pub const FUTEX_SIZE_U32: u32 = 0x02;
/// futex2 size flag: 64-bit futex word.
pub const FUTEX_SIZE_U64: u32 = 0x03;
/// futex2 flag: private futex (within one process).
pub const FUTEX_PRIVATE: u32 = 0x80;
/// futex2 flag: realtime-clock absolute timeout (reserved; the
/// current ops carry no timeout operand).
pub const FUTEX_REALTIME: u32 = 0x04;

/// Wait on the futex word at `addr` while it still equals `val`
/// (futex2 form; `IORING_OP_FUTEX_WAIT`).
///
/// # Safety contract
/// `addr` must point at shared memory that stays valid and unmoved
/// until the completion returns, and must be 4-byte aligned for the
/// U32 form. The memory is typically a futex word shared with other
/// threads or processes; the caller's proof obligation matches the
/// raw `futex2` syscall.
///
/// Semantics mapping:
///
/// | source semantics | miniss semantics | blocking/wait difference | pinning test |
/// |---|---|---|---|
/// | `futex2(WAIT)` blocks the calling thread until woken or the value changes | `futex_wait` submits one `Op::FutexWait` with no descriptor and no lease; the shard thread never blocks | the wait completes as a normal completion; a value mismatch errors immediately (epoll bridge: `WouldBlock`; io_uring futex precheck: `InvalidInput`) | `test_async_file_futex_wait_wake_roundtrip` |
///
/// Architecture audit: one fd-less op on the existing shard backend;
/// no shared state, locks, atomics, runtime creation, blocking calls
/// on the shard thread, or cross-core traffic added.
pub async fn futex_wait(addr: *const u32, val: u32, mask: u64, futex_flags: u32) -> io::Result<()> {
    let op = Op::FutexWait {
        addr: addr as usize,
        val: val as u64,
        mask,
        futex_flags,
    };
    let token = with_io_state(|state| state.io_backend.submit(op));
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    match completion {
        CompletionKind::FutexWait => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unexpected completion kind",
        )),
    }
}

/// Wake up to `val` waiters on the futex word at `addr` whose bitset
/// intersects `mask`; returns how many were woken.
///
/// Semantics mapping:
///
/// | source semantics | miniss semantics | blocking/wait difference | pinning test |
/// |---|---|---|---|
/// | `futex2(WAKE)` returns the number of waiters woken | `futex_wake` submits one `Op::FutexWake` (no descriptor, no lease) and returns the woken count from the terminal completion | never blocks the shard thread | `test_async_file_futex_wait_wake_roundtrip` |
///
/// Architecture audit: same shape as [`futex_wait`].
pub async fn futex_wake(
    addr: *const u32,
    val: u32,
    mask: u64,
    futex_flags: u32,
) -> io::Result<usize> {
    let op = Op::FutexWake {
        addr: addr as usize,
        val: val as u64,
        mask,
        futex_flags,
    };
    let token = with_io_state(|state| state.io_backend.submit(op));
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    match completion {
        CompletionKind::FutexWake { woken } => Ok(woken),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unexpected completion kind",
        )),
    }
}

/// One `futex_waitv` arm: a futex word address, the expected value,
/// and futex2 flags (`FUTEX_SIZE_*`/`FUTEX_PRIVATE`).
#[derive(Debug, Clone, Copy)]
pub struct FutexWaitVEntry {
    pub addr: *const u32,
    pub val: u32,
    pub futex_flags: u32,
}

/// Wait on several futex words at once; returns the index of the
/// woken entry (`IORING_OP_FUTEX_WAITV`).
///
/// # Safety contract
/// Each `addr` must point at shared memory that stays valid and
/// unmoved until the completion returns, 4-byte aligned for the U32
/// form. Entries are copied into backend-owned storage at submit;
/// the caller's slice need not outlive the call, but the pointed-to
/// words must.
///
/// Semantics mapping:
///
/// | source semantics | miniss semantics | blocking/wait difference | pinning test |
/// |---|---|---|---|
/// | `futex_waitv` blocks until one entry's value changes or a wake arrives | `futex_waitv` submits one `Op::FutexWaitV` with backend-owned transcoded entries; the shard thread never blocks | the wait completes as a normal completion carrying the woken index | `test_async_file_futex_waitv_reports_woken_index` |
///
/// Architecture audit: one fd-less op on the existing shard backend;
/// no shared state, locks, atomics, runtime creation, blocking calls
/// on the shard thread, or cross-core traffic added.
pub async fn futex_waitv(entries: &[FutexWaitVEntry]) -> io::Result<usize> {
    let op = Op::FutexWaitV {
        entries: entries
            .iter()
            .map(|e| crate::io::FutexWaitVEntry {
                addr: e.addr as usize,
                val: e.val as u64,
                futex_flags: e.futex_flags,
            })
            .collect(),
    };
    let token = with_io_state(|state| state.io_backend.submit(op));
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    match completion {
        CompletionKind::FutexWaitV { index } => Ok(index),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unexpected completion kind",
        )),
    }
}

/// Kernel-side relative timeout (`IORING_OP_TIMEOUT`): resolves with
/// the kernel `ETIME` error (`raw_os_error() == Some(ETIME)`,
/// `ErrorKind::TimedOut` on the io_uring leg) once `duration` elapses.
///
/// This is the kernel-backed sibling of [`crate::timer::sleep`]: the
/// timer wheel schedules a waker on the shard, while this op asks the
/// kernel ring for a timed completion. Prefer the wheel for ordinary
/// sleeps; reach for this form when the wait must ride the I/O ring
/// itself (e.g. a timed park alongside other completions).
///
/// Semantics mapping:
///
/// | source semantics | miniss semantics | blocking/wait difference | pinning test |
/// |---|---|---|---|
/// | `IORING_OP_TIMEOUT` completes with `-ETIME` when the interval expires | `kernel_timeout` submits one `Op::KernelTimeout` (no descriptor, no lease; the timespec rides the pending op) and surfaces the `ETIME` error unchanged | io_uring: one ring TIMEOUT SQE; epoll: one shard-local deadline entry (no thread sleeps for the timeout; the shard's poll wait is shortened to the deadline), never the shard thread; both report the identical `ETIME` shape. macOS: `Unsupported` | `test_async_file_kernel_timeout_fires_and_linked_read_cancels` |
///
/// The linked form (`IORING_OP_LINK_TIMEOUT`) gets no public op: the
/// timed-cancel promise it would express is already provided by
/// dropping/cancelling the raced operation's token, on both backends.
///
/// Architecture audit: one fd-less op on the existing shard backend;
/// boxed timespec in the pending op only; no shared state, locks,
/// atomics, runtime creation, blocking calls on the shard thread, or
/// cross-core traffic added.
pub async fn kernel_timeout(duration: std::time::Duration) -> io::Result<()> {
    let op = Op::KernelTimeout { duration };
    let token = with_io_state(|state| state.io_backend.submit(op));
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    match completion {
        CompletionKind::KernelTimeout => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unexpected completion kind",
        )),
    }
}

pub async fn advise_memory(addr: usize, len: usize, advice: i32) -> io::Result<()> {
    let op = Op::Madvise { addr, len, advice };
    let token = with_io_state(|state| state.io_backend.submit(op));
    let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
    match completion {
        CompletionKind::Madvise => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unexpected completion kind",
        )),
    }
}

/// Owned `statx(2)` snapshot returned by [`AsyncFile::metadata`].
/// Fields that the kernel did not report are zero; consult `mask` before
/// trusting a field. Mirrors the `libc::statx` basic-stats shape without
/// exposing the raw C struct across the public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMetadata {
    mask: u32,
    mode: u16,
    size: u64,
    inode: u64,
    nlink: u32,
    uid: u32,
    gid: u32,
    blocks: u64,
    atime: (i64, u32),
    mtime: (i64, u32),
    ctime: (i64, u32),
    btime: (i64, u32),
}

impl FileMetadata {
    /// Which fields the kernel actually filled (a [`STATX_*`] bitmask).
    pub fn mask(&self) -> u32 {
        self.mask
    }
    /// Raw `st_mode` word (file type in `0o170000`, permissions below).
    pub fn mode(&self) -> u16 {
        self.mode
    }
    /// File size in bytes when [`STATX_SIZE`] is set, else `0`.
    pub fn size(&self) -> u64 {
        self.size
    }
    /// Inode number when [`STATX_INO`] is set, else `0`.
    pub fn inode(&self) -> u64 {
        self.inode
    }
    /// Hard-link count when [`STATX_NLINK`] is set, else `0`.
    pub fn nlink(&self) -> u32 {
        self.nlink
    }
    /// Owner user id when [`STATX_UID`] is set, else `0`.
    pub fn uid(&self) -> u32 {
        self.uid
    }
    /// Owner group id when [`STATX_GID`] is set, else `0`.
    pub fn gid(&self) -> u32 {
        self.gid
    }
    /// Allocated 512-byte blocks when [`STATX_BLOCKS`] is set, else `0`.
    pub fn blocks(&self) -> u64 {
        self.blocks
    }
    /// `(sec, nsec)` access time when [`STATX_ATIME`] is set.
    pub fn atime(&self) -> (i64, u32) {
        self.atime
    }
    /// `(sec, nsec)` modification time when [`STATX_MTIME`] is set.
    pub fn mtime(&self) -> (i64, u32) {
        self.mtime
    }
    /// `(sec, nsec)` status-change time when [`STATX_CTIME`] is set.
    pub fn ctime(&self) -> (i64, u32) {
        self.ctime
    }
    /// `(sec, nsec)` creation time when [`STATX_BTIME`] is set.
    pub fn btime(&self) -> (i64, u32) {
        self.btime
    }
    /// True when the mode word names a regular file.
    pub fn is_file(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }
    /// True when the mode word names a directory.
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }

    /// Decode one kernel-filled snapshot. Crate-private: only the two
    /// backends construct snapshots, from their own kernel buffer.
    #[allow(clippy::too_many_arguments, dead_code)]
    pub(crate) fn from_raw(
        mask: u32,
        mode: u16,
        size: u64,
        inode: u64,
        nlink: u32,
        uid: u32,
        gid: u32,
        blocks: u64,
        atime: (i64, u32),
        mtime: (i64, u32),
        ctime: (i64, u32),
        btime: (i64, u32),
    ) -> Self {
        Self {
            mask,
            mode,
            size,
            inode,
            nlink,
            uid,
            gid,
            blocks,
            atime,
            mtime,
            ctime,
            btime,
        }
    }
}

/// An asynchronous file handle.
///
/// The descriptor is held as a [`RegisteredDescriptor`] (the same
/// `DescriptorLease<DescriptorOpen>` shape as `AsyncTcpStream` and
/// `AsyncUdpSocket`): every operation leases from it via
/// `submit_with_descriptor`, so no per-operation `dup`/`close` is needed on
/// either backend and a drop during flight cannot recycle the descriptor
/// identity out from under a queued op.
///
/// # Platform Support
///
/// - Linux with an io_uring-capable kernel: io_uring (asynchronous, one kernel
///   copy per operation — not zero-copy).
/// - Linux and macOS otherwise: the `mio` readiness backend, which offloads
///   reads, writes, `sync_all`, `sync_data`, `allocate`, `punch_hole` and
///   `sync_file_range` to its thread pool. Flushes of
///   one file requested in the same shard round share a single syscall (see
///   `crate::io::mio_poll`).
///
/// # Architecture audit
///
/// Change adds no shared state, locks, atomics, runtime creation, blocking
/// calls, or cross-core traffic: the lease replaces the `std::fs::File` field
/// one-to-one, and operations submit through the existing shard-local backend
/// path.
#[derive(Debug)]
pub struct AsyncFile {
    descriptor: RegisteredDescriptor,
}

impl AsyncFile {
    /// Asynchronous open (`openat(2)` / `IORING_OP_OPENAT`): completes
    /// when the descriptor exists; the returned `AsyncFile` owns it
    /// outright and is nonblocking from birth.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `openat` returns a descriptor or a kernel error (`ENOENT` without `O_CREAT`) | `Ok(file)` only after the terminal completion; the kernel error kind surfaces unchanged; `O_NONBLOCK` is force-added whatever the caller passed (the `AsyncFile` invariant), and `OPEN_CREATE` files get `OPEN_MODE_DEFAULT` subject to umask | io_uring: one `IORING_OP_OPENAT` through the ring (path allocation owned by the pending op); mio/epoll: one `openat` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_open_at_round_trips`, `test_async_file_open_at_matches_reference_model` |
    ///
    /// Architecture audit: shard-local pending op plus one owned path
    /// allocation; the new descriptor is born inside the completion and
    /// moved straight into the caller's `RegisteredDescriptor` — no
    /// backend registry, shared state, locks, atomics, runtime creation,
    /// blocking calls on the shard thread, or cross-core traffic.
    pub async fn open_at<P: AsRef<Path>>(path: P, flags: i32) -> io::Result<Self> {
        let op = Op::OpenAt {
            dirfd: libc::AT_FDCWD,
            path: path_cstring(path.as_ref())?,
            flags: flags | OPEN_FORCE_NONBLOCK,
            mode: OPEN_MODE_DEFAULT,
        };
        let token = with_io_state(|state| state.io_backend.submit(op));
        let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
        let fd = match completion {
            CompletionKind::OpenAt { fd } => fd,
            other => {
                return Err(io::Error::other(format!(
                    "open_at completed with a foreign completion kind: {other:?}"
                )))
            }
        };
        // SAFETY (fs.rs side): `fd` was just produced by the backend
        // open; wrapping it as a `std::fs::File` transfers its single
        // ownership to the `RegisteredDescriptor` below. The blocking
        // flag setup happens on the already-owned descriptor (a
        // single fcntl pair) — the open itself was entirely async.
        let file = {
            use std::os::fd::{FromRawFd, IntoRawFd};
            // SAFETY: documented just above.
            let file = unsafe { std::fs::File::from_raw_fd(fd.into_raw_fd()) };
            Self::set_nonblocking(&file)?;
            file
        };
        Ok(Self::from_nonblocking(file))
    }

    /// Opens an existing file in read-only mode.
    /// Asynchronous `openat2(2)` (`IORING_OP_OPENAT2`): like
    /// [`open_at`](Self::open_at), but the `how` word adds resolver
    /// policy (`RESOLVE_*`) to the usual flag/mode pair. The
    /// nonblocking invariant is force-added to `how.flags` exactly
    /// as in `open_at`.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `openat2` resolves the path under `resolve` policy then opens, or fails with the kernel error (`ELOOP` under `RESOLVE_NO_SYMLINKS`) | `Ok(file)` only after the terminal completion; `how` is copied into the pending op per backend; the error kind surfaces unchanged | io_uring: one `IORING_OP_OPENAT2` through the ring (path + how owned by the pending op); mio/epoll: one `openat2` syscall on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_open_at2_resolve_guards` |
    ///
    /// Architecture audit: shard-local pending op plus owned path/how
    /// allocations; the new descriptor is born inside the completion
    /// and moved straight into the caller's `RegisteredDescriptor` —
    /// no backend registry, shared state, locks, atomics, runtime
    /// creation, blocking calls on the shard thread, or cross-core traffic.
    pub async fn open_at2<P: AsRef<Path>>(path: P, how: OpenHow) -> io::Result<Self> {
        let op = Op::OpenAt2 {
            dirfd: libc::AT_FDCWD,
            path: path_cstring(path.as_ref())?,
            how: crate::io::BackendOpenHow {
                flags: how.flags | OPEN_FORCE_NONBLOCK as u64,
                mode: how.mode,
                resolve: how.resolve,
            },
        };
        let token = with_io_state(|state| state.io_backend.submit(op));
        let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
        let fd = match completion {
            CompletionKind::OpenAt2 { fd } => fd,
            other => {
                return Err(io::Error::other(format!(
                    "open_at2 completed with a foreign completion kind: {other:?}"
                )))
            }
        };
        let file = {
            use std::os::fd::{FromRawFd, IntoRawFd};
            // SAFETY: `fd` was just produced by the backend open; wrapping
            // it as a `std::fs::File` transfers its single ownership to
            // the `RegisteredDescriptor` below (same shape as `open_at`).
            let file = unsafe { std::fs::File::from_raw_fd(fd.into_raw_fd()) };
            Self::set_nonblocking(&file)?;
            file
        };
        Ok(Self::from_nonblocking(file))
    }

    /// Asynchronous `pipe2(2)` (`IORING_OP_PIPE`): creates a connected
    /// pipe pair in one backend operation and returns both ends as
    /// `AsyncFile`s (read end first), each nonblocking from birth.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `pipe2` creates both ends before returning, or fails with the kernel error | `Ok((reader, writer))` only after the terminal completion; both descriptors are born inside the completion and wrapped immediately; `O_NONBLOCK|O_CLOEXEC` are forced on both ends (the `AsyncFile` invariant) | io_uring: one `IORING_OP_PIPE` through the ring (the two-fd array is owned by the pending op); mio/epoll: one `pipe2` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_pipe_round_trip` |
    ///
    /// Architecture audit: shard-local pending op plus one owned two-fd
    /// array; no backend registry, shared state, locks, atomics, runtime
    /// creation, blocking calls on the shard thread, or cross-core traffic.
    pub async fn pipe() -> io::Result<(Self, Self)> {
        let op = Op::Pipe {
            flags: (libc::O_NONBLOCK | libc::O_CLOEXEC) as u32,
        };
        let token = with_io_state(|state| state.io_backend.submit(op));
        let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
        let (read_fd, write_fd) = match completion {
            CompletionKind::Pipe { read, write } => (read, write),
            other => {
                return Err(io::Error::other(format!(
                    "pipe completed with a foreign completion kind: {other:?}"
                )))
            }
        };
        use std::os::fd::{FromRawFd, IntoRawFd};
        // SAFETY: each `fd` was just produced by the backend pipe;
        // wrapping it as a `std::fs::File` transfers its single
        // ownership to the `RegisteredDescriptor` below (same shape
        // as `open_at`).
        let read_file = unsafe { std::fs::File::from_raw_fd(read_fd.into_raw_fd()) };
        Self::set_nonblocking(&read_file)?;
        // SAFETY: `write_fd` was just produced by the backend pipe;
        // wrapping it transfers its single ownership to the
        // `RegisteredDescriptor` below (same shape as `read_fd`).
        let write_file = unsafe { std::fs::File::from_raw_fd(write_fd.into_raw_fd()) };
        Self::set_nonblocking(&write_file)?;
        Ok((
            Self::from_nonblocking(read_file),
            Self::from_nonblocking(write_file),
        ))
    }

    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let file = std::fs::File::open(path)?;
        Self::set_nonblocking(&file)?;
        Ok(Self::from_nonblocking(file))
    }

    /// Creates (or truncates) a file.
    pub fn create<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let file = std::fs::File::create(path)?;
        Self::set_nonblocking(&file)?;
        Ok(Self::from_nonblocking(file))
    }

    /// Wraps an existing [`std::fs::File`] into an [`AsyncFile`].
    pub fn from_std(file: std::fs::File) -> io::Result<Self> {
        Self::set_nonblocking(&file)?;
        Ok(Self::from_nonblocking(file))
    }

    fn from_nonblocking(file: std::fs::File) -> Self {
        Self {
            descriptor: RegisteredDescriptor::from_owned(OwnedFd::from(file)),
        }
    }

    fn set_nonblocking(file: &std::fs::File) -> io::Result<()> {
        let fd = file.as_raw_fd();
        let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(io::Error::other)?;
        let flags = OFlag::from_bits_truncate(flags);
        fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).map_err(io::Error::other)?;
        Ok(())
    }

    /// Submits `op` and maps the terminal completion through `expect`.
    ///
    /// The operation is leased against this file's registered descriptor, so
    /// both backends track it by lease instead of re-duplicating the fd.
    async fn run<T>(
        &self,
        op: Op,
        expect: impl FnOnce(CompletionKind) -> Option<T>,
    ) -> io::Result<T> {
        let token = with_io_state(|state| {
            state
                .io_backend
                .submit_with_descriptor(op, self.descriptor.lease())
        });
        let completion = IoFuture::new(token).await.map_err(io::Error::from)?;
        expect(completion)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Unexpected completion kind"))
    }

    /// Reads at most `len` bytes starting at `offset`.
    ///
    /// The borrowed shape: allocates a buffer. For zero-allocation loops,
    /// prefer [`AsyncFile::read_rent_at`].
    pub async fn read_at(
        &self,
        offset: u64,
        len: usize,
    ) -> io::Result<(usize, crate::buffer::Buffer)> {
        let buf = crate::buffer::Buffer::new_aligned_uninitialized(len, 4096);
        self.read_rent_at(offset, buf).await
    }

    /// Reads into `buffer` at `offset`, returning the bytes read and the
    /// caller's buffer back.
    ///
    /// The file-side mirror of `AsyncTcpStream::read_rent` and
    /// `AsyncFile::write_rent_at`: the caller hands over an owned buffer
    /// ([`crate::buffer::RentBuffer`]), the runtime writes directly into it,
    /// and the exact same buffer allocation comes back without heap allocations.
    pub async fn read_rent_at<T>(&self, offset: u64, buffer: T) -> io::Result<(usize, T)>
    where
        T: crate::buffer::RentBuffer,
    {
        let op = Op::ReadFile {
            fd: self.descriptor.as_raw_fd(),
            offset,
            buffer: buffer.into(),
        };
        self.run(op, |completion| match completion {
            CompletionKind::ReadFile { bytes_read, data } => Some((bytes_read, T::from(data))),
            _ => None,
        })
        .await
    }

    /// Writes `data` at `offset`, returning the bytes written and the caller's
    /// buffer.
    ///
    /// The file-side mirror of `AsyncTcpStream::write_rent` and
    /// `AsyncUdpSocket::send_to_rent`: the caller hands over an owned buffer
    /// ([`crate::buffer::RentBuffer`] — `Buffer`, `Vec<u8>` or `Box<[u8]>`), the
    /// runtime owns it until the kernel is done, and the same allocation comes
    /// back on both backends. On the readiness backend the buffer travels
    /// owned through the file thread pool and returns with the completion; no
    /// copy is involved. The write is a single `pwrite(2)`: a short write is
    /// reported through the returned byte count with the cursor un-advanced,
    /// and retrying the remainder is the caller's job (unlike
    /// `AsyncTcpStream::write_all_rent`, which loops internally).
    pub async fn write_rent_at<T>(&self, offset: u64, data: T) -> io::Result<(usize, T)>
    where
        T: crate::buffer::RentBuffer,
    {
        let op = Op::WriteFile {
            fd: self.descriptor.as_raw_fd(),
            offset,
            data: data.into(),
        };
        self.run(op, |completion| match completion {
            CompletionKind::WriteFile {
                bytes_written,
                data,
            } => Some((bytes_written, T::from(data))),
            _ => None,
        })
        .await
    }

    /// Writes `buf` at `offset`, returning the bytes actually written.
    ///
    /// The borrowed shape: `buf` is copied into a pooled buffer, which is what
    /// the queueing needs. Use [`AsyncFile::write_rent_at`] to keep the
    /// allocation.
    pub async fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let (bytes_written, _) = self
            .write_rent_at(offset, crate::buffer::Buffer::from_slice(buf))
            .await?;
        Ok(bytes_written)
    }

    /// Writes `shards` in order at `offset` as one positioned vectored
    /// write, returning the bytes written.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `pwritev(fd, iov, count, off)` returns a prefix byte count, or -1 with errno | `Ok(bytes_written)` only after the terminal completion, with the count never exceeding the shard total; an empty shard list is `InvalidInput` before submit (the kernel returns `EINVAL` for a zero iovec count on both backends, so the boundary rejects it identically instead) | io_uring: one `IORING_OP_WRITEV` through the ring; mio/epoll: one `pwritev` on the file thread pool, never the shard thread | `test_async_file_write_vectored_at_writes_shards_in_order`, `test_async_file_positioned_writes_match_reference_model` |
    ///
    /// A short write is reported through the returned count and retrying
    /// the remainder is the caller's job, exactly as in
    /// [`AsyncFile::write_rent_at`]. More than [`IOV_MAX`] shards, or a
    /// shard total above `i32::MAX`, is rejected with `InvalidInput`
    /// before any byte lands, identically on every backend.
    ///
    /// Architecture audit: shard-local pending op plus descriptor lease
    /// only; no shared state, locks, atomics, runtime creation, blocking
    /// calls on the shard thread, or cross-core traffic.
    pub async fn write_vectored_at(
        &self,
        offset: u64,
        shards: Vec<crate::buffer::Buffer>,
    ) -> io::Result<usize> {
        if shards.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write_vectored_at requires at least one shard",
            ));
        }
        if shards.len() > IOV_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write_vectored_at shard count exceeds IOV_MAX",
            ));
        }
        let total: usize = shards.iter().map(crate::buffer::Buffer::len).sum();
        if total > i32::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write_vectored_at shard total exceeds i32::MAX",
            ));
        }
        let op = Op::WriteVectored {
            fd: self.descriptor.as_raw_fd(),
            offset,
            shards: shards.into_iter().collect(),
        };
        self.run(op, |completion| match completion {
            CompletionKind::WriteVectored { bytes_written, .. } => Some(bytes_written),
            _ => None,
        })
        .await
    }

    /// Asynchronous `fsync(2)`: data plus metadata.
    pub async fn sync_all(&self) -> io::Result<()> {
        let op = Op::Fsync {
            fd: self.descriptor.as_raw_fd(),
        };
        self.run(op, |completion| match completion {
            CompletionKind::Fsync => Some(()),
            _ => None,
        })
        .await
    }

    /// Asynchronous `fdatasync(2)`: data plus the metadata needed to read it
    /// back (size, extents), but not `mtime` and friends.
    ///
    /// Prefer this over [`AsyncFile::sync_all`] when modification time need not
    /// be durable: it is strictly less work for the storage stack. On the
    /// readiness backend it shares one group-commit round with concurrent
    /// flushes of the same file, and a round containing an `fsync` caller
    /// performs the stronger flush for everyone.
    pub async fn sync_data(&self) -> io::Result<()> {
        let op = Op::Fdatasync {
            fd: self.descriptor.as_raw_fd(),
        };
        self.run(op, |completion| match completion {
            CompletionKind::Fdatasync => Some(()),
            _ => None,
        })
        .await
    }

    /// Allocates `len` bytes of disk space starting at `offset`
    /// (`fallocate(2)` with mode 0): the file grows if the range extends past
    /// its current end, and the allocated bytes read back as zeros.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `fallocate(fd, 0, off, len)` returns 0 only after allocation | `Ok(())` only after the terminal completion for the same range | io_uring: completes through the ring; mio/epoll: runs on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_fallocate_allocate_and_punch_hole` |
    ///
    /// Architecture audit: shard-local pending op + descriptor lease only;
    /// no shared state, locks, atomics, runtime creation, blocking calls on
    /// the shard thread, or cross-core traffic.
    pub async fn allocate(&self, offset: u64, len: u64) -> io::Result<()> {
        self.fallocate_mode(offset, len, 0).await
    }

    /// Deallocates the range `[offset, offset + len)`, turning it into a
    /// hole that reads back as zeros, without changing the file size
    /// (`fallocate(2)` with `PUNCH_HOLE | KEEP_SIZE`).
    ///
    /// Semantics mapping is identical to [`AsyncFile::allocate`] except the
    /// mode word; the pinning test is the same
    /// `test_async_file_fallocate_allocate_and_punch_hole`, which asserts the
    /// file size is unchanged after the punch while the range still reads as
    /// zeros. On non-Linux platforms this returns `ErrorKind::Unsupported`
    /// rather than silently doing nothing.
    pub async fn punch_hole(&self, offset: u64, len: u64) -> io::Result<()> {
        self.fallocate_mode(offset, len, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)
            .await
    }

    async fn fallocate_mode(&self, offset: u64, len: u64, mode: i32) -> io::Result<()> {
        let op = Op::Fallocate {
            fd: self.descriptor.as_raw_fd(),
            offset,
            len,
            mode,
        };
        self.run(op, |completion| match completion {
            CompletionKind::Fallocate => Some(()),
            _ => None,
        })
        .await
    }

    /// Initiates writeback of dirty pages in `[offset, offset + nbytes)`
    /// (`sync_file_range(2)`) without the full-flush guarantee of
    /// [`AsyncFile::sync_all`]: what is waited on depends on `flags`
    /// ([`SYNC_FILE_RANGE_WAIT_BEFORE`], [`SYNC_FILE_RANGE_WAIT_AFTER`],
    /// [`SYNC_FILE_RANGE_WRITE`]). `nbytes == 0` means "through end of file"
    /// exactly as the syscall defines it, and the `u32` width matches the
    /// io_uring SQE length field so both backends behave identically.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `sync_file_range(fd, off, n, flags)` initiates/waits per `flags` | `Ok(())` only after the terminal completion for the same range/flags | io_uring: ring completion; mio/epoll: file thread pool; macOS: `ErrorKind::Unsupported` | `test_async_file_sync_file_range_completes` |
    ///
    /// Architecture audit: shard-local pending op + descriptor lease only;
    /// no shared state, locks, atomics, runtime creation, blocking calls on
    /// the shard thread, or cross-core traffic.
    /// Asynchronous `statx(2)` snapshot of this file (`AT_EMPTY_PATH` on
    /// the descriptor itself; the path is never consulted).
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `statx(fd, "", AT_EMPTY_PATH, mask, buf)` fills `buf` before returning | `Ok(FileMetadata)` only after the terminal completion carrying the kernel-filled snapshot; unreported fields are zero and `mask` says which are real | io_uring: one `IORING_OP_STATX` through the ring; mio/epoll: one `statx` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_metadata_reports_snapshot`, `test_async_file_metadata_matches_write_model` |
    ///
    /// Architecture audit: shard-local pending op plus boxed kernel-visible
    /// snapshot storage only; no shared state, locks, atomics, runtime
    /// creation, blocking calls on the shard thread, or cross-core traffic.
    pub async fn metadata(&self) -> io::Result<FileMetadata> {
        let op = Op::Statx {
            fd: self.descriptor.as_raw_fd(),
            mask: STATX_BASIC_STATS | STATX_BTIME,
        };
        self.run(op, |completion| match completion {
            CompletionKind::Statx(metadata) => Some(metadata),
            _ => None,
        })
        .await
    }

    /// Asynchronous `ftruncate(2)`: set the file length to `len`, cutting
    /// data past the new end and zero-extending when growing.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `ftruncate(fd, len)` resizes before returning | `Ok(())` only after the terminal completion for the same length | io_uring: one `IORING_OP_FTRUNCATE` through the ring; mio/epoll: one `ftruncate` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_set_len_and_advise`, `test_async_file_truncate_matches_reference_model` |
    ///
    /// Architecture audit: shard-local pending op plus descriptor lease
    /// only; no shared state, locks, atomics, runtime creation, blocking
    /// calls on the shard thread, or cross-core traffic.
    pub async fn set_len(&self, len: u64) -> io::Result<()> {
        let op = Op::Ftruncate {
            fd: self.descriptor.as_raw_fd(),
            len,
        };
        self.run(op, |completion| match completion {
            CompletionKind::Ftruncate => Some(()),
            _ => None,
        })
        .await
    }

    /// Asynchronous `posix_fadvise(2)`: declare the access pattern for
    /// `[offset, offset + len)` (`len == 0` means through EOF, exactly as
    /// the syscall defines it). `advice` is a raw `POSIX_FADV_*` word.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `posix_fadvise(fd, off, len, advice)` returns 0 only after the advice is registered (negative errno, never -1, on failure) | `Ok(())` only after the terminal completion; a kernel error surfaces as its `io::Error` kind instead of being swallowed | io_uring: one `IORING_OP_FADVISE` through the ring; mio/epoll: one `posix_fadvise` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_set_len_and_advise` |
    ///
    /// Architecture audit: same shard-local pending-op/lease shape as
    /// `set_len`; no new channels, locks, or cross-core traffic.
    /// Asynchronous `fsetxattr(2)`: set the extended attribute `name`
    /// to `value` on this file. `flags` is a raw xattr flag word
    /// (`XATTR_CREATE`/`XATTR_REPLACE`); 0 is the common case.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `fsetxattr` stores the value before returning | `Ok(())` only after the terminal completion; name/value copies ride the pending op | io_uring: one `IORING_OP_FSETXATTR` through the ring; mio/epoll: one `fsetxattr` on the file thread pool, never the shard thread; macOS: `ErrorKind::Unsupported` | `test_async_file_xattr_roundtrip` |
    ///
    /// Architecture audit: shard-local pending op plus descriptor lease
    /// only; no shared state, locks, atomics, runtime creation, blocking
    /// calls on the shard thread, or cross-core traffic.
    pub async fn set_xattr(&self, name: &str, value: &[u8], flags: i32) -> io::Result<()> {
        let op = Op::SetXattr {
            fd: self.descriptor.as_raw_fd(),
            name: name_cstring(name)?,
            value: value.to_vec(),
            flags,
        };
        self.run(op, |completion| match completion {
            CompletionKind::SetXattr => Some(()),
            _ => None,
        })
        .await
    }

    /// Asynchronous `fgetxattr(2)`: read the extended attribute `name`.
    /// `buf_len == 0` is the size probe — the returned vector's length
    /// is the required size with no bytes copied (the same shape the
    /// kernel uses). An absent name surfaces `NotFound` (ENODATA).
    /// A value longer than `buf_len` truncates per syscall semantics
    /// (`ERANGE` surfaces as the kernel reports it).
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `fgetxattr` copies the value into the caller's buffer before returning | `Ok(Vec<u8>)` carrying the copied-out value only after the terminal completion; `buf_len == 0` returns a zero-filled vector of the required length | io_uring: one `IORING_OP_FGETXATTR` with a backend-owned buffer; mio/epoll: one `fgetxattr` on the file thread pool; macOS: `ErrorKind::Unsupported` | `test_async_file_xattr_roundtrip` |
    ///
    /// Architecture audit: same shard-local pending-op/lease shape as
    /// `set_xattr`; the result buffer is backend-owned until terminal.
    pub async fn get_xattr(&self, name: &str, buf_len: usize) -> io::Result<Vec<u8>> {
        let op = Op::GetXattr {
            fd: self.descriptor.as_raw_fd(),
            name: name_cstring(name)?,
            buf_len,
        };
        self.run(op, |completion| match completion {
            CompletionKind::GetXattr { value } => Some(value),
            _ => None,
        })
        .await
    }

    /// Asynchronous `fremovexattr(2)`: delete the extended attribute
    /// `name`. An absent name surfaces `NotFound` (ENODATA).
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `fremovexattr` deletes the attribute before returning | `Ok(())` only after the terminal completion. io_uring has no removexattr opcode on this kernel generation, so the ring backend refuses at submit with `Unsupported` rather than faking the removal; the epoll backend performs the real removal | never blocks the shard thread | `test_async_file_xattr_roundtrip` |
    ///
    /// Architecture audit: same shard-local pending-op/lease shape as
    /// `set_xattr`.
    pub async fn remove_xattr(&self, name: &str) -> io::Result<()> {
        let op = Op::RemoveXattr {
            fd: self.descriptor.as_raw_fd(),
            name: name_cstring(name)?,
        };
        self.run(op, |completion| match completion {
            CompletionKind::RemoveXattr => Some(()),
            _ => None,
        })
        .await
    }

    /// Asynchronous `flistxattr(2)`: enumerate this file's extended
    /// attribute names as the kernel's raw NUL-separated byte list.
    /// `buf_len == 0` is the size probe (the returned vector's length
    /// is the required size). A list longer than `buf_len` surfaces
    /// `ERANGE` unchanged.
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `flistxattr` writes the name list before returning | `Ok(Vec<u8>)` carrying the copied-out list only after the terminal completion; `buf_len == 0` returns a zero-filled vector of the required length | io_uring: no listxattr opcode on this kernel generation, so the ring backend refuses at submit with `Unsupported` rather than faking enumeration; mio/epoll: one `flistxattr` on the file thread pool; macOS: `ErrorKind::Unsupported` | `test_async_file_list_xattr_enumerates_names` |
    ///
    /// Architecture audit: same shard-local pending-op/lease shape as
    /// `get_xattr`; the result buffer is backend-owned until terminal.
    pub async fn list_xattr(&self, buf_len: usize) -> io::Result<Vec<u8>> {
        let op = Op::ListXattr {
            fd: self.descriptor.as_raw_fd(),
            buf_len,
        };
        self.run(op, |completion| match completion {
            CompletionKind::ListXattr { value } => Some(value),
            _ => None,
        })
        .await
    }

    pub async fn advise(&self, offset: u64, len: u64, advice: i32) -> io::Result<()> {
        let op = Op::Fadvise {
            fd: self.descriptor.as_raw_fd(),
            offset,
            len,
            advice,
        };
        self.run(op, |completion| match completion {
            CompletionKind::Fadvise => Some(()),
            _ => None,
        })
        .await
    }

    pub async fn sync_file_range(&self, offset: u64, nbytes: u32, flags: u32) -> io::Result<()> {
        let op = Op::SyncFileRange {
            fd: self.descriptor.as_raw_fd(),
            offset,
            nbytes,
            flags,
        };
        self.run(op, |completion| match completion {
            CompletionKind::SyncFileRange => Some(()),
            _ => None,
        })
        .await
    }

    /// Install this file's registered slot as a fresh process descriptor
    /// (`IORING_OP_FIXED_FD_INSTALL`, Linux 6.8+).
    ///
    /// This is the ring-only high-level half of the fixed-file pair: the
    /// caller receives an ordinary descriptor naming the same open file
    /// without a userspace `dup`, while the shard-local table keeps owning
    /// the registered slot. `no_cloexec` asks the kernel to install the
    /// descriptor with `FD_CLOEXEC` cleared (`IORING_FIXED_FD_NO_CLOEXEC`).
    ///
    /// Semantics mapping (AGENTS.md MUST #10):
    ///
    /// | Source semantics | miniss semantics | Blocking/wait difference | Pinning test |
    /// |---|---|---|---|
    /// | `dup(2)` returns a new descriptor for the same open file | `Ok(fd)` only after the terminal completion; the returned `OwnedFd` is the completion's single owner; `no_cloexec` mirrors the io_uring flag | io_uring: one `IORING_OP_FIXED_FD_INSTALL` through the ring, admitted only with `MINISS_URING_FIXED_FILES=on` and Linux 6.8+ (refused at submit as `Unsupported` otherwise, token-less); mio/epoll and macOS: `ErrorKind::Unsupported` — the documented substitute is a plain `dup` off the shard thread | `test_async_file_install_fd_refuses_without_registered_table`, `fixed_fd_install_delivers_a_readable_fresh_descriptor` |
    ///
    /// Architecture audit: shard-local pending op only; the new descriptor
    /// is born inside the completion value and moved straight into the
    /// returned `OwnedFd`. No shared state, locks, atomics, runtime
    /// creation, blocking calls on the shard thread, or cross-core traffic.
    pub async fn install_fd(&self, no_cloexec: bool) -> io::Result<OwnedFd> {
        let op = Op::FixedFdInstall {
            fd: self.descriptor.as_raw_fd(),
            no_cloexec,
        };
        self.run(op, |completion| match completion {
            CompletionKind::FixedFdInstall { fd } => Some(fd),
            _ => None,
        })
        .await
    }

    /// Transfer bytes from this file to `target` in-kernel (`splice(2)`):
    /// up to `len` bytes starting at `off_in` on this file land at
    /// `off_out` on `target`; `-1` on either side names the stream
    /// position (splice(2)'s NULL offset), which pipe/socket ends
    /// require. Pairs the kernel cannot splice (e.g. two plain files)
    /// surface the kernel's `EINVAL`.
    /// `off_out` on `target`; returns the byte count actually moved
    /// (may be short, like a `read`).
    ///
    /// Semantics mapping:
    ///
    /// | source semantics | miniss semantics | blocking/wait difference | pinning test |
    /// |---|---|---|---|
    /// | `splice(2)` moves `len` bytes in one syscall | `splice_to` submits one `Op::Splice`; both ends are lease-pinned for the whole flight (primary lease from this file, backend-dup'ed second lease for `target`) | never blocks the shard thread; short counts surface unchanged | `test_async_file_splice_to_copies_range` |
    ///
    /// Architecture audit: one dual-lease op on the existing shard
    /// backend; the second lease is dup'ed by the backend at submit
    /// and released with the primary at the terminal CQE (ledger
    /// balanced); no shared state, locks, atomics, runtime creation,
    /// blocking calls on the shard thread, or cross-core traffic.
    pub async fn splice_to(
        &self,
        off_in: i64,
        target: &AsyncFile,
        off_out: i64,
        len: u32,
        flags: u32,
    ) -> io::Result<usize> {
        let op = Op::Splice {
            fd_in: self.descriptor.as_raw_fd(),
            off_in,
            fd_out: target.descriptor.as_raw_fd(),
            off_out,
            len,
            flags,
        };
        self.run(op, |completion| match completion {
            CompletionKind::Splice { bytes_transferred } => Some(bytes_transferred),
            _ => None,
        })
        .await
    }
    /// Copy up to `len` bytes from this pipe end to `target` without
    /// consuming this end (`tee(2)`); returns the byte count copied.
    ///
    /// Semantics mapping:
    ///
    /// | source semantics | miniss semantics | blocking/wait difference | pinning test |
    /// |---|---|---|---|
    /// | `tee(2)` copies pipe bytes, source remains readable | `tee_to` submits one `Op::Tee`; both ends lease-pinned for the whole flight (primary + backend-dup'ed second) | never blocks the shard thread; short counts surface unchanged | `test_async_file_tee_to_copies_without_consuming` |
    ///
    /// Both ends must be pipes; other pairings surface the kernel's
    /// `EINVAL` (measured on this VM kernel).
    ///
    /// Architecture audit: same dual-lease shape as `splice_to`; no
    /// shared state, locks, atomics, runtime creation, blocking calls
    /// on the shard thread, or cross-core traffic.
    pub async fn tee_to(&self, target: &AsyncFile, len: u32, flags: u32) -> io::Result<usize> {
        let op = Op::Tee {
            fd_in: self.descriptor.as_raw_fd(),
            fd_out: target.descriptor.as_raw_fd(),
            len,
            flags,
        };
        self.run(op, |completion| match completion {
            CompletionKind::Tee { bytes_transferred } => Some(bytes_transferred),
            _ => None,
        })
        .await
    }
}

impl AsRawFd for AsyncFile {
    fn as_raw_fd(&self) -> RawFd {
        self.descriptor.as_raw_fd()
    }
}

impl IntoRawFd for AsyncFile {
    fn into_raw_fd(self) -> RawFd {
        // Same contract as `AsyncTcpStream::into_raw_fd`: the trait is
        // infallible, so a failed shared-lease `dup` (in-flight operations
        // during the transfer) aborts loudly instead of leaking ownership.
        self.descriptor
            .into_raw_fd()
            .expect("failed to transfer file descriptor")
    }
}
