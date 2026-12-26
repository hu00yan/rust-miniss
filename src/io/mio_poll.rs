#![cfg(any(io_backend = "epoll", all(unix, not(target_os = "linux"))))]

//! Readiness backend built on `mio` (`epoll` on Linux, `kqueue` on macOS).
//!
//! Fallback for systems without `io-uring`. Each `MioBackend` owns one
//! `mio::Poll` handle and is single-threaded: like the `uring` backend it keeps
//! its state behind `UnsafeCell` and implements `IoBackend` on `&self`.
//!
//! `mio` normalizes only *readiness notification* (a list of `(fd, readiness)`
//! pairs), not the operation state machine in this module: re-arm semantics for
//! `EPOLLONESHOT` vs `EV_ONESHOT`, knote accumulation on repeated `EV_ADD`, and
//! the `EV_EOF` vs `EPOLLHUP`/`EPOLLERR` mapping all differ between the two
//! kernels. macOS therefore shares this code path with no independent
//! kqueue-specific tests; treat macOS-only results as unverified here.

use crate::io::{CompletionKind, DescriptorLease, IoError, IoProvider, IoToken, Op};
use crate::Buffer;
use mio::{unix::SourceFd, Events, Interest, Poll, Token, Waker};
use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::io;
use std::mem;
use std::os::unix::fs::FileExt;
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::task::Poll as TaskPoll;
use std::time::Duration;
use threadpool::ThreadPool;

type IoCompletion = (IoToken, Result<CompletionKind, IoError>);
const COMPLETION_QUEUE_CAPACITY: usize = 4096;

/// Flush strength requested by one caller.
///
/// A group that mixes requests runs the *strongest* one, so a caller that
/// needs `fsync(2)` metadata durability is never served by a `fdatasync(2)`
/// that skipped it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FlushMode {
    /// `fdatasync(2)`: data only.
    Data,
    /// `fsync(2)`: data plus metadata.
    All,
}

impl FlushMode {
    /// Completion kind reported back to a caller that asked for this mode.
    fn completion(self) -> CompletionKind {
        match self {
            FlushMode::Data => CompletionKind::Fdatasync,
            FlushMode::All => CompletionKind::Fsync,
        }
    }
}

/// File identity used to decide that two flushes may share one syscall.
///
/// Descriptor *numbers* are not identity: a caller may close its file between
/// two submits and the number may be handed to a different file, which would
/// let one caller observe durability for a flush nobody did on its behalf.
/// `fstat` identity is stable for as long as a lease keeps the inode alive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

/// One inode's pending flushes, to be served by a single syscall.
///
/// The group is closed at dispatch time: once the closure is queued, later
/// requests open a new group instead of joining, because a request that arrives
/// after the syscall started may have written data the syscall has already
/// passed.
#[derive(Debug)]
struct FlushGroup {
    identity: FileIdentity,
    mode: FlushMode,
    /// Descriptor the pool worker flushes. Holding the lease here keeps the
    /// inode (and therefore `identity`) alive independently of any one slot.
    lease: DescriptorLease,
    /// Tokens waiting on this group's syscall, leader first.
    waiters: Vec<(IoToken, FlushMode)>,
}

/// `fstat` the descriptor an accepted flush will run against.
///
/// This runs on the owner thread once per flush request. It is a metadata
/// read, not a blocking flush, and it is what makes group commit safe.
fn flush_identity(fd: RawFd) -> io::Result<FileIdentity> {
    // SAFETY: stat is a plain C storage type; fstat only writes into it.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is a live descriptor held by an accepted lease, so the stat
    // call cannot outlive it.
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileIdentity {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
    })
}

fn publish_read_len(buffer: &mut Buffer, bytes_read: usize) -> Result<(), IoError> {
    buffer
        .publish_read_len(bytes_read)
        .then_some(())
        .ok_or_else(|| {
            IoError::Other(format!(
                "read reported {bytes_read} bytes for {} byte buffer",
                buffer.capacity()
            ))
        })
}

/// Safely borrow `fd` as a `std::fs::File` without duplicating or closing it.
///
/// The caller's descriptor stays owned by its lease; `ManuallyDrop` ensures that
/// dropping the returned `File` does not close the caller's descriptor.
///
/// # Safety
/// `fd` must be a live descriptor valid for at least the lifetime of the borrow.
unsafe fn borrow_file(fd: RawFd) -> std::mem::ManuallyDrop<std::fs::File> {
    std::mem::ManuallyDrop::new(std::fs::File::from_raw_fd(fd))
}

/// Read a file at an explicit offset without changing the shared open-file
/// description offset (which `dup` would otherwise share with the caller).
fn read_file_at(
    file: &std::fs::File,
    offset: u64,
    mut buffer: Buffer,
) -> io::Result<CompletionKind> {
    buffer.prepare_for_safe_read();
    let bytes_read = file.read_at(buffer.as_mut(), offset)?;
    if buffer.publish_read_len(bytes_read) {
        Ok(CompletionKind::ReadFile {
            bytes_read,
            data: buffer,
        })
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file read exceeded buffer capacity",
        ))
    }
}

/// Write a file at an explicit offset without changing the shared open-file
/// description offset (which `dup` would otherwise share with the caller).
fn write_file_at(file: &std::fs::File, offset: u64, data: Buffer) -> io::Result<CompletionKind> {
    let bytes_written = file.write_at(data.as_ref(), offset)?;
    Ok(CompletionKind::WriteFile {
        bytes_written,
        data,
    })
}

type ShardsVec = smallvec::SmallVec<[Buffer; 4]>;

/// One positioned vectored write via `pwritev(2)`. A single call reports a
/// prefix length; only `EINTR` retries, mirroring the ReadVectored arm.
/// Short writes are never looped here because the count must back the
/// bytes the caller can observe landing at the offset. The IOV_MAX bound
/// is enforced at the public API boundary; this helper trusts it.
fn write_vectored_file(fd: RawFd, offset: u64, shards: ShardsVec) -> io::Result<CompletionKind> {
    let iovecs: Vec<libc::iovec> = shards
        .iter()
        .map(|buf| libc::iovec {
            iov_base: buf.as_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        })
        .collect();
    loop {
        // SAFETY: every iovec points at live bytes inside shards, which
        // outlives the call; fd validity is held by the caller lease.
        let ret = unsafe {
            libc::pwritev(
                fd,
                iovecs.as_ptr(),
                iovecs.len() as libc::c_int,
                offset as libc::off_t,
            )
        };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(CompletionKind::WriteVectored {
            bytes_written: ret as usize,
            shards,
        });
    }
}

/// `fallocate(2)` on Linux; every other platform reports `Unsupported`
/// instead of pretending space was allocated. Runs on the file thread pool,
/// never on the owner thread (it can block on storage).
fn fallocate_file(fd: RawFd, offset: u64, len: u64, mode: i32) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fd` is held by the caller's descriptor lease for the
        // duration of this call; offset/len/mode are plain values.
        let rc = unsafe { libc::fallocate(fd, mode, offset as libc::off_t, len as libc::off_t) };
        if rc == 0 {
            Ok(CompletionKind::Fallocate)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, offset, len, mode);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "fallocate requires Linux",
        ))
    }
}

/// `sync_file_range(2)` on Linux; every other platform reports
/// `Unsupported`. Runs on the file thread pool like `fallocate_file`.
fn sync_file_range_file(
    fd: RawFd,
    offset: u64,
    nbytes: u32,
    flags: u32,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fd` is held by the caller's descriptor lease for the
        // duration of this call; offset/nbytes/flags are plain values.
        let rc = unsafe {
            libc::sync_file_range(fd, offset as libc::off_t, nbytes as libc::off_t, flags)
        };
        if rc == 0 {
            Ok(CompletionKind::SyncFileRange)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, offset, nbytes, flags);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "sync_file_range requires Linux",
        ))
    }
}

/// One `statx(2)` snapshot on Linux (descriptor subject, empty path);
/// every other platform reports `Unsupported`. Runs on the file thread
/// pool like `fallocate_file`. The raw buffer is decoded into the owned
/// public snapshot here so no kernel storage escapes the job.
#[cfg(target_os = "linux")]
fn statx_file(fd: RawFd, mask: u32) -> io::Result<CompletionKind> {
    // SAFETY: `fd` is held by the caller's descriptor lease for the
    // duration of this call; the buffer is plain C storage the kernel
    // fills, and the empty path is valid because AT_EMPTY_PATH makes the
    // descriptor the subject.
    let mut raw: libc::statx = unsafe { std::mem::zeroed() };
    let empty: &[u8] = b"\0";
    let rc = unsafe {
        libc::statx(
            fd,
            empty.as_ptr() as *const libc::c_char,
            libc::AT_EMPTY_PATH,
            mask,
            &mut raw,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(CompletionKind::Statx(crate::fs::FileMetadata::from_raw(
        raw.stx_mask,
        raw.stx_mode,
        raw.stx_size,
        raw.stx_ino,
        raw.stx_nlink,
        raw.stx_uid,
        raw.stx_gid,
        raw.stx_blocks,
        (raw.stx_atime.tv_sec, raw.stx_atime.tv_nsec),
        (raw.stx_mtime.tv_sec, raw.stx_mtime.tv_nsec),
        (raw.stx_ctime.tv_sec, raw.stx_ctime.tv_nsec),
        (raw.stx_btime.tv_sec, raw.stx_btime.tv_nsec),
    )))
}

#[cfg(not(target_os = "linux"))]
fn statx_file(fd: RawFd, mask: u32) -> io::Result<CompletionKind> {
    let _ = (fd, mask);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "statx requires Linux",
    ))
}

/// `fsetxattr(2)` on Linux; every other platform reports
/// `Unsupported`. Runs on the file thread pool like `ftruncate_file`.
fn set_xattr_file(
    fd: RawFd,
    name: &std::ffi::CString,
    value: &[u8],
    flags: i32,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fd` is held by the caller's descriptor lease for the
        // duration of this call; `name`/`value` outlive the call.
        let rc = unsafe {
            libc::fsetxattr(
                fd,
                name.as_ptr(),
                value.as_ptr() as *const libc::c_void,
                value.len(),
                flags,
            )
        };
        if rc == 0 {
            Ok(CompletionKind::SetXattr)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, name, value, flags);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "setxattr requires Linux",
        ))
    }
}

/// `fgetxattr(2)` on Linux; every other platform reports
/// `Unsupported`. A zero-length buffer is the size probe: the kernel
/// reports the required size without writing.
fn get_xattr_file(
    fd: RawFd,
    name: &std::ffi::CString,
    buf_len: usize,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        let mut buf = vec![0u8; buf_len];
        // The size probe must pass NULL (a dangling empty-Vec pointer
        // is not NULL and the kernel treats it as a real buffer).
        let value_ptr = if buf_len == 0 {
            std::ptr::null_mut::<libc::c_void>()
        } else {
            buf.as_mut_ptr() as *mut libc::c_void
        };
        // SAFETY: `fd` is held by the caller's descriptor lease; the
        // buffer is backend-owned with capacity `buf_len`.
        let rc = unsafe { libc::fgetxattr(fd, name.as_ptr(), value_ptr, buf.len()) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            // A zero-length probe reports the required size in `rc`
            // without writing; resize (not truncate) so the returned
            // length is the required size on that path too.
            buf.resize(rc as usize, 0);
            Ok(CompletionKind::GetXattr { value: buf })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, name, buf_len);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "getxattr requires Linux",
        ))
    }
}

/// `setxattr(2)` on Linux (follows symlinks); every other platform
/// reports `Unsupported`.
fn set_xattr_at_path(
    path: &std::ffi::CString,
    name: &std::ffi::CString,
    value: &[u8],
    flags: i32,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `path`/`name`/`value` all outlive the call (owned by
        // the thread-pool job closure).
        let rc = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr() as *const libc::c_void,
                value.len(),
                flags,
            )
        };
        if rc == 0 {
            Ok(CompletionKind::SetXattr)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, name, value, flags);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "setxattr requires Linux",
        ))
    }
}

/// `getxattr(2)` on Linux (follows symlinks); every other platform
/// reports `Unsupported`. Same terminal shape as `get_xattr_file`.
fn get_xattr_at_path(
    path: &std::ffi::CString,
    name: &std::ffi::CString,
    buf_len: usize,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        let mut buf = vec![0u8; buf_len];
        // The size probe must pass NULL (see `get_xattr_file`).
        let value_ptr = if buf_len == 0 {
            std::ptr::null_mut::<libc::c_void>()
        } else {
            buf.as_mut_ptr() as *mut libc::c_void
        };
        // SAFETY: `path`/`name` outlive the call; the buffer is
        // backend-owned with capacity `buf_len`.
        let rc = unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), value_ptr, buf.len()) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            buf.resize(rc as usize, 0);
            Ok(CompletionKind::GetXattr { value: buf })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, name, buf_len);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "getxattr requires Linux",
        ))
    }
}

/// `fremovexattr(2)` on Linux; every other platform reports
/// `Unsupported`.
fn remove_xattr_file(fd: RawFd, name: &std::ffi::CString) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fd` is held by the caller's descriptor lease for the
        // duration of this call; `name` outlives the call.
        let rc = unsafe { libc::fremovexattr(fd, name.as_ptr()) };
        if rc == 0 {
            Ok(CompletionKind::RemoveXattr)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, name);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "removexattr requires Linux",
        ))
    }
}

/// `flistxattr(2)` on Linux; every other platform reports
/// `Unsupported`. Same terminal shape as `get_xattr_file`: `buf_len
/// == 0` is the size probe and the kernel reports the needed size.
fn list_xattr_file(fd: RawFd, buf_len: usize) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        let mut buf = vec![0u8; buf_len];
        // The size probe must pass NULL (see `get_xattr_file`).
        let value_ptr = if buf_len == 0 {
            std::ptr::null_mut::<libc::c_void>()
        } else {
            buf.as_mut_ptr() as *mut libc::c_void
        };
        // SAFETY: `fd` is held by the caller's descriptor lease; the
        // buffer is backend-owned with capacity `buf_len`.
        let rc = unsafe { libc::flistxattr(fd, value_ptr as *mut libc::c_char, buf.len()) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            buf.resize(rc as usize, 0);
            Ok(CompletionKind::ListXattr { value: buf })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, buf_len);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "listxattr requires Linux",
        ))
    }
}

/// `ftruncate(2)` on Linux; every other platform reports `Unsupported`.
/// Runs on the file thread pool like `fallocate_file`.
fn ftruncate_file(fd: RawFd, len: u64) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fd` is held by the caller's descriptor lease for the
        // duration of this call; `len` is a plain value.
        let rc = unsafe { libc::ftruncate(fd, len as libc::off_t) };
        if rc == 0 {
            Ok(CompletionKind::Ftruncate)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, len);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "ftruncate requires Linux",
        ))
    }
}

/// `shutdown(2)` (`SHUT_RD`/`SHUT_WR`/`SHUT_RDWR`) on every Unix — unlike
/// the file ops it needs no Linux-only gate, so no platform reports
/// `Unsupported`. Runs on the thread pool like `fallocate_file` so the
/// owner's event loop never blocks on it.
/// `splice(2)` on Linux; every other platform reports `Unsupported`.
/// Runs on the file thread pool. Both descriptors are held by the
/// caller's leases cloned into the job (the primary slot lease and
/// the second, backend-acquired lease), so neither number can be
/// recycled mid-flight.
/// `tee(2)` on Linux; every other platform reports `Unsupported`.
/// Runs on the file thread pool; both ends are pipe ends held by
/// leases cloned into the job (primary + backend-acquired second).
/// `waitid(P_PIDFD, ...)` on Linux; every other platform reports
/// `Unsupported`. Runs on the parking pool (it may block until the child
/// exits); the pidfd is held by the slot lease cloned into the job.
fn wait_pidfd_file(fd: RawFd, options: i32) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fd` is held by the caller's lease cloned into this
        // job; `info` is zeroed stack storage the kernel fills.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PIDFD as libc::idtype_t,
                fd as libc::id_t,
                &mut info,
                options,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: `info` was kernel-filled by the successful waitid above.
            Ok(CompletionKind::WaitId {
                signo: info.si_signo,
                code: info.si_code,
                status: unsafe { info.si_status() },
                pid: unsafe { info.si_pid() },
            })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, options);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "waitid(P_PIDFD) requires Linux",
        ))
    }
}

fn tee_pipes(fd_in: RawFd, fd_out: RawFd, len: u32, flags: u32) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: both fds are held by leases cloned into this job.
        let rc = unsafe { libc::tee(fd_in, fd_out, len as libc::size_t, flags as libc::c_uint) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(CompletionKind::Tee {
                bytes_transferred: rc as usize,
            })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd_in, fd_out, len, flags);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "tee requires Linux",
        ))
    }
}

fn splice_files(
    fd_in: RawFd,
    off_in: i64,
    fd_out: RawFd,
    off_out: i64,
    len: u32,
    flags: u32,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: both fds are held by leases cloned into this job.
        // `splice(2)` takes offset pointers where NULL names the stream
        // position: our `-1` sentinel maps to NULL, any other value
        // points at a local copy the kernel reads.
        let mut off_in_v = off_in as libc::loff_t;
        let mut off_out_v = off_out as libc::loff_t;
        let off_in_ptr = if off_in < 0 {
            std::ptr::null_mut()
        } else {
            &mut off_in_v
        };
        let off_out_ptr = if off_out < 0 {
            std::ptr::null_mut()
        } else {
            &mut off_out_v
        };
        let rc = unsafe {
            libc::splice(
                fd_in,
                off_in_ptr,
                fd_out,
                off_out_ptr,
                len as libc::size_t,
                flags as libc::c_uint,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(CompletionKind::Splice {
                bytes_transferred: rc as usize,
            })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd_in, off_in, fd_out, off_out, len, flags);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "splice requires Linux",
        ))
    }
}

fn shutdown_socket(fd: RawFd, how: i32) -> io::Result<CompletionKind> {
    // SAFETY: `fd` is held by the caller's descriptor lease for the
    // duration of this call; `how` is a plain value.
    let rc = unsafe { libc::shutdown(fd, how) };
    if rc == 0 {
        Ok(CompletionKind::Shutdown)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `posix_fadvise(2)` on Linux; every other platform reports
/// `Unsupported`. Unlike most syscalls this one returns the errno number
/// directly (never -1 with `errno` set), so the helper maps the
/// return value through `from_raw_os_error(rc)`. Runs on the file
/// thread pool.
fn fadvise_file(fd: RawFd, offset: u64, len: u64, advice: i32) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `fd` is held by the caller's descriptor lease for the
        // duration of this call; the range and advice are plain values.
        let rc =
            unsafe { libc::posix_fadvise(fd, offset as libc::off_t, len as libc::off_t, advice) };
        if rc == 0 {
            Ok(CompletionKind::Fadvise)
        } else {
            Err(io::Error::from_raw_os_error(rc))
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, offset, len, advice);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "posix_fadvise requires Linux",
        ))
    }
}

/// `madvise(2)` on Linux; every other platform reports `Unsupported`.
/// Runs on the file thread pool like `fadvise_file`. Carries no fd and
/// no lease: `addr`/`len` validity is the caller's proof for the whole
/// await (see `fs::advise_memory`).
/// Kernel `futex(2)` bridge for `Op::FutexWait`/`Op::FutexWake` on
/// Linux (submitted on the parking pool: a wait can block indefinitely).
/// The public op speaks futex2 flags; the v1 syscall takes
/// `WAIT_BITSET`/`WAKE_BITSET` with the bitset as the last argument.
/// Only the U32 size form bridges (v1 has no U64/U16/U8 futexes);
/// other sizes report `Unsupported` rather than waiting wrongly.
fn futex_bridge(
    addr: usize,
    val: u64,
    mask: u64,
    futex_flags: u32,
    wake: bool,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        const FUTEX2_SIZE_MASK: u32 = 0x03;
        const FUTEX2_SIZE_U32: u32 = 0x02;
        if futex_flags & FUTEX2_SIZE_MASK != FUTEX2_SIZE_U32 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "epoll futex bridge supports U32 futexes only",
            ));
        }
        let is_private = futex_flags & (libc::FUTEX_PRIVATE_FLAG as u32) != 0;
        let base: libc::c_int = if wake {
            libc::FUTEX_WAKE_BITSET
        } else {
            libc::FUTEX_WAIT_BITSET
        };
        let op = base
            | if is_private {
                libc::FUTEX_PRIVATE_FLAG
            } else {
                0
            };
        // SAFETY: `addr` is caller-owned shared memory (the public
        // `fs::futex_wait` contract); the bitset is a plain value.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_futex,
                addr as *const u32,
                op,
                val as u32,
                std::ptr::null_mut::<libc::timespec>(),
                std::ptr::null_mut::<u32>(),
                mask as u32,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else if wake {
            Ok(CompletionKind::FutexWake { woken: rc as usize })
        } else {
            Ok(CompletionKind::FutexWait)
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (addr, val, mask, futex_flags, wake);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "futex requires Linux",
        ))
    }
}

/// Vectored futex wait bridge: transcodes to the libc
/// `futex_waitv` array and issues `SYS_futex_waitv` (no timeout).
fn futex_waitv_bridge(entries: &[(usize, u64, u32)]) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        let waiters: Vec<libc::futex_waitv> = entries
            .iter()
            .map(|&(addr, val, flags)| {
                // `__reserved` is a Padding newtype in libc; zeroed
                // init covers it without naming the wrapper.
                let mut w: libc::futex_waitv = unsafe { std::mem::zeroed() };
                w.uaddr = addr as u64;
                w.val = val;
                w.flags = flags;
                w
            })
            .collect();
        // SAFETY: `waiters` outlives the syscall; each `uaddr` is
        // caller-owned shared memory per the public contract.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_futex_waitv,
                waiters.as_ptr(),
                waiters.len() as libc::c_uint,
                0,
                std::ptr::null_mut::<libc::timespec>(),
                0,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(CompletionKind::FutexWaitV { index: rc as usize })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = entries;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "futex_waitv requires Linux",
        ))
    }
}

fn madvise_range(addr: usize, len: usize, advice: i32) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: the caller guarantees `[addr, addr+len)` stays valid
        // and unmoved until the completion returns; the kernel only
        // reads the range metadata for these advice words.
        let rc = unsafe { libc::madvise(addr as *mut libc::c_void, len, advice) };
        if rc == 0 {
            Ok(CompletionKind::Madvise)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (addr, len, advice);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "madvise requires Linux",
        ))
    }
}

/// `unlinkat(2)` on Linux; every other platform reports `Unsupported`.
/// Runs on the file thread pool. The owned `CString` travels into the
/// job, so the kernel-visible bytes outlive the call by construction.
fn unlink_at_path(dirfd: i32, path: std::ffi::CString, flags: i32) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `dirfd` is `AT_FDCWD` from the public API (or a
        // caller-kept-valid anchor); `path` is NUL-terminated owned
        // storage living in this job until the call returns.
        let rc = unsafe { libc::unlinkat(dirfd, path.as_ptr(), flags) };
        if rc == 0 {
            Ok(CompletionKind::UnlinkAt)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dirfd, path, flags);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unlinkat requires Linux",
        ))
    }
}

/// `mkdirat(2)` on Linux; every other platform reports `Unsupported`.
/// Same ownership shape as `unlink_at_path`.
fn mkdir_at_path(dirfd: i32, path: std::ffi::CString, mode: u32) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: same contract as `unlink_at_path`; `mode` is a plain
        // permission word the kernel masks with the umask.
        let rc = unsafe { libc::mkdirat(dirfd, path.as_ptr(), mode as libc::mode_t) };
        if rc == 0 {
            Ok(CompletionKind::MkdirAt)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dirfd, path, mode);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "mkdirat requires Linux",
        ))
    }
}

/// `renameat(2)` on Linux; every other platform reports `Unsupported`.
/// Both owned paths travel into the thread-pool job, so the
/// kernel-visible bytes outlive the call by construction.
fn rename_at_paths(
    olddirfd: i32,
    oldpath: std::ffi::CString,
    newdirfd: i32,
    newpath: std::ffi::CString,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: anchors are `AT_FDCWD` from the public API (or
        // caller-kept-valid); both paths are owned NUL-terminated
        // storage living in this job until the call returns.
        let rc = unsafe { libc::renameat(olddirfd, oldpath.as_ptr(), newdirfd, newpath.as_ptr()) };
        if rc == 0 {
            Ok(CompletionKind::RenameAt)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (olddirfd, oldpath, newdirfd, newpath);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "renameat requires Linux",
        ))
    }
}

/// `linkat(2)` (no `AT_SYMLINK_FOLLOW`) on Linux; every other platform
/// reports `Unsupported`. Same ownership shape as `rename_at_paths`.
fn link_at_paths(
    olddirfd: i32,
    oldpath: std::ffi::CString,
    newdirfd: i32,
    newpath: std::ffi::CString,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: same contract as `rename_at_paths`; flags 0 names the
        // path itself, never following a final symlink.
        let rc = unsafe { libc::linkat(olddirfd, oldpath.as_ptr(), newdirfd, newpath.as_ptr(), 0) };
        if rc == 0 {
            Ok(CompletionKind::LinkAt)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (olddirfd, oldpath, newdirfd, newpath);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "linkat requires Linux",
        ))
    }
}

/// `symlinkat(2)` on Linux; every other platform reports
/// `Unsupported`. `target` bytes are stored verbatim as the link
/// contents. Same ownership shape as `rename_at_paths`.
fn symlink_at_paths(
    target: std::ffi::CString,
    newdirfd: i32,
    linkpath: std::ffi::CString,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: same contract as `rename_at_paths`; the kernel copies
        // the target bytes into the inode and never dereferences them.
        let rc = unsafe { libc::symlinkat(target.as_ptr(), newdirfd, linkpath.as_ptr()) };
        if rc == 0 {
            Ok(CompletionKind::SymlinkAt)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, newdirfd, linkpath);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinkat requires Linux",
        ))
    }
}

/// `openat(2)` on Linux; every other platform reports `Unsupported`.
/// The owned path travels into the thread-pool job; `flags` already
/// contains `O_NONBLOCK` (the `AsyncFile` invariant, forced by the
/// public API). The returned `OwnedFd` is the single owner of the new
/// descriptor — the caller wraps it immediately.
/// Build a listening TCP socket end-to-end for `Op::SocketBindListener`
/// on the epoll thread pool. Mirrors `bind_tcp_listener` in `src/net.rs`
/// exactly (same sockopt order and buffer sizes); returns the owning
/// descriptor, born inside the completion value like `OpenAt`.
#[cfg(unix)]
fn bind_tcp_listener_socket(
    addr: std::net::SocketAddr,
    backlog: i32,
    reuse_port: bool,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    if reuse_port {
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
    }
    socket.set_send_buffer_size(256 * 1024)?;
    socket.set_recv_buffer_size(256 * 1024)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(backlog)?;
    Ok(std::os::fd::OwnedFd::from(socket))
}

fn open_at2_path(
    dirfd: i32,
    path: std::ffi::CString,
    how: crate::io::BackendOpenHow,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{FromRawFd, OwnedFd};
        // `libc::open_how` is non-exhaustive for struct literals;
        // zeroed storage plus field assignment is the transcode.
        let mut raw: libc::open_how = unsafe { std::mem::zeroed() };
        raw.flags = how.flags;
        raw.mode = how.mode;
        raw.resolve = how.resolve;
        // SAFETY: `dirfd` is `AT_FDCWD` from the public API; `path`
        // and `raw` are owned storage living for this call.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dirfd as libc::c_int,
                path.as_ptr(),
                &raw as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: `fd` is the brand-new descriptor just returned by
            // openat2; this `OwnedFd` is its single owner from here.
            Ok(CompletionKind::OpenAt2 {
                fd: unsafe { OwnedFd::from_raw_fd(fd as i32) },
            })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dirfd, path, how);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "openat2 requires Linux",
        ))
    }
}

fn pipe_pair(flags: u32) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{FromRawFd, OwnedFd};
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is backend-owned storage living for this call;
        // pipe2 fills both ends or fails without writing.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), flags as libc::c_int) };
        if rc != 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: `fds` are the brand-new pipe ends just created;
            // these `OwnedFd`s are their single owners from here.
            Ok(CompletionKind::Pipe {
                read: unsafe { OwnedFd::from_raw_fd(fds[0]) },
                write: unsafe { OwnedFd::from_raw_fd(fds[1]) },
            })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = flags;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pipe2 requires Linux",
        ))
    }
}

fn open_at_path(
    dirfd: i32,
    path: std::ffi::CString,
    flags: i32,
    mode: u32,
) -> io::Result<CompletionKind> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: `dirfd` is `AT_FDCWD` from the public API (or
        // caller-kept-valid); `path` is owned NUL-terminated storage
        // living in this job until the call returns; the variadic mode
        // argument is always passed so `O_CREAT` reads it.
        let fd = unsafe { libc::openat(dirfd, path.as_ptr(), flags, mode as libc::mode_t) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: `fd` is the brand-new descriptor just returned by
            // openat; this `OwnedFd` is its single owner from here.
            Ok(CompletionKind::OpenAt {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
            })
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dirfd, path, flags, mode);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "openat requires Linux",
        ))
    }
}

#[cfg(target_os = "macos")]
const SOCKET_WRITE_FLAGS: libc::c_int = 0;
#[cfg(not(target_os = "macos"))]
const SOCKET_WRITE_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;

/// Write to a socket without letting a disconnected peer terminate the process.
///
/// Linux uses `MSG_NOSIGNAL`; macOS uses `SO_NOSIGPIPE` configured on stream
/// sockets by the net layer. `send` reports `ENOTSOCK` for non-socket fds such
/// as pipes, which retain their ordinary `write` behavior.
///
/// # Safety
/// `fd` must be a live descriptor, and `buffer` must point to `len` initialized
/// readable bytes that remain valid until the syscall returns.
unsafe fn write_no_sigpipe(fd: RawFd, buffer: *const libc::c_void, len: usize) -> libc::ssize_t {
    // SAFETY: the caller provides a live descriptor and initialized bytes valid
    // for `len`; `send` does not retain the pointer beyond the call.
    let written = unsafe { libc::send(fd, buffer, len, SOCKET_WRITE_FLAGS) };
    if written == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ENOTSOCK) {
        // SAFETY: same caller-provided descriptor and byte range; non-socket
        // descriptors must preserve the existing write semantics.
        unsafe { libc::write(fd, buffer, len) }
    } else {
        written
    }
}

#[cfg(test)]
#[derive(Debug)]
struct BlockingTestGate {
    started: std::sync::Barrier,
    release: std::sync::Barrier,
    sent: std::sync::Barrier,
}

#[cfg(test)]
impl BlockingTestGate {
    fn before_work(&self) {
        self.started.wait();
        self.release.wait();
    }

    fn after_send(&self) {
        self.sent.wait();
    }
}

/// A readiness-based `IoBackend` implementation using `mio`.
#[derive(Debug)]
pub struct MioBackend {
    /// The `mio::Poll` instance, which manages file descriptor readiness.
    poll: UnsafeCell<Poll>,
    /// Dedicated waker to immediately interrupt `poll.poll()` when cross-core messages arrive.
    waker: Arc<Waker>,
    /// A buffer for receiving events from `mio::Poll`.
    events: UnsafeCell<Events>,
    /// Pending operations indexed by the `mio::Token` slot.
    pending_ops: UnsafeCell<Vec<Option<(IoToken, Op)>>>,
    /// Descriptor leases acquired when an operation is accepted.  Keeping the
    /// duplicate alive through terminal completion prevents fd-number reuse
    /// from retargeting a queued fallback operation.
    descriptor_leases: UnsafeCell<Vec<Option<crate::io::DescriptorLease>>>,
    /// Second lease for dual-descriptor ops (`Op::Splice`): backend-
    /// acquired (dup'ed) `fd_out` lease, indexed by the same slot.
    /// Released together with the primary table at slot recycle.
    extra_descriptor_leases: UnsafeCell<Vec<Option<crate::io::DescriptorLease>>>,
    descriptor_lease_tokens: UnsafeCell<Vec<Option<IoToken>>>,
    /// UDP receive buffers indexed by the `mio::Token` slot.
    udp_recv_buffers: UnsafeCell<Vec<Option<crate::buffer::Buffer>>>,
    /// A counter to generate unique `mio::Token` values. Tokens are never
    /// reused, so stale events cannot target a recycled operation slot.
    next_token: UnsafeCell<usize>,
    /// Reusable operation slots. A slot is returned only after its last event,
    /// job, and owner-drained completion can no longer refer to it.
    free_slots: UnsafeCell<Vec<usize>>,
    /// Active mio token for each reusable operation slot.
    mio_tokens: UnsafeCell<Vec<Option<Token>>>,
    /// Direct event-token lookup, bounded by peak concurrent accepted work.
    active_mio_slots: UnsafeCell<HashMap<Token, usize>>,
    /// Recycled cpu-side slot identities, packed as the next `IoToken` id to
    /// reissue: `(generation << 32) | slot_index`. An index enters this pool
    /// only after its completion was consumed and its cpu-side slot cleared
    /// (`IoProvider::recycle_io_slot`), so a reissued identity can never alias
    /// a live operation. Owner-thread only. (ledger #45 on Mio)
    free_io_slots: UnsafeCell<Vec<u64>>,
    /// Expected active generation per cpu-side slot index to guard against duplicate
    /// releases in `recycle_io_slot`.
    io_slot_generations: UnsafeCell<Vec<u32>>,
    /// Next never-before-issued cpu-side slot index, consumed only when the
    /// recycle pool is empty. Tracks peak in-flight operations, not cumulative
    /// operations (ledger #45).
    next_slot_index: std::cell::Cell<u32>,
    /// Thread pool for blocking file I/O operations
    thread_pool: Arc<ThreadPool>,
    /// Thread pool for parking operations that may block indefinitely
    /// (`futex_wait`/`futex_waitv`, `waitid`). Separate from `thread_pool` so a
    /// long or unbounded wait never starves the short file-I/O jobs on the
    /// same shard; sized to the core count because each parked op is one cheap
    /// blocked thread. (`kernel_timeout` does not park a thread at all: it is
    /// a deadline in `io_timers`.) Construction-time only (AGENTS.md MUST #2),
    /// shard-local like `thread_pool`.
    parking_pool: Arc<ThreadPool>,
    /// Pending `Op::KernelTimeout` deadlines on Linux: `(deadline, slot,
    /// token)` entries, shard-local and owner-thread only. No thread sleeps
    /// for a timeout — the shard's own `park` wait is shortened to the nearest
    /// deadline and expiry is delivered as a normal `ETIME` completion.
    io_timers: UnsafeCell<Vec<(std::time::Instant, usize, IoToken)>>,
    /// Flush requests accepted but not yet handed to the file thread pool.
    /// Shard-local: only the owner thread reads or writes this list.
    flush_groups: UnsafeCell<Vec<FlushGroup>>,
    /// Per-shard counters for flush accounting. Read only by the owner thread;
    /// aggregating them is a control-plane concern (MUST #6).
    flush_requests: std::cell::Cell<u64>,
    flush_syscalls: std::cell::Cell<u64>,
    /// Same-thread completed operations.
    completed_local: UnsafeCell<Vec<IoCompletion>>,
    /// Accepted file/flush jobs whose completion has not yet been drained.
    blocking_operations: std::cell::Cell<usize>,
    /// Completed operations from the file I/O thread pool.
    completed_tx: SyncSender<IoCompletion>,
    completed_rx: UnsafeCell<Receiver<IoCompletion>>,
    /// Set when `park()` filled `events` with readiness notifications that the
    /// next drain must consume. The runtime calls park() then drain, and both
    /// would otherwise call `Poll::poll` on the same kernel queue: drain's
    /// zero-timeout poll would report zero new events and drop the ones park
    /// just harvested.
    park_left_events: std::cell::Cell<bool>,
    /// Acquire/release ledger for descriptor leases and pending ops. Plain
    /// `Cell` counters mutated only by this owner thread; see
    /// [`crate::io::ResourceLedger`] for the balance equations asserted at
    /// every drain/park boundary in debug builds.
    ledger: crate::io::ResourceLedger,
    #[cfg(test)]
    blocking_test_gate: UnsafeCell<Option<Arc<BlockingTestGate>>>,
    #[cfg(test)]
    fail_udp_send_registration: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_udp_recv_registration: std::cell::Cell<bool>,
    #[cfg(test)]
    fail_next_reregister: std::cell::Cell<bool>,
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}

struct SlotTables<'a> {
    pending_ops: &'a mut Vec<Option<(IoToken, Op)>>,
    descriptor_leases: &'a mut Vec<Option<DescriptorLease>>,
    extra_descriptor_leases: &'a mut Vec<Option<DescriptorLease>>,
    descriptor_lease_tokens: &'a mut Vec<Option<IoToken>>,
    udp_recv_buffers: &'a mut Vec<Option<Buffer>>,
    mio_tokens: &'a mut Vec<Option<Token>>,
    active_mio_slots: &'a mut HashMap<Token, usize>,
    free_slots: &'a mut Vec<usize>,
}

impl MioBackend {
    /// Creates a new `MioBackend`.
    pub fn new() -> io::Result<Self> {
        // The MINISS_URING_* feature knobs are io_uring setup flags; on the
        // readiness backend they are inert (neither applied nor validated).
        // One construction-time note when they are set, never a hot path.
        crate::io::uring_features::note_uring_knobs_ignored_on("epoll/kqueue");
        // Create a small thread pool for blocking I/O operations
        let pool_size = std::cmp::max(2, num_cpus::get() / 4);
        let thread_pool = Arc::new(ThreadPool::new(pool_size));
        // Parking ops that can block indefinitely get their own pool so they
        // cannot starve file I/O (see the `parking_pool` field doc).
        let parking_pool_size = std::cmp::max(2, num_cpus::get());
        let parking_pool = Arc::new(ThreadPool::new(parking_pool_size));
        let (completed_tx, completed_rx) = sync_channel(COMPLETION_QUEUE_CAPACITY);

        const WAKEUP_TOKEN_VALUE: usize = usize::MAX - 1;
        let poll = Poll::new()?;
        let waker = Arc::new(Waker::new(poll.registry(), Token(WAKEUP_TOKEN_VALUE))?);

        Ok(Self {
            poll: UnsafeCell::new(poll),
            waker,
            events: UnsafeCell::new(Events::with_capacity(1024)),
            pending_ops: UnsafeCell::new(Vec::with_capacity(1024)),
            descriptor_leases: UnsafeCell::new(Vec::with_capacity(1024)),
            extra_descriptor_leases: UnsafeCell::new(Vec::with_capacity(1024)),
            descriptor_lease_tokens: UnsafeCell::new(Vec::with_capacity(1024)),
            udp_recv_buffers: UnsafeCell::new(Vec::with_capacity(1024)),
            next_token: UnsafeCell::new(0),
            free_slots: UnsafeCell::new(Vec::new()),
            mio_tokens: UnsafeCell::new(Vec::with_capacity(1024)),
            active_mio_slots: UnsafeCell::new(HashMap::new()),
            free_io_slots: UnsafeCell::new(Vec::new()),
            io_slot_generations: UnsafeCell::new(Vec::new()),
            next_slot_index: std::cell::Cell::new(1),
            thread_pool,
            parking_pool,
            io_timers: UnsafeCell::new(Vec::new()),
            flush_groups: UnsafeCell::new(Vec::new()),
            flush_requests: std::cell::Cell::new(0),
            flush_syscalls: std::cell::Cell::new(0),
            completed_local: UnsafeCell::new(Vec::new()),
            blocking_operations: std::cell::Cell::new(0),
            completed_tx,
            completed_rx: UnsafeCell::new(completed_rx),
            park_left_events: std::cell::Cell::new(false),
            ledger: crate::io::ResourceLedger::default(),
            #[cfg(test)]
            blocking_test_gate: UnsafeCell::new(None),
            #[cfg(test)]
            fail_udp_send_registration: std::cell::Cell::new(false),
            #[cfg(test)]
            fail_udp_recv_registration: std::cell::Cell::new(false),
            #[cfg(test)]
            fail_next_reregister: std::cell::Cell::new(false),
            _local: std::marker::PhantomData,
        })
    }

    fn complete_local(&self, completion: IoCompletion) {
        // SAFETY: MioBackend is driven by one runtime thread; completed_local
        // is shard-local and not accessed concurrently.
        let completed_local = unsafe { &mut *self.completed_local.get() };
        completed_local.push(completion);
    }

    #[inline]
    fn ensure_slot_capacity<T>(vec: &mut Vec<Option<T>>, idx: usize) {
        if idx >= vec.len() {
            vec.resize_with(idx + 1, || None);
        }
    }

    /// Return one slot to the reusable pool.
    ///
    /// This is the terminal reclaim point for the slot's pending operation and
    /// descriptor lease, so it is the release side of both ledger equations:
    /// an entry present here is counted released exactly when it is removed.
    fn recycle_slot(&self, slot: usize, tables: &mut SlotTables<'_>) {
        if let Some(token) = tables.mio_tokens[slot].take() {
            tables.active_mio_slots.remove(&token);
        }
        if tables.pending_ops[slot].take().is_some() {
            self.ledger.op_released();
        }
        if let Some(lease) = tables.descriptor_leases[slot].take() {
            let _ = lease.complete();
            self.ledger.lease_released();
        }
        if let Some(lease) = tables.extra_descriptor_leases[slot].take() {
            let _ = lease.complete();
            self.ledger.lease_released();
        }
        tables.descriptor_lease_tokens[slot] = None;
        tables.udp_recv_buffers[slot] = None;
        tables.free_slots.push(slot);
    }

    /// Debug/test-build balance assertion over the shard's lease and pending-op
    /// tables. Runs at every drain/park boundary; in release builds the whole
    /// body (including the table scans) is compiled out, matching the
    /// `cfg!(any(test, debug_assertions))` gate on the counters themselves.
    #[inline]
    fn assert_ledger_balanced(&self, context: &'static str) {
        if cfg!(any(test, debug_assertions)) {
            // SAFETY: owner-thread-only tables; this runs on the backend's
            // owning event-loop thread at a drain/park boundary.
            let live_leases = unsafe { &*self.descriptor_leases.get() }
                .iter()
                .chain(unsafe { &*self.extra_descriptor_leases.get() }.iter())
                .filter(|lease| lease.is_some())
                .count();
            let live_ops =
                // SAFETY: owner-thread-only table; same owner event-loop thread.
                unsafe { &*self.pending_ops.get() }
                    .iter()
                    .filter(|entry| entry.is_some())
                    .count();
            self.ledger.assert_balanced(live_leases, live_ops, context);
        }
    }

    fn register_after_would_block(
        &self,
        poll: &mut Poll,
        fd: RawFd,
        token: Token,
        interest: Interest,
    ) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_next_reregister.replace(false) {
            return Err(io::Error::other("injected re-registration failure"));
        }
        let mut source = SourceFd(&fd);
        poll.registry().register(&mut source, token, interest)
    }

    #[cfg(test)]
    fn blocking_test_gate(&self) -> Option<Arc<BlockingTestGate>> {
        // SAFETY: tests set the gate before submit on the backend owner thread;
        // submissions clone it before handing work to a pool thread.
        unsafe { (&*self.blocking_test_gate.get()).clone() }
    }

    /// Number of `fsync(2)`/`fdatasync(2)` syscalls this shard has issued.
    ///
    /// Per-shard counter (AGENTS.md MUST #6). Compared against
    /// [`Self::flush_request_count`] it shows how much group commit saved.
    /// Test-only: the data plane reads it nowhere, and a cross-shard atomic
    /// would violate MUST #3.
    #[cfg(test)]
    fn flush_syscall_count(&self) -> u64 {
        self.flush_syscalls.get()
    }

    /// Number of flush operations accepted on this shard, one per caller.
    #[cfg(test)]
    fn flush_request_count(&self) -> u64 {
        self.flush_requests.get()
    }

    /// Enqueue one flush request, coalescing it with an open group for the same
    /// inode when that group has not been handed to the pool yet.
    fn enqueue_flush(
        &self,
        token: IoToken,
        mode: FlushMode,
        lease: DescriptorLease,
    ) -> io::Result<()> {
        let identity = flush_identity(lease.as_raw_fd())?;
        // SAFETY: flush_groups is shard-local and only mutated by the owner
        // thread inside submit().
        let groups = unsafe { &mut *self.flush_groups.get() };
        self.flush_requests.set(self.flush_requests.get() + 1);
        match groups.iter_mut().find(|group| group.identity == identity) {
            // Merge into the open group. `All` sorts above `Data`, so the
            // group upgrades to the strongest guarantee any waiter needs.
            Some(group) => {
                group.mode = group.mode.max(mode);
                group.waiters.push((token, mode));
            }
            None => groups.push(FlushGroup {
                identity,
                mode,
                lease,
                waiters: vec![(token, mode)],
            }),
        }
        Ok(())
    }

    /// Close every open flush group and hand each one to the file thread pool.
    ///
    /// Called from the two owner-thread event-loop boundaries (`drain` and
    /// `park`) so that all flushes requested by tasks polled since the last
    /// boundary share one syscall, while a request made after a group was
    /// dispatched can never join it. Groups are removed before the closure is
    /// queued, so a group is never in flight and open at the same time.
    fn dispatch_flush_groups(&self) {
        // SAFETY: shard-local, owner-thread-only list.
        if unsafe { &*self.flush_groups.get() }.is_empty() {
            return;
        }
        // SAFETY: `flush_groups` is shard-local; this runs on the owner thread
        // from drain/park, never re-entrantly from submit.
        let pending = mem::take(unsafe { &mut *self.flush_groups.get() });
        for group in pending {
            let FlushGroup {
                mode,
                lease,
                waiters,
                ..
            } = group;
            self.blocking_operations
                .set(self.blocking_operations.get() + waiters.len());
            let completed_tx = self.completed_tx.clone();
            let thread_pool = self.thread_pool.clone();
            let waker = self.waker.clone();
            #[cfg(test)]
            let test_gate = self.blocking_test_gate();
            // The syscall runs once for the whole group; every waiter is
            // published only after it returned, so no caller can observe
            // durability for a flush that has not happened yet.
            self.flush_syscalls.set(self.flush_syscalls.get() + 1);
            thread_pool.execute(move || {
                #[cfg(test)]
                if let Some(gate) = &test_gate {
                    gate.before_work();
                }
                // SAFETY: `lease` guarantees the descriptor remains valid until dropped below.
                let file = unsafe { borrow_file(lease.as_raw_fd()) };
                let outcome = match mode {
                    FlushMode::Data => file.sync_data(),
                    FlushMode::All => file.sync_all(),
                };
                // `io::Error` is not `Clone`, so the failure is carried as a
                // raw code and rebuilt per waiter.
                let failure = outcome.as_ref().err().map(|error| error.raw_os_error());
                // The syscall is finished, so drop the lease before publishing
                // any waiter completion. The owner still retains each token slot
                // until it drains that completion.
                drop(lease);
                for (token, waiter_mode) in waiters {
                    let completion = match failure {
                        None => Ok(waiter_mode.completion()),
                        Some(Some(code)) => Err(IoError::Io(io::Error::from_raw_os_error(code))),
                        Some(None) => Err(IoError::Io(io::Error::other("file flush failed"))),
                    };
                    let _ = completed_tx.send((token, completion));
                }
                let _ = waker.wake();
                #[cfg(test)]
                if let Some(gate) = &test_gate {
                    gate.after_send();
                }
            });
        }
    }

    fn allocate_io_token(&self) -> Result<IoToken, IoError> {
        // SAFETY: `io_slot_generations` is shard-local; submit runs on the owner thread.
        let generations = unsafe { &mut *self.io_slot_generations.get() };
        // SAFETY: `free_io_slots` is shard-local; submit runs on the owner thread.
        let free = unsafe { &mut *self.free_io_slots.get() };
        if let Some(id) = free.pop() {
            let slot = (id & 0xffff_ffff) as usize;
            let gen = (id >> 32) as u32;
            if slot >= generations.len() {
                generations.resize(slot + 1, 0);
            }
            generations[slot] = gen;
            return Ok(IoToken::from_id(id));
        }
        let idx = self.next_slot_index.get();
        let next = idx
            .checked_add(1)
            .ok_or_else(|| IoError::Other("mio io slot index space exhausted".into()))?;
        self.next_slot_index.set(next);
        let slot = idx as usize;
        if slot >= generations.len() {
            generations.resize(slot + 1, 0);
        }
        generations[slot] = 1;
        Ok(IoToken::from_id(Self::pack_slot(idx, 1)))
    }

    #[inline]
    fn pack_slot(slot: u32, generation: u32) -> u64 {
        ((generation as u64) << 32) | (slot as u64)
    }

    #[inline]
    fn recycled_token_id(token: IoToken) -> u64 {
        let slot = token.id() & 0xffff_ffff;
        let generation = ((token.id() >> 32) as u32).wrapping_add(1).max(1);
        ((generation as u64) << 32) | slot
    }

    /// Earliest pending `Op::KernelTimeout` deadline on this shard, or `None`
    /// when no timeout op is in flight. Owner thread only.
    fn next_io_timer_deadline(&self) -> Option<std::time::Instant> {
        // SAFETY: shard-local timer list; only the owner thread touches it.
        unsafe { &*self.io_timers.get() }
            .iter()
            .map(|entry| entry.0)
            .min()
    }

    /// Delivers every pending `Op::KernelTimeout` whose deadline elapsed as a
    /// normal `ETIME` error completion (the same shape the io_uring TIMEOUT
    /// CQE carries) and recycles its slot. Owner thread only; returns the
    /// number delivered. This is what replaced the one-sleeping-thread-per-
    /// timeout bridge on Linux: no worker thread is held for the duration of
    /// a timeout, so timeouts scale with the deadline list, not with threads.
    fn deliver_expired_io_timers(&self) -> usize {
        // SAFETY: shard-local timer list; only the owner thread touches it.
        let timers = unsafe { &mut *self.io_timers.get() };
        if timers.is_empty() {
            return 0;
        }
        let now = std::time::Instant::now();
        let mut delivered = 0;
        let mut index = 0;
        while index < timers.len() {
            if timers[index].0 > now {
                index += 1;
                continue;
            }
            let (_, slot, io_token) = timers.swap_remove(index);
            // Each table below is shard-local and this runs on the owning
            // event-loop thread, the sole accessor (same discipline as the
            // drain paths) — one SAFETY line per block, as the gate requires.
            // SAFETY: shard-local pending-op slots, owner thread only.
            let pending_ops = unsafe { &mut *self.pending_ops.get() };
            // SAFETY: shard-local descriptor leases, owner thread only.
            let descriptor_leases = unsafe { &mut *self.descriptor_leases.get() };
            // SAFETY: shard-local extra descriptor leases, owner thread only.
            let extra_descriptor_leases = unsafe { &mut *self.extra_descriptor_leases.get() };
            // SAFETY: shard-local lease-token map, owner thread only.
            let descriptor_lease_tokens = unsafe { &mut *self.descriptor_lease_tokens.get() };
            // SAFETY: shard-local UDP receive buffers, owner thread only.
            let udp_recv_buffers = unsafe { &mut *self.udp_recv_buffers.get() };
            // SAFETY: shard-local mio token table, owner thread only.
            let mio_tokens = unsafe { &mut *self.mio_tokens.get() };
            // SAFETY: shard-local active-slot map, owner thread only.
            let active_mio_slots = unsafe { &mut *self.active_mio_slots.get() };
            // SAFETY: shard-local free-slot list, owner thread only.
            let free_slots = unsafe { &mut *self.free_slots.get() };
            self.recycle_slot(
                slot,
                &mut SlotTables {
                    pending_ops: &mut *pending_ops,
                    descriptor_leases: &mut *descriptor_leases,
                    extra_descriptor_leases: &mut *extra_descriptor_leases,
                    descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                    udp_recv_buffers: &mut *udp_recv_buffers,
                    mio_tokens: &mut *mio_tokens,
                    active_mio_slots: &mut *active_mio_slots,
                    free_slots: &mut *free_slots,
                },
            );
            // SAFETY: shard-local completion staging; owner thread only.
            unsafe { &mut *self.completed_local.get() }.push((
                io_token,
                Err(IoError::Io(io::Error::from_raw_os_error(libc::ETIME))),
            ));
            crate::io::stats::record_kernel_timeout_fired();
            delivered += 1;
        }
        delivered
    }

    fn drain_pool_completions(&self) {
        // SAFETY: shard-local pool completion channel; this thread is its only receiver.
        let completed_rx = unsafe { &mut *self.completed_rx.get() };
        // SAFETY: shard-local pending-op slots; this thread is their only accessor.
        let pending_ops = unsafe { &mut *self.pending_ops.get() };
        // SAFETY: shard-local descriptor leases; this thread is their only accessor.
        let descriptor_leases = unsafe { &mut *self.descriptor_leases.get() };
        // SAFETY: `extra_descriptor_leases` is shard-local and accessed only
        // by this backend's owner thread, like the primary lease table above.
        let extra_descriptor_leases = unsafe { &mut *self.extra_descriptor_leases.get() };
        // SAFETY: shard-local lease→token map; this thread is its only accessor.
        let descriptor_lease_tokens = unsafe { &mut *self.descriptor_lease_tokens.get() };
        // SAFETY: `drain_pool_completions` runs on the backend owner thread, the sole accessor to UDP buffers.
        let udp_recv_buffers = unsafe { &mut *self.udp_recv_buffers.get() };
        // SAFETY: `drain_pool_completions` runs on the backend owner thread, the sole accessor to mio tokens.
        let mio_tokens = unsafe { &mut *self.mio_tokens.get() };
        // SAFETY: `drain_pool_completions` runs on the backend owner thread, the sole accessor to token lookup.
        let active_mio_slots = unsafe { &mut *self.active_mio_slots.get() };
        // SAFETY: `drain_pool_completions` runs on the backend owner thread, the sole accessor to free slots.
        let free_slots = unsafe { &mut *self.free_slots.get() };
        // SAFETY: shard-local completion staging; this thread is its only accessor.
        let completed_local = unsafe { &mut *self.completed_local.get() };

        while let Ok(completion) = completed_rx.try_recv() {
            if let Some(slot) = descriptor_lease_tokens
                .iter()
                .position(|token| *token == Some(completion.0))
            {
                self.recycle_slot(
                    slot,
                    &mut SlotTables {
                        pending_ops: &mut *pending_ops,
                        descriptor_leases: &mut *descriptor_leases,
                        extra_descriptor_leases: &mut *extra_descriptor_leases,
                        descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                        udp_recv_buffers: &mut *udp_recv_buffers,
                        mio_tokens: &mut *mio_tokens,
                        active_mio_slots: &mut *active_mio_slots,
                        free_slots: &mut *free_slots,
                    },
                );
            }
            let outstanding = self.blocking_operations.get();
            debug_assert!(outstanding > 0, "untracked blocking I/O completion");
            self.blocking_operations.set(outstanding.saturating_sub(1));
            completed_local.push(completion);
        }
    }
}

impl IoProvider for MioBackend {
    type Completion = (IoToken, Result<CompletionKind, IoError>);

    // mio keeps the correctness-first per-op `dup`: readiness registration is
    // one-entry-per-fd on epoll/kqueue, and the entry disappears only when
    // the registered (dup) fd closes at slot recycle. Routing every op
    // against the resource's original fd makes the second registration fail
    // with EEXIST and strands the first interest (found 2026-11-07,
    // integration_multicore UDP exchange). Provided leases stay uring-only.
    fn submit(&self, op: Op) -> Result<IoToken, IoError> {
        // Acquire the lease before allocating a slot. File operations retain it
        // there until their worker completion is drained by the owner thread.
        let descriptor_lease = if matches!(
            &op,
            Op::Nop
                | Op::Close { .. }
                | Op::Madvise { .. }
                | Op::UnlinkAt { .. }
                | Op::MkdirAt { .. }
                | Op::RenameAt { .. }
                | Op::LinkAt { .. }
                | Op::SymlinkAt { .. }
                | Op::OpenAt { .. }
                | Op::OpenAt2 { .. }
                | Op::Pipe { .. }
                | Op::SetXattrAt { .. }
                | Op::GetXattrAt { .. }
                | Op::SocketBindListener { .. }
                | Op::FutexWait { .. }
                | Op::FutexWake { .. }
                | Op::FutexWaitV { .. }
                | Op::KernelTimeout { .. }
        ) {
            None
        } else {
            match DescriptorLease::acquire(op.as_raw_fd()) {
                Ok(lease) => Some(lease),
                Err(error) => return Err(IoError::Io(error)),
            }
        };

        // SAFETY: The owner thread is the only accessor to token allocation.
        let next_token = unsafe { &mut *self.next_token.get() };
        let token_value = *next_token;
        let Some(incremented) = next_token.checked_add(1) else {
            return Err(IoError::Io(io::Error::other("mio token space exhausted")));
        };
        *next_token = incremented;

        let io_token = self.allocate_io_token()?;
        // SAFETY: mio token, slot, and token-index tables are shard-local and
        // accessed only by this backend's owner thread.
        let poll = unsafe { &mut *self.poll.get() };
        // SAFETY: `submit` runs on this backend's owner thread, the sole accessor to these slots.
        let pending_ops = unsafe { &mut *self.pending_ops.get() };
        // SAFETY: `submit` runs on this backend's owner thread, the sole accessor to descriptor leases.
        let descriptor_leases = unsafe { &mut *self.descriptor_leases.get() };
        // SAFETY: `extra_descriptor_leases` is shard-local and accessed only
        // by this backend's owner thread, like the primary lease table above.
        let extra_descriptor_leases = unsafe { &mut *self.extra_descriptor_leases.get() };
        // SAFETY: `submit` runs on this backend's owner thread, the sole accessor to the lease-token map.
        let descriptor_lease_tokens = unsafe { &mut *self.descriptor_lease_tokens.get() };
        // SAFETY: `submit` runs on this backend's owner thread, the sole accessor to mio tokens.
        let mio_tokens = unsafe { &mut *self.mio_tokens.get() };
        // SAFETY: `submit` runs on this backend's owner thread, the sole accessor to token lookup.
        let active_mio_slots = unsafe { &mut *self.active_mio_slots.get() };
        // SAFETY: `submit` runs on this backend's owner thread, the sole accessor to reusable slots.
        let free_slots = unsafe { &mut *self.free_slots.get() };
        let slot = free_slots.pop().unwrap_or(pending_ops.len());
        let mio_token = Token(token_value);
        Self::ensure_slot_capacity(pending_ops, slot);
        Self::ensure_slot_capacity(descriptor_leases, slot);
        Self::ensure_slot_capacity(extra_descriptor_leases, slot);
        Self::ensure_slot_capacity(descriptor_lease_tokens, slot);
        Self::ensure_slot_capacity(mio_tokens, slot);
        // SAFETY: udp_recv_buffers is shard-local and only accessed by this
        // backend owner thread while submitting operations.
        let udp_recv_buffers = unsafe { &mut *self.udp_recv_buffers.get() };
        Self::ensure_slot_capacity(udp_recv_buffers, slot);

        // Acquire side of the lease ledger: this submit installs the slot's
        // lease, released again exactly once at recycle_slot.
        if descriptor_lease.is_some() {
            self.ledger.lease_acquired();
        }
        descriptor_leases[slot] = descriptor_lease;
        // Dual-descriptor ops (`Op::Splice`): acquire the second lease (dup
        // of `fd_out`) before dispatch; installed into the extra table
        // under the same slot and released with it at recycle. On failure
        // the primary slot install above is rolled back through the same
        // recycle path so the ledger stays balanced.
        let mut extra_lease_pre: Option<crate::io::DescriptorLease> = None;
        if let Op::Splice { fd_out, .. } | Op::Tee { fd_out, .. } = &op {
            match crate::io::DescriptorLease::acquire(*fd_out) {
                Ok(extra) => {
                    extra_lease_pre = Some(extra);
                }
                Err(error) => {
                    // Roll back: recycle the slot (releases primary lease)
                    // and return the dup failure as an admission error.
                    self.recycle_slot(
                        slot,
                        &mut SlotTables {
                            pending_ops: &mut *pending_ops,
                            descriptor_leases: &mut *descriptor_leases,
                            extra_descriptor_leases: &mut *extra_descriptor_leases,
                            descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                            udp_recv_buffers: &mut *udp_recv_buffers,
                            mio_tokens: &mut *mio_tokens,
                            active_mio_slots: &mut *active_mio_slots,
                            free_slots: &mut *free_slots,
                        },
                    );
                    return Err(IoError::Io(error));
                }
            }
        }
        if let Some(extra) = extra_lease_pre.take() {
            Self::ensure_slot_capacity(extra_descriptor_leases, slot);
            extra_descriptor_leases[slot] = Some(extra);
            self.ledger.lease_acquired();
        }
        descriptor_lease_tokens[slot] = Some(io_token);
        mio_tokens[slot] = Some(mio_token);
        active_mio_slots.insert(mio_token, slot);
        let mut registration_error = None;
        let leased_fd = descriptor_leases[slot]
            .as_ref()
            .map(DescriptorLease::as_raw_fd);
        match op {
            Op::UdpRecv { fd, mut buffer } => {
                // Register the UDP socket for read events.
                let effective_fd = leased_fd.unwrap_or(fd);
                let mut source = mio::unix::SourceFd(&effective_fd);
                #[cfg(test)]
                let registration = if self.fail_udp_recv_registration.replace(false) {
                    Err(io::Error::other(
                        "injected UDP receive registration failure",
                    ))
                } else {
                    poll.registry()
                        .register(&mut source, mio_token, mio::Interest::READABLE)
                };
                #[cfg(not(test))]
                let registration =
                    poll.registry()
                        .register(&mut source, mio_token, mio::Interest::READABLE);
                if let Err(error) = registration {
                    registration_error = Some(error);
                }
                // SAFETY: udp_recv_buffers is shard-local and only touched by
                // the owning runtime thread while submitting/draining.
                // `recv_from` takes a safe `&mut [u8]`, so it must never see
                // the uninitialized spare capacity supplied by rent buffers.
                buffer.prepare_for_safe_read();
                // SAFETY: same shard-local `udp_recv_buffers` as at the top of `submit`;
                // this thread is its only accessor.
                let udp_recv_buffers = unsafe { &mut *self.udp_recv_buffers.get() };
                udp_recv_buffers[slot] = Some(buffer);
                pending_ops[slot] = Some((
                    io_token,
                    Op::UdpRecv {
                        fd,
                        buffer: Buffer::empty(),
                    },
                ));
            }
            Op::ReadFile {
                fd: _,
                offset,
                buffer,
            } => {
                let completed_tx = self.completed_tx.clone();
                let thread_pool = self.thread_pool.clone();
                let waker = self.waker.clone();
                let io_token_copy = io_token;
                let worker_lease = descriptor_leases[slot]
                    .as_ref()
                    .expect("accepted file read retains its descriptor lease")
                    .lease();
                let fd_copy = worker_lease.as_raw_fd();
                let offset_copy = offset;
                #[cfg(test)]
                let test_gate = self.blocking_test_gate();
                self.blocking_operations
                    .set(self.blocking_operations.get() + 1);

                thread_pool.execute(move || {
                    #[cfg(test)]
                    if let Some(gate) = &test_gate {
                        gate.before_work();
                    }
                    // SAFETY: `worker_lease` guarantees `fd_copy` remains valid until dropped below.
                    let file = unsafe { borrow_file(fd_copy) };
                    let result = read_file_at(&file, offset_copy, buffer).map_err(IoError::Io);
                    drop(worker_lease);
                    let _ = completed_tx.send((io_token_copy, result));
                    let _ = waker.wake();
                    #[cfg(test)]
                    if let Some(gate) = &test_gate {
                        gate.after_send();
                    }
                });
            }
            Op::WriteFile {
                fd: _,
                offset,
                data,
            } => {
                let completed_tx = self.completed_tx.clone();
                let thread_pool = self.thread_pool.clone();
                let waker = self.waker.clone();
                let io_token_copy = io_token;
                let worker_lease = descriptor_leases[slot]
                    .as_ref()
                    .expect("accepted file write retains its descriptor lease")
                    .lease();
                let fd_copy = worker_lease.as_raw_fd();
                let offset_copy = offset;
                #[cfg(test)]
                let test_gate = self.blocking_test_gate();
                self.blocking_operations
                    .set(self.blocking_operations.get() + 1);

                thread_pool.execute(move || {
                    #[cfg(test)]
                    if let Some(gate) = &test_gate {
                        gate.before_work();
                    }
                    // SAFETY: `worker_lease` guarantees `fd_copy` remains valid until dropped below.
                    let file = unsafe { borrow_file(fd_copy) };
                    let result = write_file_at(&file, offset_copy, data).map_err(IoError::Io);
                    drop(worker_lease);
                    let _ = completed_tx.send((io_token_copy, result));
                    let _ = waker.wake();
                    #[cfg(test)]
                    if let Some(gate) = &test_gate {
                        gate.after_send();
                    }
                });
            }
            Op::WriteVectored {
                fd: _,
                offset,
                shards,
            } => {
                let completed_tx = self.completed_tx.clone();
                let thread_pool = self.thread_pool.clone();
                let waker = self.waker.clone();
                let io_token_copy = io_token;
                let worker_lease = descriptor_leases[slot]
                    .as_ref()
                    .expect("accepted file write retains its descriptor lease")
                    .lease();
                let fd_copy = worker_lease.as_raw_fd();
                let offset_copy = offset;
                #[cfg(test)]
                let test_gate = self.blocking_test_gate();
                self.blocking_operations
                    .set(self.blocking_operations.get() + 1);
                thread_pool.execute(move || {
                    #[cfg(test)]
                    if let Some(gate) = &test_gate {
                        gate.before_work();
                    }
                    // SAFETY: `worker_lease` guarantees `fd_copy` remains valid until dropped below.
                    let result =
                        write_vectored_file(fd_copy, offset_copy, shards).map_err(IoError::Io);
                    drop(worker_lease);
                    let _ = completed_tx.send((io_token_copy, result));
                    let _ = waker.wake();
                    #[cfg(test)]
                    if let Some(gate) = &test_gate {
                        gate.after_send();
                    }
                });
            }
            op => match &op {
                Op::Accept { fd } => {
                    let effective_fd = leased_fd.unwrap_or(*fd);
                    let mut source = mio::unix::SourceFd(&effective_fd);
                    if let Err(e) =
                        poll.registry()
                            .register(&mut source, mio_token, Interest::READABLE)
                    {
                        registration_error = Some(e);
                    } else {
                        pending_ops[slot] = Some((io_token, op));
                    }
                }
                // `ReadRent` differs from `Read` only in who owns the buffer:
                // rent keeps the caller's allocation instead of allocating one
                // at completion time. The readiness registration is identical,
                // which is why the two share one arm.
                Op::Read { fd, .. } | Op::ReadRent { fd, .. } => {
                    let effective_fd = leased_fd.unwrap_or(*fd);
                    let mut source = mio::unix::SourceFd(&effective_fd);
                    if let Err(e) =
                        poll.registry()
                            .register(&mut source, mio_token, Interest::READABLE)
                    {
                        registration_error = Some(e);
                    } else {
                        pending_ops[slot] = Some((io_token, op));
                    }
                }
                Op::WriteStatic { fd, .. }
                | Op::WriteRent { fd, .. }
                | Op::SendZc { fd, .. }
                | Op::SendMsgZc { fd, .. } => {
                    let effective_fd = leased_fd.unwrap_or(*fd);
                    let mut source = mio::unix::SourceFd(&effective_fd);
                    if let Err(e) =
                        poll.registry()
                            .register(&mut source, mio_token, Interest::WRITABLE)
                    {
                        registration_error = Some(e);
                    } else {
                        pending_ops[slot] = Some((io_token, op));
                    }
                }
                Op::ReadVectored { fd, .. } => {
                    let effective_fd = leased_fd.unwrap_or(*fd);
                    let mut source = mio::unix::SourceFd(&effective_fd);
                    if let Err(e) =
                        poll.registry()
                            .register(&mut source, mio_token, Interest::READABLE)
                    {
                        registration_error = Some(e);
                    } else {
                        pending_ops[slot] = Some((io_token, op));
                    }
                }
                Op::Connect { fd, addr: _ } => {
                    let effective_fd = leased_fd.unwrap_or(*fd);
                    let mut source = mio::unix::SourceFd(&effective_fd);
                    if let Err(e) =
                        poll.registry()
                            .register(&mut source, mio_token, Interest::WRITABLE)
                    {
                        registration_error = Some(e);
                    } else {
                        pending_ops[slot] = Some((io_token, op));
                    }
                }
                Op::UdpSend {
                    fd,
                    data: _data,
                    addr: _addr,
                } => {
                    // Register the UDP socket for write events before staging
                    // the operation. A failure is returned by the common cleanup
                    // path below, which releases its lease and reusable slot.
                    let effective_fd = leased_fd.unwrap_or(*fd);
                    let mut source = mio::unix::SourceFd(&effective_fd);
                    #[cfg(test)]
                    let registration = if self.fail_udp_send_registration.replace(false) {
                        Err(io::Error::other("injected UDP send registration failure"))
                    } else {
                        poll.registry()
                            .register(&mut source, mio_token, mio::Interest::WRITABLE)
                    };
                    #[cfg(not(test))]
                    let registration =
                        poll.registry()
                            .register(&mut source, mio_token, mio::Interest::WRITABLE);
                    if let Err(error) = registration {
                        registration_error = Some(error);
                    } else {
                        pending_ops[slot] = Some((io_token, op));
                    }
                }
                // A flush is never issued here. `fsync(2)`/`fdatasync(2)` can
                // block for milliseconds, and running either inline would stall
                // the shard's whole event loop (AGENTS.md MUST NOT #7). The
                // request joins this shard's group-commit queue and is handed to
                // the same thread pool that already carries file reads and
                // writes at the next event-loop boundary.
                Op::Fsync { .. } | Op::Fdatasync { .. } => {
                    let mode = if matches!(op, Op::Fdatasync { .. }) {
                        FlushMode::Data
                    } else {
                        FlushMode::All
                    };
                    // The group owns the acceptance lease outright: it must
                    // outlive every waiter's slot until the syscall returns.
                    match descriptor_leases[slot].as_ref().map(DescriptorLease::lease) {
                        Some(lease) => {
                            if let Err(error) = self.enqueue_flush(io_token, mode, lease) {
                                registration_error = Some(error);
                            }
                        }
                        None => {
                            registration_error = Some(io::Error::other(
                                "flush submission lost its descriptor lease",
                            ));
                        }
                    }
                }
                // `fallocate(2)` and `sync_file_range(2)` can block on
                // storage, so they take the same thread-pool path as file
                // reads/writes instead of running inline on the owner
                // thread. Architecture audit: reuses the existing bounded
                // pool and completion channel; the job holds a cloned
                // descriptor lease, adds no shared state, locks, atomics,
                // or cross-core traffic beyond the pre-existing job handoff.
                Op::Fallocate {
                    offset, len, mode, ..
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted fallocate retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let (offset_copy, len_copy, mode_copy) = (*offset, *len, *mode);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = fallocate_file(fd_copy, offset_copy, len_copy, mode_copy)
                            .map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::WaitId { fd: _, options } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.parking_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted waitid retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let options_copy = *options;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = wait_pidfd_file(fd_copy, options_copy).map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::Tee {
                    fd_in: _,
                    fd_out: _,
                    len,
                    flags,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted tee retains its primary descriptor lease")
                        .lease();
                    let worker_lease_out = extra_descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted tee retains its second descriptor lease")
                        .lease();
                    let fd_in_copy = worker_lease.as_raw_fd();
                    let fd_out_copy = worker_lease_out.as_raw_fd();
                    let (len_copy, flags_copy) = (*len, *flags);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = tee_pipes(fd_in_copy, fd_out_copy, len_copy, flags_copy)
                            .map_err(IoError::Io);
                        drop(worker_lease);
                        drop(worker_lease_out);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::Splice {
                    off_in,
                    off_out,
                    len,
                    flags,
                    ..
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted splice retains its primary descriptor lease")
                        .lease();
                    let worker_lease_out = extra_descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted splice retains its second descriptor lease")
                        .lease();
                    let fd_in_copy = worker_lease.as_raw_fd();
                    let fd_out_copy = worker_lease_out.as_raw_fd();
                    let (off_in_copy, off_out_copy, len_copy, flags_copy) =
                        (*off_in, *off_out, *len, *flags);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = splice_files(
                            fd_in_copy,
                            off_in_copy,
                            fd_out_copy,
                            off_out_copy,
                            len_copy,
                            flags_copy,
                        )
                        .map_err(IoError::Io);
                        drop(worker_lease);
                        drop(worker_lease_out);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::Shutdown { how, .. } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted shutdown retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let how_copy = *how;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = shutdown_socket(fd_copy, how_copy).map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::SyncFileRange {
                    offset,
                    nbytes,
                    flags,
                    ..
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted sync_file_range retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let (offset_copy, nbytes_copy, flags_copy) = (*offset, *nbytes, *flags);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            sync_file_range_file(fd_copy, offset_copy, nbytes_copy, flags_copy)
                                .map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::Statx { mask, .. } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted statx retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let mask_copy = *mask;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = statx_file(fd_copy, mask_copy).map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::SetXattr {
                    name, value, flags, ..
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted setxattr retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let name_copy = name.clone();
                    let value_copy = value.clone();
                    let flags_copy = *flags;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = set_xattr_file(fd_copy, &name_copy, &value_copy, flags_copy)
                            .map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::GetXattr { name, buf_len, .. } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted getxattr retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let name_copy = name.clone();
                    let buf_len_copy = *buf_len;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            get_xattr_file(fd_copy, &name_copy, buf_len_copy).map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::SetXattrAt {
                    path,
                    name,
                    value,
                    flags,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let path_owned = path.clone();
                    let name_owned = name.clone();
                    let value_owned = value.clone();
                    let flags_copy = *flags;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            set_xattr_at_path(&path_owned, &name_owned, &value_owned, flags_copy)
                                .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::GetXattrAt {
                    path,
                    name,
                    buf_len,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let path_owned = path.clone();
                    let name_owned = name.clone();
                    let buf_len_copy = *buf_len;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = get_xattr_at_path(&path_owned, &name_owned, buf_len_copy)
                            .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::RemoveXattr { name, .. } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted removexattr retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let name_copy = name.clone();
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = remove_xattr_file(fd_copy, &name_copy).map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::ListXattr { buf_len, .. } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted listxattr retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let buf_len_copy = *buf_len;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = list_xattr_file(fd_copy, buf_len_copy).map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::Ftruncate { len, .. } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted ftruncate retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let len_copy = *len;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = ftruncate_file(fd_copy, len_copy).map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::Fadvise {
                    offset,
                    len,
                    advice,
                    ..
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let worker_lease = descriptor_leases[slot]
                        .as_ref()
                        .expect("accepted fadvise retains its descriptor lease")
                        .lease();
                    let fd_copy = worker_lease.as_raw_fd();
                    let (offset_copy, len_copy, advice_copy) = (*offset, *len, *advice);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = fadvise_file(fd_copy, offset_copy, len_copy, advice_copy)
                            .map_err(IoError::Io);
                        drop(worker_lease);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::FutexWait {
                    addr,
                    val,
                    mask,
                    futex_flags,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.parking_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let (addr_copy, val_copy, mask_copy, flags_copy) =
                        (*addr, *val, *mask, *futex_flags);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            futex_bridge(addr_copy, val_copy, mask_copy, flags_copy, false)
                                .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::FutexWake {
                    addr,
                    val,
                    mask,
                    futex_flags,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let (addr_copy, val_copy, mask_copy, flags_copy) =
                        (*addr, *val, *mask, *futex_flags);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = futex_bridge(addr_copy, val_copy, mask_copy, flags_copy, true)
                            .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::FutexWaitV { entries } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.parking_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let owned: Vec<(usize, u64, u32)> = entries
                        .iter()
                        .map(|e| (e.addr, e.val, e.futex_flags))
                        .collect();
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = futex_waitv_bridge(&owned).map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::KernelTimeout { duration } => {
                    #[cfg(target_os = "linux")]
                    {
                        // Deadline-queue path: the pending op occupies its slot
                        // (so cancel and the termination resource counts see
                        // it) and the deadline rides the shard-local
                        // `io_timers` list. `park` shortens its wait to the
                        // nearest deadline; expiry is delivered by
                        // `deliver_expired_io_timers` with no thread parked.
                        let deadline = std::time::Instant::now() + *duration;
                        pending_ops[slot] = Some((io_token, op));
                        // SAFETY: shard-local timer list; submit runs on the
                        // owning event-loop thread.
                        unsafe { &mut *self.io_timers.get() }.push((deadline, slot, io_token));
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        // Non-Linux never reaches a timer: the promise there is
                        // `Unsupported`, delivered as an immediate completion.
                        let completed_tx = self.completed_tx.clone();
                        let thread_pool = self.parking_pool.clone();
                        let waker = self.waker.clone();
                        let io_token_copy = io_token;
                        let _ = duration;
                        #[cfg(test)]
                        let test_gate = self.blocking_test_gate();
                        self.blocking_operations
                            .set(self.blocking_operations.get() + 1);
                        thread_pool.execute(move || {
                            #[cfg(test)]
                            if let Some(gate) = &test_gate {
                                gate.before_work();
                            }
                            let result = Err(IoError::Io(io::Error::new(
                                io::ErrorKind::Unsupported,
                                "kernel timeout requires Linux",
                            )));
                            let _ = completed_tx.send((io_token_copy, result));
                            let _ = waker.wake();
                            #[cfg(test)]
                            if let Some(gate) = &test_gate {
                                gate.after_send();
                            }
                        });
                    }
                }
                Op::Madvise { addr, len, advice } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let (addr_copy, len_copy, advice_copy) = (*addr, *len, *advice);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            madvise_range(addr_copy, len_copy, advice_copy).map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::UnlinkAt { dirfd, path, flags } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let (dirfd_copy, flags_copy) = (*dirfd, *flags);
                    let path_owned = path.clone();
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            unlink_at_path(dirfd_copy, path_owned, flags_copy).map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::MkdirAt { dirfd, path, mode } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let (dirfd_copy, mode_copy) = (*dirfd, *mode);
                    let path_owned = path.clone();
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            mkdir_at_path(dirfd_copy, path_owned, mode_copy).map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::RenameAt {
                    olddirfd,
                    oldpath,
                    newdirfd,
                    newpath,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let (old_dir_copy, new_dir_copy) = (*olddirfd, *newdirfd);
                    let (old_owned, new_owned) = (oldpath.clone(), newpath.clone());
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            rename_at_paths(old_dir_copy, old_owned, new_dir_copy, new_owned)
                                .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::LinkAt {
                    olddirfd,
                    oldpath,
                    newdirfd,
                    newpath,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let (old_dir_copy, new_dir_copy) = (*olddirfd, *newdirfd);
                    let (old_owned, new_owned) = (oldpath.clone(), newpath.clone());
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            link_at_paths(old_dir_copy, old_owned, new_dir_copy, new_owned)
                                .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::SymlinkAt {
                    target,
                    newdirfd,
                    linkpath,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let new_dir_copy = *newdirfd;
                    let (target_owned, link_owned) = (target.clone(), linkpath.clone());
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = symlink_at_paths(target_owned, new_dir_copy, link_owned)
                            .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::OpenAt {
                    dirfd,
                    path,
                    flags,
                    mode,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let dir_copy = *dirfd;
                    let owned = path.clone();
                    let (flags_copy, mode_copy) = (*flags, *mode);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = open_at_path(dir_copy, owned, flags_copy, mode_copy)
                            .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::OpenAt2 { dirfd, path, how } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let dir_copy = *dirfd;
                    let owned = path.clone();
                    let how_copy = *how;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = open_at2_path(dir_copy, owned, how_copy).map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::Pipe { flags } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let flags_copy = *flags;
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result = pipe_pair(flags_copy).map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::SocketBindListener {
                    addr,
                    backlog,
                    reuse_port,
                } => {
                    let completed_tx = self.completed_tx.clone();
                    let thread_pool = self.thread_pool.clone();
                    let waker = self.waker.clone();
                    let io_token_copy = io_token;
                    let addr_copy = *addr;
                    let (backlog_copy, reuse_port_copy) = (*backlog, *reuse_port);
                    #[cfg(test)]
                    let test_gate = self.blocking_test_gate();
                    self.blocking_operations
                        .set(self.blocking_operations.get() + 1);
                    thread_pool.execute(move || {
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.before_work();
                        }
                        let result =
                            bind_tcp_listener_socket(addr_copy, backlog_copy, reuse_port_copy)
                                .map(|fd| CompletionKind::SocketBindListener { fd })
                                .map_err(IoError::Io);
                        let _ = completed_tx.send((io_token_copy, result));
                        let _ = waker.wake();
                        #[cfg(test)]
                        if let Some(gate) = &test_gate {
                            gate.after_send();
                        }
                    });
                }
                Op::Close { fd } => {
                    let result = {
                        // SAFETY: Close consumes the raw fd for this operation;
                        // callers must not use it after submitting Op::Close.
                        let res = unsafe { libc::close(*fd) };
                        if res == -1 {
                            Err(IoError::Io(io::Error::last_os_error()))
                        } else {
                            Ok(CompletionKind::Close)
                        }
                    };
                    self.complete_local((io_token, result));
                    self.recycle_slot(
                        slot,
                        &mut SlotTables {
                            pending_ops: &mut *pending_ops,
                            descriptor_leases: &mut *descriptor_leases,
                            extra_descriptor_leases: &mut *extra_descriptor_leases,
                            descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                            udp_recv_buffers: &mut *udp_recv_buffers,
                            mio_tokens: &mut *mio_tokens,
                            active_mio_slots: &mut *active_mio_slots,
                            free_slots: &mut *free_slots,
                        },
                    );
                }
                Op::PollAdd {
                    fd,
                    events,
                    multishot: _,
                } => {
                    // Register fd with mio for readiness polling
                    let effective_fd = leased_fd.unwrap_or(*fd);
                    let mut source = mio::unix::SourceFd(&effective_fd);
                    let events_u32 = *events;
                    let interest = if events_u32 & libc::POLLIN as u32 != 0 {
                        Interest::READABLE
                    } else if events_u32 & libc::POLLOUT as u32 != 0 {
                        Interest::WRITABLE
                    } else {
                        Interest::READABLE | Interest::WRITABLE
                    };
                    if let Err(e) = poll.registry().register(&mut source, mio_token, interest) {
                        registration_error = Some(e);
                    } else {
                        pending_ops[slot] = Some((io_token, op));
                    }
                }
                // Multishot receive is a completion-model operation that
                // needs a provided buffer ring; it cannot be expressed as a
                // readiness registration. Reject it explicitly so a
                // mis-routed op fails loudly instead of panicking or
                // silently degrading semantics.
                Op::RecvMultishot { .. } | Op::ReadMultishot { .. } => {
                    self.recycle_slot(
                        slot,
                        &mut SlotTables {
                            pending_ops: &mut *pending_ops,
                            descriptor_leases: &mut *descriptor_leases,
                            extra_descriptor_leases: &mut *extra_descriptor_leases,
                            descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                            udp_recv_buffers: &mut *udp_recv_buffers,
                            mio_tokens: &mut *mio_tokens,
                            active_mio_slots: &mut *active_mio_slots,
                            free_slots: &mut *free_slots,
                        },
                    );
                    self.recycle_io_slot(io_token);
                    return Err(IoError::Other(
                        "Multishot receive/read requires the io_uring backend".into(),
                    ));
                }
                Op::FixedFdInstall { .. } => {
                    // Ring-only registered-table op: this backend has no
                    // fixed-file table to install from (a plain dup is the
                    // documented substitute). Refuse token-less at submit.
                    self.recycle_slot(
                        slot,
                        &mut SlotTables {
                            pending_ops: &mut *pending_ops,
                            descriptor_leases: &mut *descriptor_leases,
                            extra_descriptor_leases: &mut *extra_descriptor_leases,
                            descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                            udp_recv_buffers: &mut *udp_recv_buffers,
                            mio_tokens: &mut *mio_tokens,
                            active_mio_slots: &mut *active_mio_slots,
                            free_slots: &mut *free_slots,
                        },
                    );
                    self.recycle_io_slot(io_token);
                    // Documented refusal kind: the sibling unsupported ops
                    // (open_at/metadata/xattr/file ops) all surface
                    // `Unsupported`, and `AsyncFile::install_fd`'s mapping
                    // table promises the same on this backend.
                    return Err(IoError::Io(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "FixedFdInstall requires the io_uring backend",
                    )));
                }
                _ => {
                    registration_error = Some(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Operation not supported by the mio readiness backend",
                    ));
                }
            },
        };

        // Acquire side of the pending-op ledger: exactly the arms above that
        // admitted the operation leave `pending_ops[slot]` occupied (recycled
        // slots are always empty on entry). Failed-registration and
        // unsupported arms never install; `Op::Close` completes inline without
        // ever going pending.
        if pending_ops[slot].is_some() {
            self.ledger.op_acquired();
        }

        // Registration failures and unsupported operations do not leave a
        // pending slot. File/flush jobs retain theirs until owner drain.
        if let Some(error) = registration_error {
            self.recycle_slot(
                slot,
                &mut SlotTables {
                    pending_ops: &mut *pending_ops,
                    descriptor_leases: &mut *descriptor_leases,
                    extra_descriptor_leases: &mut *extra_descriptor_leases,
                    descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                    udp_recv_buffers: &mut *udp_recv_buffers,
                    mio_tokens: &mut *mio_tokens,
                    active_mio_slots: &mut *active_mio_slots,
                    free_slots: &mut *free_slots,
                },
            );
            self.recycle_io_slot(io_token);
            return Err(IoError::Io(error));
        }

        Ok(io_token)
    }

    fn pending_operation_count(&self) -> usize {
        // SAFETY: queried only by the owning fallback event-loop thread.
        let pending = unsafe { &*self.pending_ops.get() }
            .iter()
            .filter(|entry| entry.is_some())
            .count();
        // Flush requests waiting for the next event-loop boundary to dispatch
        // their group are accepted work the owner still owes a completion.
        // SAFETY: same owner-thread-only query; `flush_groups` is shard-local.
        let flushes = unsafe { &*self.flush_groups.get() }
            .iter()
            .map(|group| group.waiters.len())
            .sum::<usize>();
        // SAFETY: same owner-thread-only query; `completed_local` is shard-local.
        let completed = unsafe { &*self.completed_local.get() }.len();
        // Pool jobs and already-published channel completions remain outstanding
        // until this owner drains them, independent of channel capacity.
        pending + flushes + completed + self.blocking_operations.get()
    }

    fn retained_descriptor_count(&self) -> usize {
        // SAFETY: queried only by the owning fallback event-loop thread at
        // termination, while all backend storage is owner-thread exclusive.
        let leases = unsafe { &*self.descriptor_leases.get() }
            .iter()
            .filter(|lease| lease.is_some())
            .count();
        // Accepted descriptors may be held by a completion until the owner
        // consumes it; count those independently from operation leases.
        // SAFETY: the completion vector is owner-thread exclusive here.
        let accepted = unsafe { &*self.completed_local.get() }
            .iter()
            .filter(|(_, result)| matches!(result, Ok(CompletionKind::Accept { .. })))
            .count();
        // File and flush workers hold a shared lease until their syscall ends;
        // the owner slot retains its own lease until the completion is drained.
        // A flush group's lease shares one of those slot-owned descriptors, so
        // it must not be counted as another descriptor.
        leases + accepted
    }

    fn resource_balance(&self) -> crate::io::ResourceBalanceSnapshot {
        // SAFETY: termination-time query on the owning thread, after the
        // event loop stopped mutating the shard-local tables.
        let live_leases = unsafe { &*self.descriptor_leases.get() }
            .iter()
            .filter(|lease| lease.is_some())
            .count();
        let live_ops =
            // SAFETY: termination-time query on the owning thread, after the
            // event loop stopped mutating the shard-local pending-op table.
            unsafe { &*self.pending_ops.get() }
                .iter()
                .filter(|entry| entry.is_some())
                .count();
        self.ledger.snapshot(live_leases, live_ops)
    }

    fn cancel(&self, token: IoToken) -> bool {
        // SAFETY: `cancel` runs on the owning event-loop thread, so `poll` is ours alone.
        let poll = unsafe { &mut *self.poll.get() };
        // SAFETY: shard-local pending-op slots, mutated only on this owner thread.
        let pending_ops = unsafe { &mut *self.pending_ops.get() };
        let Some((slot, entry)) = pending_ops
            .iter_mut()
            .enumerate()
            .find(|(_, entry)| entry.as_ref().is_some_and(|(id, _)| *id == token))
        else {
            return false;
        };
        let op_fd = entry.as_ref().and_then(|(_, op)| match op {
            Op::Nop
            | Op::Madvise { .. }
            | Op::UnlinkAt { .. }
            | Op::MkdirAt { .. }
            | Op::RenameAt { .. }
            | Op::LinkAt { .. }
            | Op::SymlinkAt { .. }
            | Op::OpenAt { .. }
            | Op::OpenAt2 { .. }
            | Op::Pipe { .. }
            | Op::SetXattrAt { .. }
            | Op::GetXattrAt { .. }
            | Op::SocketBindListener { .. }
            | Op::FutexWait { .. }
            | Op::FutexWake { .. }
            | Op::FutexWaitV { .. }
            | Op::KernelTimeout { .. } => None,
            other => Some(other.as_raw_fd()),
        });
        // SAFETY: read-only borrow of the shard-local lease table for this slot.
        let fd = unsafe { &*self.descriptor_leases.get() }[slot]
            .as_ref()
            .map(DescriptorLease::as_raw_fd)
            .or(op_fd)
            .unwrap_or(-1);
        // SAFETY: `cancel` runs on the owning event-loop thread, the sole accessor to `mio_tokens`.
        let has_mio_token = unsafe { (&*self.mio_tokens.get())[slot].is_some() };
        let mut source = mio::unix::SourceFd(&fd);
        if has_mio_token {
            let _ = poll.registry().deregister(&mut source);
        }
        // A pending `Op::KernelTimeout` also owns an entry in the shard-local
        // deadline list; removing it here is part of the same cancel, so an
        // expired deadline can never deliver a completion for a recycled slot.
        // SAFETY: shard-local timer list; `cancel` runs on the owner thread.
        unsafe { &mut *self.io_timers.get() }.retain(|&(_, timer_slot, _)| timer_slot != slot);
        // SAFETY: deregistration has completed, and this owner thread is the sole accessor to descriptor leases.
        let descriptor_leases = unsafe { &mut *self.descriptor_leases.get() };
        // SAFETY: `extra_descriptor_leases` is shard-local and accessed only
        // by this backend's owner thread, like the primary lease table above.
        let extra_descriptor_leases = unsafe { &mut *self.extra_descriptor_leases.get() };
        // SAFETY: `cancel` runs on the owning event-loop thread, the sole accessor to the lease-token map.
        let descriptor_lease_tokens = unsafe { &mut *self.descriptor_lease_tokens.get() };
        // SAFETY: `cancel` runs on the owning event-loop thread, the sole accessor to UDP receive buffers.
        let udp_recv_buffers = unsafe { &mut *self.udp_recv_buffers.get() };
        // SAFETY: `cancel` runs on the owning event-loop thread, the sole accessor to mio tokens.
        let mio_tokens = unsafe { &mut *self.mio_tokens.get() };
        // SAFETY: `cancel` runs on the owning event-loop thread, the sole accessor to token lookup.
        let active_mio_slots = unsafe { &mut *self.active_mio_slots.get() };
        // SAFETY: `cancel` runs on the owning event-loop thread, the sole accessor to free slots.
        let free_slots = unsafe { &mut *self.free_slots.get() };
        self.recycle_slot(
            slot,
            &mut SlotTables {
                pending_ops: &mut *pending_ops,
                descriptor_leases: &mut *descriptor_leases,
                extra_descriptor_leases: &mut *extra_descriptor_leases,
                descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                udp_recv_buffers: &mut *udp_recv_buffers,
                mio_tokens: &mut *mio_tokens,
                active_mio_slots: &mut *active_mio_slots,
                free_slots: &mut *free_slots,
            },
        );
        true
    }

    /// Block until a readiness notification arrives or `timeout` elapses.
    ///
    /// Returns the number of completions available after the wait: the events
    /// harvested here plus anything the file thread pool produced. A return of
    /// 0 means the timeout fired with nothing ready.
    ///
    /// This is the missing piece for macOS: the default `IoProvider::park` is
    /// a no-op returning 0, so a `MioBackend` worker with no ready work spun
    /// at 100% CPU instead of sleeping. `mio::Poll::poll` is exactly the
    /// blocking primitive needed here, and on both `epoll` and `kqueue` it
    /// parks the thread in the kernel.
    ///
    /// Harvested events are left in the shared `events` buffer and flagged via
    /// `park_left_events`, because the runtime's next call is the drain.
    fn park(&self, timeout: Duration) -> usize {
        // Event-loop boundary: close every open flush group so its syscall is
        // queued before this thread blocks. Without this, a shard whose only
        // outstanding work is a flush would sleep until the pool happened to
        // wake it.
        self.dispatch_flush_groups();
        self.drain_pool_completions();
        self.deliver_expired_io_timers();
        // SAFETY: `park` runs on the owning event-loop thread, so `poll` is ours alone.
        let poll = unsafe { &mut *self.poll.get() };
        // SAFETY: events is shard-local and reused across park calls; poll()
        // fully re-initializes it each time.
        let events = unsafe { &mut *self.events.get() };
        // SAFETY: completed_local is shard-local and only touched by this
        // backend owner thread; park() runs on that thread.
        let completed = unsafe { &*self.completed_local.get() }.len();

        // Nothing to wait for if the pool already produced work.
        if completed != 0 {
            self.park_left_events.set(false);
            self.assert_ledger_balanced("mio park (pool completions ready)");
            return completed;
        }

        // A zero timeout would busy-loop; mio treats `None` as "block forever".
        // When timeout is zero, use a 100µs floor. When timeout > 0, use the requested
        // timeout directly. Waker interrupts wake immediately without waiting for timeout.
        let wait = if timeout.is_zero() {
            Duration::from_micros(100)
        } else {
            timeout
        };
        // A pending kernel timeout owns a deadline on this shard: never sleep
        // past it (no thread sleeps for the timeout itself). `max(50µs)` keeps
        // an already-nearly-due deadline from turning into a zero-timeout spin.
        let wait = match self.next_io_timer_deadline() {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                wait.min(remaining.max(Duration::from_micros(50)))
            }
            None => wait,
        };
        // `Poll::poll` in mio 1.0 returns `io::Result<()>`, so the event count
        // is read back from the shared buffer instead of from the return value.
        let parked = match poll.poll(events, Some(wait)) {
            Ok(()) => {
                // A count of 1, not the true event count: the caller only asks
                // "is there work", and a fabricated count would corrupt
                // `park_completions`.
                let readiness = if events.is_empty() { 0 } else { 1 };
                self.park_left_events.set(readiness != 0);
                readiness + completed
            }
            Err(error) => {
                eprintln!("mio park poll error: {error}");
                self.park_left_events.set(false);
                0
            }
        };
        // Deadlines that elapsed during the wait complete now, so the caller's
        // next drain sees them (and a non-zero return wakes the shard loop).
        let parked = parked + self.deliver_expired_io_timers();
        self.assert_ledger_balanced("mio park tail");
        parked
    }

    fn cancel_all(&self) {
        // SAFETY: shard-local lease→token map, read on the owning event-loop thread.
        let tokens = unsafe { &*self.descriptor_lease_tokens.get() }
            .iter()
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        for token in tokens {
            let _ = self.cancel(token);
        }
    }

    fn drain_completions(&self) -> TaskPoll<Vec<Self::Completion>> {
        // Event-loop boundary: this is where a shard decides the set of flushes
        // that share one syscall. Everything requested since the previous
        // boundary is closed here and handed to the file thread pool.
        self.dispatch_flush_groups();
        self.drain_pool_completions();
        self.deliver_expired_io_timers();
        // SAFETY: We have exclusive, single-threaded access.
        let poll = unsafe { &mut *self.poll.get() };
        // SAFETY: `events` is shard-local; `drain_completions` runs on the owning thread.
        let events = unsafe { &mut *self.events.get() };
        // SAFETY: shard-local pending-op slots; this thread is their only accessor.
        let pending_ops = unsafe { &mut *self.pending_ops.get() };
        // SAFETY: shard-local descriptor leases; this thread is their only accessor.
        let descriptor_leases = unsafe { &mut *self.descriptor_leases.get() };
        // SAFETY: `extra_descriptor_leases` is shard-local and accessed only
        // by this backend's owner thread, like the primary lease table above.
        let extra_descriptor_leases = unsafe { &mut *self.extra_descriptor_leases.get() };
        // SAFETY: shard-local lease→token map; this thread is its only accessor.
        let descriptor_lease_tokens = unsafe { &mut *self.descriptor_lease_tokens.get() };
        // SAFETY: `drain_completions` runs on the backend owner thread, the sole accessor to UDP buffers.
        let udp_recv_buffers = unsafe { &mut *self.udp_recv_buffers.get() };
        // SAFETY: `drain_completions` runs on the backend owner thread, the sole accessor to mio tokens.
        let mio_tokens = unsafe { &mut *self.mio_tokens.get() };
        // SAFETY: `drain_completions` runs on the backend owner thread, the sole accessor to token lookup.
        let active_mio_slots = unsafe { &mut *self.active_mio_slots.get() };
        // SAFETY: `drain_completions` runs on the backend owner thread, the sole accessor to free slots.
        let free_slots = unsafe { &mut *self.free_slots.get() };
        // SAFETY: shard-local completion staging; this thread is its only accessor.
        let completed_local = unsafe { &mut *self.completed_local.get() };

        let mut completions = mem::take(completed_local);

        // Poll for events non-blockingly to avoid delays — unless park()
        // already harvested them, in which case re-polling would clear the
        // buffer and lose them.
        let park_delivered = self.park_left_events.replace(false);
        if !park_delivered {
            match poll.poll(events, Some(Duration::from_millis(0))) {
                Ok(_) => {}
                Err(e) => {
                    // An error from poll is serious, but we'll just log it for now.
                    eprintln!("mio poll error: {e}");
                    self.assert_ledger_balanced("mio drain tail (poll error)");
                    return if completions.is_empty() {
                        TaskPoll::Ready(Vec::new())
                    } else {
                        TaskPoll::Ready(completions)
                    };
                }
            }
        }
        // First, handle any events from mio
        for event in events.iter() {
            let mio_token = event.token();
            let Some(slot) = active_mio_slots.get(&mio_token).copied() else {
                // A canceled/recycled slot may still have an older event in
                // this harvested batch. Mio tokens are unique, so ignore it.
                continue;
            };
            if let Some((io_token, op)) = pending_ops.get_mut(slot).and_then(Option::take) {
                // The take is this operation's exit from the pending set:
                // count it released here. A WouldBlock requeue reinstalls the
                // slot below and counts the acquire again, so the balance
                // holds at every boundary either way.
                self.ledger.op_released();
                let leased_fd = descriptor_leases
                    .get(slot)
                    .and_then(Option::as_ref)
                    .map(DescriptorLease::as_raw_fd);
                // fd-less ops (Nop/Madvise) were never registered; every
                // other op deregisters on its leased (or raw) fd.
                let op_fd = match &op {
                    Op::Nop
                    | Op::Madvise { .. }
                    | Op::UnlinkAt { .. }
                    | Op::MkdirAt { .. }
                    | Op::RenameAt { .. }
                    | Op::LinkAt { .. }
                    | Op::SymlinkAt { .. }
                    | Op::OpenAt { .. }
                    | Op::OpenAt2 { .. }
                    | Op::Pipe { .. }
                    | Op::SetXattrAt { .. }
                    | Op::GetXattrAt { .. }
                    | Op::SocketBindListener { .. }
                    | Op::FutexWait { .. }
                    | Op::FutexWake { .. }
                    | Op::FutexWaitV { .. }
                    | Op::KernelTimeout { .. } => None,
                    other => Some(leased_fd.unwrap_or_else(|| other.as_raw_fd())),
                };
                if let Some(raw_fd) = op_fd {
                    let mut source = SourceFd(&raw_fd);
                    let _ = poll.registry().deregister(&mut source);
                }

                // Match by value so the rent arms can move the caller's buffer
                // out and back without a payload copy, and so a WouldBlock
                // requeue reconstructs the op from its own fields instead of
                // deep-cloning the payload (`Buffer::clone` copies bytes).
                let result = match op {
                    Op::Accept { fd } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        // The file descriptor is a listening socket, so we can accept a connection.
                        match syscall_accept(effective_fd) {
                            Ok((new_fd, addr)) => Ok(CompletionKind::Accept {
                                // SAFETY: syscall_accept returns a fresh owned
                                // descriptor on success.
                                fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(new_fd) },
                                addr: Some(addr),
                            }),
                            Err(e) => Err(IoError::Io(e)),
                        }
                    }
                    // Rent read: the buffer is the caller's own allocation, so
                    // the kernel writes straight into it and no second copy is
                    // needed. The buffer's spare capacity is uninitialized;
                    // `read` only writes it, and the length is published only
                    // after the syscall reports success.
                    Op::ReadRent { fd, mut buffer } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        let mut requeue = false;
                        // The loop returns a count so `buffer` stays owned past
                        // it; the completion variant consumes the buffer only
                        // after the requeue decision has been made.
                        let bytes = loop {
                            // Same window contract as the io_uring backend: the
                            // kernel fills exactly `read_window()` bytes and
                            // completion publishes through `publish_read_len`.
                            let max_read = buffer.read_window();
                            // SAFETY: `as_mut_ptr` + `read_window()` describe
                            // exactly the writable region of the allocation.
                            // libc::read writes at most that many bytes and
                            // never reads them.
                            let ret = unsafe {
                                libc::read(
                                    effective_fd,
                                    buffer.as_mut_ptr() as *mut libc::c_void,
                                    max_read,
                                )
                            };
                            if ret < 0 {
                                let err = io::Error::last_os_error();
                                if err.kind() == io::ErrorKind::Interrupted {
                                    continue;
                                }
                                if err.kind() == io::ErrorKind::WouldBlock {
                                    requeue = true;
                                }
                                break Err(IoError::Io(err));
                            }
                            break Ok(ret as usize);
                        };
                        // Requeue while `buffer` is still owned; only the
                        // non-requeue path is allowed to consume it.
                        if requeue {
                            match self.register_after_would_block(
                                poll,
                                effective_fd,
                                mio_token,
                                Interest::READABLE,
                            ) {
                                Ok(()) => {
                                    pending_ops[slot] =
                                        Some((io_token, Op::ReadRent { fd, buffer }));
                                    self.ledger.op_acquired();
                                    continue;
                                }
                                Err(error) => Err(IoError::Io(error)),
                            }
                        } else {
                            match bytes {
                                Ok(bytes_read) => match publish_read_len(&mut buffer, bytes_read) {
                                    Ok(()) => Ok(CompletionKind::ReadRent { buffer }),
                                    Err(error) => Err(error),
                                },
                                Err(error) => Err(error),
                            }
                        }
                    }
                    Op::Read { fd, offset, len } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        let mut buffer = Buffer::with_capacity(len);
                        let mut requeue = false;
                        let mut result = loop {
                            // SAFETY: buffer has at least `len` capacity and
                            // libc::read writes at most that many bytes.
                            let ret = unsafe {
                                libc::read(
                                    effective_fd,
                                    buffer.as_mut_ptr() as *mut libc::c_void,
                                    len,
                                )
                            };
                            if ret < 0 {
                                let err = io::Error::last_os_error();
                                if err.kind() == io::ErrorKind::Interrupted {
                                    continue;
                                }
                                if err.kind() == io::ErrorKind::WouldBlock {
                                    requeue = true;
                                }
                                break Err(IoError::Io(err));
                            } else {
                                let bytes_read = ret as usize;
                                match publish_read_len(&mut buffer, bytes_read) {
                                    Ok(()) => {
                                        break Ok(CompletionKind::Read {
                                            bytes_read,
                                            data: buffer,
                                        })
                                    }
                                    Err(error) => break Err(error),
                                }
                            }
                        };

                        if requeue {
                            match self.register_after_would_block(
                                poll,
                                effective_fd,
                                mio_token,
                                Interest::READABLE,
                            ) {
                                Ok(()) => {
                                    // Reconstruct from the arm's own fields. The old
                                    // `op.clone()` deep-copied `Buffer` (payload copy)
                                    // to re-arm a read that had not produced a byte yet.
                                    // `Op::Read` carries only a length, so re-arming it
                                    // is free. The old `op.clone()` still walked the
                                    // `Buffer` clone path for the other variants.
                                    pending_ops[slot] =
                                        Some((io_token, Op::Read { fd, offset, len }));
                                    self.ledger.op_acquired();
                                    continue;
                                }
                                Err(error) => result = Err(IoError::Io(error)),
                            }
                        }

                        result
                    }
                    // Rent write: same partial-write loop as `Write`, but the
                    // payload is the caller's own buffer and it is returned on
                    // completion instead of being dropped.
                    Op::WriteRent { fd, data } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        let mut written = 0usize;
                        let mut requeue = false;
                        let mut write_error = None;
                        // The loop reports progress instead of building the
                        // completion, so `data` stays owned until after the
                        // requeue decision.
                        loop {
                            let remaining = &data[written..];
                            if remaining.is_empty() {
                                break;
                            }
                            // SAFETY: `remaining` is initialized and live for the
                            // call; the accepted descriptor lease keeps `effective_fd`
                            // valid. Socket writes suppress SIGPIPE in the syscall.
                            let ret = unsafe {
                                write_no_sigpipe(
                                    effective_fd,
                                    remaining.as_ptr() as *const libc::c_void,
                                    remaining.len(),
                                )
                            };
                            if ret < 0 {
                                let err = io::Error::last_os_error();
                                if err.kind() == io::ErrorKind::Interrupted {
                                    continue;
                                }
                                if err.kind() == io::ErrorKind::WouldBlock && written == 0 {
                                    requeue = true;
                                    break;
                                }
                                if written == 0 {
                                    write_error = Some(err);
                                }
                                // A partial write followed by an error is a
                                // successful partial write, not a failure of the
                                // whole operation.
                                break;
                            }
                            written += ret as usize;
                            if written == data.len() {
                                break;
                            }
                        }

                        if requeue {
                            match self.register_after_would_block(
                                poll,
                                effective_fd,
                                mio_token,
                                Interest::WRITABLE,
                            ) {
                                Ok(()) => {
                                    pending_ops[slot] =
                                        Some((io_token, Op::WriteRent { fd, data }));
                                    self.ledger.op_acquired();
                                    continue;
                                }
                                Err(error) => Err(IoError::Io(error)),
                            }
                        } else if let Some(error) = write_error {
                            Err(IoError::Io(error))
                        } else {
                            Ok(CompletionKind::WriteRent {
                                bytes_written: written,
                                data,
                            })
                        }
                    }
                    Op::SendZc { fd, data } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        let mut written = 0usize;
                        let mut requeue = false;
                        let mut write_error = None;
                        loop {
                            let remaining = &data[written..];
                            if remaining.is_empty() {
                                break;
                            }
                            // SAFETY: `remaining` points to a live slice of `data`; `effective_fd` is kept valid
                            // by the operation's descriptor lease. `write_no_sigpipe` suppresses SIGPIPE on sockets.
                            let ret = unsafe {
                                write_no_sigpipe(
                                    effective_fd,
                                    remaining.as_ptr() as *const libc::c_void,
                                    remaining.len(),
                                )
                            };
                            if ret < 0 {
                                let err = io::Error::last_os_error();
                                if err.kind() == io::ErrorKind::Interrupted {
                                    continue;
                                }
                                if err.kind() == io::ErrorKind::WouldBlock && written == 0 {
                                    requeue = true;
                                    break;
                                }
                                if written == 0 {
                                    write_error = Some(err);
                                }
                                break;
                            }
                            written += ret as usize;
                            if written == data.len() {
                                break;
                            }
                        }

                        if requeue {
                            match self.register_after_would_block(
                                poll,
                                effective_fd,
                                mio_token,
                                Interest::WRITABLE,
                            ) {
                                Ok(()) => {
                                    pending_ops[slot] = Some((io_token, Op::SendZc { fd, data }));
                                    self.ledger.op_acquired();
                                    continue;
                                }
                                Err(error) => Err(IoError::Io(error)),
                            }
                        } else if let Some(error) = write_error {
                            Err(IoError::Io(error))
                        } else {
                            Ok(CompletionKind::SendZc {
                                bytes_written: written,
                                data,
                            })
                        }
                    }
                    Op::WriteStatic { fd, data } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        let mut written = 0usize;
                        let mut requeue = false;
                        let mut result = loop {
                            let remaining = &data[written..];
                            if remaining.is_empty() {
                                break Ok(CompletionKind::Write {
                                    bytes_written: written,
                                });
                            }
                            // SAFETY: `remaining` is initialized and live for the
                            // call; the accepted descriptor lease keeps `effective_fd`
                            // valid. Socket writes suppress SIGPIPE in the syscall.
                            let ret = unsafe {
                                write_no_sigpipe(
                                    effective_fd,
                                    remaining.as_ptr() as *const libc::c_void,
                                    remaining.len(),
                                )
                            };
                            if ret < 0 {
                                let err = io::Error::last_os_error();
                                if err.kind() == io::ErrorKind::Interrupted {
                                    continue;
                                }
                                if err.kind() == io::ErrorKind::WouldBlock {
                                    if written == 0 {
                                        requeue = true;
                                        break Err(IoError::Io(err));
                                    } else {
                                        break Ok(CompletionKind::Write {
                                            bytes_written: written,
                                        });
                                    }
                                }
                                break if written > 0 {
                                    Ok(CompletionKind::Write {
                                        bytes_written: written,
                                    })
                                } else {
                                    Err(IoError::Io(err))
                                };
                            } else {
                                written += ret as usize;
                                if written == data.len() {
                                    break Ok(CompletionKind::Write {
                                        bytes_written: written,
                                    });
                                }
                            }
                        };

                        if requeue {
                            match self.register_after_would_block(
                                poll,
                                effective_fd,
                                mio_token,
                                Interest::WRITABLE,
                            ) {
                                Ok(()) => {
                                    pending_ops[slot] =
                                        Some((io_token, Op::WriteStatic { fd, data }));
                                    self.ledger.op_acquired();
                                    continue;
                                }
                                Err(error) => result = Err(IoError::Io(error)),
                            }
                        }

                        result
                    }
                    Op::ReadFile { fd, offset, buffer } => {
                        // This fallback is retained for event-driven file I/O.
                        let effective_fd = leased_fd.unwrap_or(fd);
                        // SAFETY: File temporarily wraps fd, then into_raw_fd
                        // prevents closing the descriptor owned by its lease.
                        let file = unsafe { std::fs::File::from_raw_fd(effective_fd) };
                        let result = read_file_at(&file, offset, buffer);
                        let _ = file.into_raw_fd();
                        result.map_err(IoError::Io)
                    }
                    Op::WriteFile { fd, offset, data } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        // SAFETY: File temporarily wraps fd, then into_raw_fd
                        // prevents closing the descriptor owned by its lease.
                        let file = unsafe { std::fs::File::from_raw_fd(effective_fd) };
                        let result = write_file_at(&file, offset, data);
                        let _ = file.into_raw_fd();
                        result.map_err(IoError::Io)
                    }
                    Op::UdpRecv { fd, .. } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        // Matched by `event.token()`
                        // SAFETY: udp_recv_buffers is shard-local and only
                        // accessed by this backend owner thread.
                        let udp_recv_buffers = unsafe { &mut *self.udp_recv_buffers.get() };
                        if let Some(mut buffer) =
                            udp_recv_buffers.get_mut(slot).and_then(Option::take)
                        {
                            // SAFETY: UdpSocket temporarily wraps fd and is
                            // converted back with into_raw_fd before drop.
                            let socket = unsafe { std::net::UdpSocket::from_raw_fd(effective_fd) };
                            let mut retry = false;
                            let result = match socket.recv_from(buffer.as_mut()) {
                                Ok((bytes_read, addr)) => {
                                    match publish_read_len(&mut buffer, bytes_read) {
                                        Ok(()) => Ok(CompletionKind::UdpRecv {
                                            bytes_read,
                                            buffer,
                                            addr,
                                        }),
                                        Err(error) => Err(error),
                                    }
                                }
                                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                    match self.register_after_would_block(
                                        poll,
                                        effective_fd,
                                        mio_token,
                                        mio::Interest::READABLE,
                                    ) {
                                        Ok(()) => {
                                            udp_recv_buffers[slot] = Some(buffer);
                                            pending_ops[slot] = Some((
                                                io_token,
                                                Op::UdpRecv {
                                                    fd,
                                                    buffer: Buffer::empty(),
                                                },
                                            ));
                                            self.ledger.op_acquired();
                                            retry = true;
                                            Err(IoError::Io(e))
                                        }
                                        Err(reg_error) => Err(IoError::Io(reg_error)),
                                    }
                                }
                                Err(e) => Err(IoError::Io(e)),
                            };
                            let _ = socket.into_raw_fd();
                            if retry {
                                continue;
                            }
                            result
                        } else {
                            Err(IoError::Other(
                                "UDP receive buffer not found for event".to_string(),
                            ))
                        }
                    }
                    Op::UdpSend { fd, data, addr } => {
                        // Perform UDP send operation

                        let effective_fd = leased_fd.unwrap_or(fd);
                        // SAFETY: UdpSocket temporarily wraps fd and is
                        // converted back with into_raw_fd before drop.
                        let socket = unsafe { std::net::UdpSocket::from_raw_fd(effective_fd) };
                        // `data` is owned on this execute path (the submit path
                        // is the one that borrows it via `*fd`), so completion
                        // can move it back to the caller instead of cloning the
                        // whole payload into a second allocation.
                        let sent = socket.send_to(data.as_ref(), addr);
                        let _ = socket.into_raw_fd();
                        sent.map(|bytes_written| CompletionKind::UdpSend {
                            bytes_written,
                            data,
                        })
                        .map_err(IoError::Io)
                    }
                    Op::SendMsgZc { fd, data, addr } => {
                        // Epoll bridge for the zero-copy msghdr promise:
                        // a plain sendmsg to the same destination. There
                        // is no ring and no NOTIF handshake on this backend,
                        // so bytes-written + buffer-returned is the whole
                        // contract; zero-copy itself is a ring-only property.
                        let effective_fd = leased_fd.unwrap_or(fd);
                        let sent = match addr {
                            Some(peer) => {
                                // SAFETY: UdpSocket temporarily wraps fd and
                                // is converted back before drop.
                                let socket =
                                    unsafe { std::net::UdpSocket::from_raw_fd(effective_fd) };
                                let sent = socket.send_to(data.as_ref(), peer);
                                let _ = socket.into_raw_fd();
                                sent
                            }
                            None => {
                                // SAFETY: connected socket; write_no_sigpipe
                                // keeps SIGPIPE out of the worker.
                                let ret = unsafe {
                                    write_no_sigpipe(
                                        effective_fd,
                                        data.as_ptr() as *const libc::c_void,
                                        data.len(),
                                    )
                                };
                                if ret < 0 {
                                    Err(io::Error::last_os_error())
                                } else {
                                    Ok(ret as usize)
                                }
                            }
                        };
                        sent.map(|bytes_written| CompletionKind::SendMsgZc {
                            bytes_written,
                            data,
                        })
                        .map_err(IoError::Io)
                    }
                    Op::Connect { fd, addr: _ } => {
                        let raw_fd = leased_fd.unwrap_or(fd);
                        // SAFETY: TcpStream temporarily wraps fd to call
                        // take_error, then into_raw_fd preserves ownership.
                        let sock = unsafe { std::net::TcpStream::from_raw_fd(raw_fd) };
                        let result = match sock.take_error() {
                            Ok(None) => Ok(CompletionKind::Connect),
                            Ok(Some(e)) => Err(IoError::Io(e)),
                            Err(e) => Err(IoError::Io(e)),
                        };
                        let _ = sock.into_raw_fd();
                        result
                    }
                    Op::ReadVectored { fd, buffers } => {
                        let effective_fd = leased_fd.unwrap_or(fd);
                        // `Op::ReadVectored` carries placeholder buffers whose
                        // only meaningful property is capacity; the real read
                        // destinations are built from that capacity. Renamed so
                        // the arm's own `buffers` stays owned for the requeue
                        // path (shadowing the same name trips the loop move
                        // analysis).
                        let mut dest_buffers: smallvec::SmallVec<[Buffer; 4]> = buffers
                            .iter()
                            .map(|buffer| Buffer::new_uninitialized(buffer.capacity()))
                            .collect();
                        let iovecs: Vec<libc::iovec> = dest_buffers
                            .iter_mut()
                            .map(|buf| libc::iovec {
                                iov_base: buf.as_mut_ptr() as *mut libc::c_void,
                                iov_len: buf.capacity(),
                            })
                            .collect();
                        let mut requeue = false;
                        let mut result = loop {
                            // SAFETY: iovecs point to writable capacity in
                            // dest_buffers and remain valid for this call.
                            let ret = unsafe {
                                libc::readv(effective_fd, iovecs.as_ptr(), iovecs.len() as i32)
                            };
                            if ret < 0 {
                                let err = io::Error::last_os_error();
                                if err.kind() == io::ErrorKind::Interrupted {
                                    continue;
                                }
                                if err.kind() == io::ErrorKind::WouldBlock {
                                    requeue = true;
                                }
                                break Err(IoError::Io(err));
                            } else if ret == 0 {
                                break Ok(CompletionKind::ReadVectored {
                                    bytes_read: 0,
                                    buffers: dest_buffers,
                                });
                            } else {
                                let bytes_read = ret as usize;
                                let requested_capacity: usize =
                                    iovecs.iter().map(|iov| iov.iov_len).sum();
                                if bytes_read > requested_capacity {
                                    break Err(IoError::Other(format!(
                                        "readv reported {bytes_read} bytes for {requested_capacity} byte buffers"
                                    )));
                                }
                                let mut remaining = bytes_read;
                                for buf in dest_buffers.iter_mut() {
                                    let can_read = std::cmp::min(remaining, buf.capacity());
                                    // `can_read` is bounded by both the checked
                                    // readv result and this buffer's capacity.
                                    assert!(buf.publish_read_len(can_read));
                                    remaining -= can_read;
                                    if remaining == 0 {
                                        break;
                                    }
                                }
                                break Ok(CompletionKind::ReadVectored {
                                    bytes_read,
                                    buffers: dest_buffers,
                                });
                            }
                        };

                        if requeue {
                            match self.register_after_would_block(
                                poll,
                                effective_fd,
                                mio_token,
                                Interest::READABLE,
                            ) {
                                Ok(()) => {
                                    // Reconstruct from the op's own fields. `Buffer::clone`
                                    // copies bytes, so cloning to re-arm a read that had
                                    // produced nothing duplicated the payload for nothing.
                                    pending_ops[slot] =
                                        Some((io_token, Op::ReadVectored { fd, buffers }));
                                    self.ledger.op_acquired();
                                    continue;
                                }
                                Err(error) => result = Err(IoError::Io(error)),
                            }
                        }

                        result
                    }
                    Op::PollAdd { .. } => {
                        let mut readiness = 0u32;
                        if event.is_readable() {
                            readiness |= libc::POLLIN as u32;
                        }
                        if event.is_writable() {
                            readiness |= libc::POLLOUT as u32;
                        }
                        Ok(CompletionKind::PollAdd { events: readiness })
                    }
                    // Fsync, Fdatasync and Close are not readiness operations;
                    // they complete from the thread pool or inline.
                    _ => continue,
                };

                // The terminal result no longer references its operation slot.
                // Readiness requeues `continue` above and retain the slot.
                self.recycle_slot(
                    slot,
                    &mut SlotTables {
                        pending_ops: &mut *pending_ops,
                        descriptor_leases: &mut *descriptor_leases,
                        extra_descriptor_leases: &mut *extra_descriptor_leases,
                        descriptor_lease_tokens: &mut *descriptor_lease_tokens,
                        udp_recv_buffers: &mut *udp_recv_buffers,
                        mio_tokens: &mut *mio_tokens,
                        active_mio_slots: &mut *active_mio_slots,
                        free_slots: &mut *free_slots,
                    },
                );
                completions.push((io_token, result));
            }
        }

        // Plain-drain tail: both ledger equations must hold against the tables
        // this drain just mutated (pool-completion recycles and event-driven
        // terminal recycles).
        self.assert_ledger_balanced("mio drain tail");
        if completions.is_empty() {
            TaskPoll::Pending
        } else {
            TaskPoll::Ready(completions)
        }
    }

    fn recycle_io_slot(&self, token: IoToken) {
        let slot = (token.id() & 0xffff_ffff) as usize;
        let gen = (token.id() >> 32) as u32;
        // SAFETY: `io_slot_generations` and `free_io_slots` are shard-local; this trait method is only
        // reached from cpu-state release paths on the owning thread.
        let generations = unsafe { &mut *self.io_slot_generations.get() };
        if slot >= generations.len() || generations[slot] != gen {
            // Duplicate release or stale generation: ignore!
            return;
        }
        generations[slot] = 0;
        // SAFETY: `free_io_slots` is shard-local and accessed on the owner thread.
        unsafe { &mut *self.free_io_slots.get() }.push(Self::recycled_token_id(token));
    }

    fn is_live_iotoken(&self, token: IoToken) -> bool {
        // The generation ledger is shard-local and read on the owner thread,
        // the same discipline as `recycle_io_slot` above. An out-of-range
        // slot, a zero generation, or a generation the ledger no longer
        // names are all dead. A slot the ledger has never covered cannot
        // be live: allocation always installs the entry first.
        // SAFETY: the generation ledger is shard-local `Cell` storage owned by
        // this backend on the owner thread; the shared reference cannot alias a
        // concurrent mutation (same discipline as `recycle_io_slot`).
        let generations = unsafe { &*self.io_slot_generations.get() };
        if token.generation() == 0 {
            return false;
        }
        let slot = token.slot_index();
        generations
            .get(slot)
            .is_some_and(|gen| *gen == token.generation())
    }

    fn interrupt_waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let waker = self.waker.clone();
        Some(Arc::new(move || {
            let _ = waker.wake();
        }))
    }
}

#[cfg(all(test, unix))]
mod descriptor_lease_acceptance_tests {
    use super::MioBackend;
    use crate::io::{IoProvider, Op};
    use smallvec::SmallVec;

    #[test]
    fn accepted_read_keeps_descriptor_lease_after_user_close() {
        let mut fds = [0; 2];
        // SAFETY: fds points at two live descriptor slots sized for a pipe.
        let piped = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(piped, 0, "pipe creation failed");
        let backend = MioBackend::new().expect("mio backend");
        let token = backend
            .submit(Op::Read {
                fd: fds[0],
                offset: 0,
                len: 1,
            })
            .expect("pipe read admitted");
        assert!(backend.pending_operation_count() >= 1);
        // SAFETY: the read end is still owned by this test and is closed once.
        unsafe { libc::close(fds[0]) };
        // SAFETY: the test owns `backend` outright, so this cell has no other holder.
        let leases = unsafe { &*backend.descriptor_leases.get() };
        assert!(leases.iter().any(|lease| {
            lease
                .as_ref()
                // SAFETY: the lease is live; `F_GETFD` only queries its descriptor.
                .is_some_and(|lease| unsafe { libc::fcntl(lease.as_raw_fd(), libc::F_GETFD) } >= 0)
        }));
        let _ = token;
        // SAFETY: write end remains owned by this test and is closed once.
        unsafe { libc::close(fds[1]) };
    }

    #[test]
    fn unsupported_submit_returns_error_without_completion_token() {
        let mut fds = [0; 2];
        // SAFETY: fds points at two live descriptor slots sized for a pipe.
        let piped = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(piped, 0, "pipe creation failed");
        let backend = MioBackend::new().expect("mio backend");
        let result = backend.submit(Op::UdpRecvVectored {
            fd: fds[0],
            iovecs: SmallVec::new(),
        });
        assert!(matches!(result, Err(crate::io::IoError::Io(_))));
        assert!(matches!(
            backend.drain_completions(),
            std::task::Poll::Pending
        ));
        // SAFETY: both pipe descriptors are owned by this test and closed exactly once.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
}

fn syscall_accept(fd: RawFd) -> io::Result<(RawFd, std::net::SocketAddr)> {
    // SAFETY: sockaddr_storage is a plain C storage type and zeroed storage is
    // valid for accept to fill.
    let mut storage: libc::sockaddr_storage =
        unsafe { std::mem::MaybeUninit::zeroed().assume_init() };
    let mut len = std::mem::size_of_val(&storage) as libc::socklen_t;
    // SAFETY: storage/len pointers are valid for the duration of accept.
    let new_fd = unsafe { libc::accept(fd, &mut storage as *mut _ as *mut _, &mut len) };

    if new_fd < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: accept filled storage with a sockaddr matching ss_family.
    let addr = unsafe {
        match storage.ss_family as libc::c_int {
            libc::AF_INET => {
                let sockaddr_in = &*(&storage as *const _ as *const libc::sockaddr_in);
                let ip = std::net::Ipv4Addr::from(u32::from_be(sockaddr_in.sin_addr.s_addr));
                let port = u16::from_be(sockaddr_in.sin_port);
                std::net::SocketAddr::V4(std::net::SocketAddrV4::new(ip, port))
            }
            libc::AF_INET6 => {
                let sockaddr_in6 = &*(&storage as *const _ as *const libc::sockaddr_in6);
                let ip = std::net::Ipv6Addr::from(sockaddr_in6.sin6_addr.s6_addr);
                let port = u16::from_be(sockaddr_in6.sin6_port);
                std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                    ip,
                    port,
                    sockaddr_in6.sin6_flowinfo,
                    sockaddr_in6.sin6_scope_id,
                ))
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Unsupported address family",
                ));
            }
        }
    };

    Ok((new_fd, addr))
}

// Helper to get RawFd from Op
impl AsRawFd for Op {
    fn as_raw_fd(&self) -> RawFd {
        match *self {
            Op::Accept { fd } => fd,
            Op::Read { fd, .. } => fd,
            Op::WriteStatic { fd, .. } => fd,
            Op::Fsync { fd, .. } => fd,
            Op::Shutdown { fd, .. } => fd,
            Op::Fdatasync { fd, .. } => fd,
            Op::Fallocate { fd, .. } => fd,
            Op::SyncFileRange { fd, .. } => fd,
            Op::Statx { fd, .. } => fd,
            Op::Ftruncate { fd, .. } => fd,
            Op::Fadvise { fd, .. } => fd,
            Op::Close { fd, .. } => fd,
            Op::ReadFile { fd, .. } => fd,
            Op::WriteFile { fd, .. } => fd,
            Op::UdpRecv { fd, .. } => fd,
            Op::UdpSend { fd, .. } => fd,
            Op::UdpRecvVectored { fd, .. } => fd,
            Op::UdpSendVectored { fd, .. } => fd,
            Op::ReadVectored { fd, .. } => fd,
            Op::WriteVectored { fd, .. } => fd,
            Op::Connect { fd, .. } => fd,
            Op::ReadRent { fd, .. } => fd,
            Op::WriteRent { fd, .. } | Op::SendZc { fd, .. } | Op::SendMsgZc { fd, .. } => fd,
            Op::PollAdd { fd, .. } => fd,
            Op::RecvMultishot { fd, .. } => fd,
            Op::ReadMultishot { fd, .. } => fd,
            Op::FixedFdInstall { fd, .. } => fd,
            Op::Splice { fd_in, .. } | Op::Tee { fd_in, .. } => fd_in,
            Op::WaitId { fd, .. } => fd,
            Op::SetXattr { fd, .. }
            | Op::GetXattr { fd, .. }
            | Op::RemoveXattr { fd, .. }
            | Op::ListXattr { fd, .. } => fd,
            Op::Nop
            | Op::Madvise { .. }
            | Op::UnlinkAt { .. }
            | Op::MkdirAt { .. }
            | Op::RenameAt { .. }
            | Op::LinkAt { .. }
            | Op::SymlinkAt { .. }
            | Op::OpenAt { .. }
            | Op::OpenAt2 { .. }
            | Op::Pipe { .. }
            | Op::SetXattrAt { .. }
            | Op::GetXattrAt { .. }
            | Op::SocketBindListener { .. }
            | Op::FutexWait { .. }
            | Op::FutexWake { .. }
            | Op::FutexWaitV { .. }
            | Op::KernelTimeout { .. } => {
                panic!("no file descriptor")
            }
        }
    }
}

#[cfg(test)]
mod locality_contract_tests {
    static_assertions::assert_not_impl_any!(super::MioBackend: Send, Sync);
}

#[cfg(all(test, unix))]
mod park_and_rent_tests {
    use super::MioBackend;
    use crate::buffer::Buffer;
    use crate::io::{CompletionKind, IoProvider, Op};
    use std::time::{Duration, Instant};

    fn set_nonblocking(fd: std::os::unix::io::RawFd) {
        // SAFETY: fd is a valid descriptor owned by this test and fcntl only
        // reads its status flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert!(flags >= 0, "F_GETFL failed");
        // SAFETY: same descriptor, same call shape, only adds O_NONBLOCK to the
        // value just read back.
        let set = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        assert_eq!(set, 0, "F_SETFL failed");
    }

    /// `park` must actually park. Before this existed, the default
    /// `IoProvider::park` returned 0 immediately, so an idle worker spun at
    /// 100% CPU instead of blocking in the kernel.
    #[test]
    fn park_blocks_rather_than_returning_immediately() {
        let backend = MioBackend::new().expect("mio backend");

        // An empty pipe with no writer is never readable, so any blocking
        // behaviour must come from the wait, not from an early return.
        let mut fds = [0; 2];
        // SAFETY: fds points at two live descriptor slots sized for a pipe.
        let piped = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(piped, 0, "pipe creation failed");
        set_nonblocking(fds[0]);

        let token = backend
            .submit(Op::Read {
                fd: fds[0],
                offset: 0,
                len: 4096,
            })
            .expect("register read readiness");

        let started = Instant::now();
        let n = backend.park(Duration::from_millis(60));
        let elapsed = started.elapsed();

        // The wait must have happened, and no completion may be fabricated.
        assert!(
            elapsed >= Duration::from_millis(40),
            "park returned after {elapsed:?}; it is not blocking"
        );
        assert_eq!(n, 0, "park reported completions for a never-readable fd");

        // A second park must still report nothing and must not have consumed
        // the registration.
        assert_eq!(backend.park(Duration::from_millis(1)), 0);
        assert!(backend.pending_operation_count() >= 1);

        assert!(backend.cancel(token));
        // SAFETY: both pipe ends are owned by this test and not aliased.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    /// park() fills the shared event buffer and drain must consume it. A drain
    /// that re-polls with a zero timeout would clear the buffer and lose the
    /// events park just harvested.
    #[test]
    fn park_hands_harvested_events_to_the_next_drain() {
        let backend = MioBackend::new().expect("mio backend");
        let mut fds = [0; 2];
        // SAFETY: fds points at two live descriptor slots sized for a pipe.
        let piped = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(piped, 0, "pipe creation failed");

        // Make the read end readable before parking so the wait returns
        // immediately with an event in hand.
        // SAFETY: b"x" is a live 1-byte static and fds[1] is a valid, writable
        // pipe end for the duration of the call.
        let written = unsafe { libc::write(fds[1], b"x".as_ptr().cast(), 1) };
        assert_eq!(written, 1, "pipe write failed");
        set_nonblocking(fds[0]);

        let token = backend
            .submit(Op::Read {
                fd: fds[0],
                offset: 0,
                len: 16,
            })
            .expect("register read readiness");

        let n = backend.park(Duration::from_millis(200));
        assert!(n > 0, "park found no readiness on a readable pipe");

        let drained = backend.drain_completions();
        let completions = match drained {
            std::task::Poll::Ready(c) => c,
            std::task::Poll::Pending => panic!("drain reported pending after park"),
        };
        assert_eq!(completions.len(), 1);
        let (tok, result) = completions.into_iter().next().unwrap();
        assert_eq!(tok, token);
        match result {
            Ok(CompletionKind::Read { bytes_read, data }) => {
                assert_eq!(bytes_read, 1);
                assert_eq!(&data[..], b"x");
            }
            other => panic!("unexpected completion: {other:?}"),
        }

        // SAFETY: both pipe ends are owned by this test and not aliased.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    /// The rent operations were `ErrorKind::Unsupported` on the readiness
    /// backend, which made the zero-copy API Linux-only even on macOS, where
    /// it matters most.
    #[test]
    fn read_rent_round_trips_on_the_readiness_backend() {
        let backend = MioBackend::new().expect("mio backend");
        let mut fds = [0; 2];
        // SAFETY: fds points at two live descriptor slots sized for a pipe.
        let piped = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(piped, 0, "pipe creation failed");
        // SAFETY: b"hello" is a live 5-byte static and fds[1] is a valid,
        // writable pipe end for the duration of the call.
        let written = unsafe { libc::write(fds[1], b"hello".as_ptr().cast(), 5) };
        assert_eq!(written, 5, "pipe write failed");
        set_nonblocking(fds[0]);

        let token = backend
            .submit(Op::ReadRent {
                fd: fds[0],
                buffer: Buffer::with_capacity(32),
            })
            .expect("register rent read");

        let completions = match backend.drain_completions() {
            std::task::Poll::Ready(c) => c,
            std::task::Poll::Pending => {
                // Not ready in the same tick: park, then drain again.
                assert!(backend.park(Duration::from_millis(200)) > 0);
                match backend.drain_completions() {
                    std::task::Poll::Ready(c) => c,
                    std::task::Poll::Pending => panic!("rent read never completed"),
                }
            }
        };
        let (tok, result) = completions.into_iter().next().unwrap();
        assert_eq!(tok, token);
        match result {
            Ok(CompletionKind::ReadRent { buffer }) => {
                assert_eq!(buffer.len(), 5);
                assert_eq!(&buffer[..], b"hello");
            }
            other => panic!("unexpected completion: {other:?}"),
        }

        // SAFETY: both pipe ends are owned by this test and not aliased.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn write_rent_round_trips_on_the_readiness_backend() {
        let backend = MioBackend::new().expect("mio backend");
        let mut fds = [0; 2];
        // SAFETY: fds points at two live descriptor slots sized for a pipe.
        let piped = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(piped, 0, "pipe creation failed");
        set_nonblocking(fds[1]);

        let token = backend
            .submit(Op::WriteRent {
                fd: fds[1],
                data: Buffer::from_slice(b"payload"),
            })
            .expect("register rent write");

        let completions = loop {
            match backend.drain_completions() {
                std::task::Poll::Ready(c) if !c.is_empty() => break c,
                std::task::Poll::Ready(_) | std::task::Poll::Pending => {
                    assert!(
                        backend.park(Duration::from_millis(200)) > 0,
                        "rent write never became writable"
                    );
                }
            }
        };
        let (tok, result) = completions.into_iter().next().unwrap();
        assert_eq!(tok, token);
        match result {
            Ok(CompletionKind::WriteRent {
                bytes_written,
                data,
            }) => {
                assert_eq!(bytes_written, 7);
                assert_eq!(&data[..], b"payload");
            }
            other => panic!("unexpected completion: {other:?}"),
        }

        // The bytes actually reached the pipe.
        let mut out = [0u8; 16];
        // SAFETY: out is a live 16-byte value and fds[0] is readable.
        let got = unsafe { libc::read(fds[0], out.as_mut_ptr().cast(), out.len()) };
        assert_eq!(got, 7);
        assert_eq!(&out[..7], b"payload");

        // SAFETY: both pipe ends are owned by this test and not aliased.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    /// `Op::Fsync` used to run `sync_all()` inline in `submit`, stalling the
    /// shard's whole event loop (AGENTS.md MUST NOT #7). It now goes through the
    /// bounded file thread pool. The observable difference: `submit` returns
    /// while the flush is still in flight, and the completion arrives later.
    #[test]
    fn fsync_submits_without_running_inline_on_the_calling_thread() {
        use std::io::Write;
        use std::os::unix::io::AsRawFd;

        let mut temp = std::env::temp_dir();
        temp.push(format!("miniss-fsync-submit-{}.bin", std::process::id()));
        // A file large enough that `fsync` cannot complete in microseconds;
        // otherwise the timing assertion below is not meaningful.
        const CHUNK: usize = 8 * 1024 * 1024;
        {
            let mut file = std::fs::File::create(&temp).expect("create temp file");
            let block = vec![0xA5u8; CHUNK];
            for _ in 0..6 {
                file.write_all(&block).expect("fill temp file");
            }
            file.sync_all().expect("prime sync");
        }

        let backend = MioBackend::new().expect("mio backend");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&temp)
            .expect("reopen temp file");
        let fd = file.as_raw_fd();

        let submitted = Instant::now();
        let token = backend.submit(Op::Fsync { fd }).expect("submit fsync");
        let submit_elapsed = submitted.elapsed();

        assert!(
            submit_elapsed < Duration::from_millis(50),
            "submitting fsync took {submit_elapsed:?}; it is running inline on the caller"
        );

        // The completion must still arrive, through the pool.
        let deadline = Instant::now() + Duration::from_secs(10);
        let completions = loop {
            match backend.drain_completions() {
                std::task::Poll::Ready(batch) if !batch.is_empty() => break batch,
                _ => {
                    assert!(Instant::now() < deadline, "fsync never completed");
                    let _ = backend.park(Duration::from_millis(20));
                }
            }
        };
        let (tok, result) = completions.into_iter().next().unwrap();
        assert_eq!(tok, token);
        assert!(result.is_ok(), "fsync failed: {:?}", result.err());

        drop(file);
        let _ = std::fs::remove_file(&temp);
    }
}

/// Group-commit evidence.
///
/// These tests drive one backend directly so the coalescing decision is
/// observed by counting the syscalls the shard issued, not by timing. The
/// runtime-level path (`AsyncFile::sync_data`) is covered in
/// `tests/async_file_tests.rs`.
#[cfg(all(test, unix))]
mod flush_group_commit_tests {
    use super::MioBackend;
    use crate::io::{CompletionKind, IoProvider, IoToken, Op};
    use std::collections::HashSet;
    use std::os::fd::FromRawFd;
    use std::os::unix::io::AsRawFd;
    use std::task::Poll;
    use std::time::{Duration, Instant};

    /// A temp file that removes itself, so a failed assertion cannot leave
    /// scratch files behind.
    struct TempFile {
        path: std::path::PathBuf,
        file: std::fs::File,
    }

    impl TempFile {
        fn new(tag: &str) -> Self {
            let mut path = std::env::temp_dir();
            path.push(format!(
                "miniss-flush-group-{}-{tag}.bin",
                std::process::id()
            ));
            let file = std::fs::File::create(&path).expect("create temp file");
            Self { path, file }
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Drain until `expected` completions arrive or the deadline expires.
    fn drain_until(
        backend: &MioBackend,
        expected: usize,
    ) -> Vec<(IoToken, Result<CompletionKind, crate::io::IoError>)> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut seen = Vec::new();
        while seen.len() < expected {
            match backend.drain_completions() {
                Poll::Ready(batch) => {
                    for completion in batch {
                        seen.push(completion);
                    }
                }
                Poll::Pending => {
                    assert!(
                        Instant::now() < deadline,
                        "only {} of {expected} flush completions arrived",
                        seen.len()
                    );
                    let _ = backend.park(Duration::from_millis(5));
                }
            }
        }
        seen
    }

    /// `CompletionKind` is neither `Clone` nor `Eq`, so completions are
    /// classified into booleans by the caller-supplied predicate.
    fn completion_is(
        completions: &[(IoToken, Result<CompletionKind, crate::io::IoError>)],
        token: IoToken,
        predicate: impl Fn(&CompletionKind) -> bool,
    ) -> bool {
        completions
            .iter()
            .find(|(seen, _)| *seen == token)
            .map(|(_, result)| match result {
                Ok(kind) => predicate(kind),
                Err(error) => panic!("waiter {token:?} failed: {error:?}"),
            })
            .unwrap_or(false)
    }

    /// The headline property: N flush requests for one file on one shard cost
    /// one syscall, not N.
    #[test]
    fn same_file_flushes_in_one_shard_cost_one_syscall() {
        const REQUESTS: usize = 16;
        let temp = TempFile::new("coalesce");
        let fd = temp.file.as_raw_fd();
        let backend = MioBackend::new().expect("mio backend");

        let tokens: Vec<IoToken> = (0..REQUESTS)
            .map(|_| {
                backend
                    .submit(Op::Fdatasync { fd })
                    .expect("submit fdatasync")
            })
            .collect();

        // Nothing may have been issued yet: the group is still open, which is
        // what lets later requests join it.
        assert_eq!(
            backend.flush_syscall_count(),
            0,
            "a flush syscall ran before the event-loop boundary"
        );

        let completions = drain_until(&backend, REQUESTS);
        assert_eq!(backend.flush_request_count(), REQUESTS as u64);
        assert_eq!(
            backend.flush_syscall_count(),
            1,
            "group commit issued {} syscalls for {REQUESTS} requests",
            backend.flush_syscall_count()
        );

        // Every caller still gets its own completion, with its own kind.
        let tokens: HashSet<IoToken> = tokens.into_iter().collect();
        let seen: HashSet<IoToken> = completions.iter().map(|(token, _)| *token).collect();
        assert_eq!(tokens, seen, "group commit lost or duplicated a waiter");
        for (token, result) in completions {
            assert!(
                matches!(result, Ok(CompletionKind::Fdatasync)),
                "waiter {token:?} got {result:?}"
            );
        }
    }

    /// A caller that needs `fsync(2)` must not be served by the weaker
    /// `fdatasync(2)` that another waiter asked for; the group upgrades.
    #[test]
    fn mixed_flush_strength_upgrades_the_group_to_fsync() {
        let temp = TempFile::new("mixed");
        let fd = temp.file.as_raw_fd();
        let backend = MioBackend::new().expect("mio backend");

        let data_first = backend
            .submit(Op::Fdatasync { fd })
            .expect("submit fdatasync");
        let all_second = backend.submit(Op::Fsync { fd }).expect("submit fsync");
        let data_third = backend
            .submit(Op::Fdatasync { fd })
            .expect("submit second fdatasync");

        let completions = drain_until(&backend, 3);
        assert_eq!(backend.flush_syscall_count(), 1);
        assert!(completion_is(&completions, data_first, |kind| matches!(
            kind,
            CompletionKind::Fdatasync
        )));
        assert!(completion_is(&completions, all_second, |kind| matches!(
            kind,
            CompletionKind::Fsync
        )));
        assert!(completion_is(&completions, data_third, |kind| matches!(
            kind,
            CompletionKind::Fdatasync
        )));
    }

    /// A request made after a group was dispatched cannot join it: the syscall
    /// may already have passed the caller's writes. It must open a new group.
    #[test]
    fn flush_requested_after_dispatch_starts_a_new_group() {
        let temp = TempFile::new("late");
        let fd = temp.file.as_raw_fd();
        let backend = MioBackend::new().expect("mio backend");

        backend.submit(Op::Fdatasync { fd }).expect("submit first");
        // The first drain closes the group and queues its syscall.
        let first = drain_until(&backend, 1);
        assert_eq!(backend.flush_syscall_count(), 1);
        assert!(matches!(first[0].1, Ok(CompletionKind::Fdatasync)));

        backend.submit(Op::Fdatasync { fd }).expect("submit second");
        assert_eq!(
            backend.flush_syscall_count(),
            1,
            "a late request was counted before its group was dispatched"
        );
        let second = drain_until(&backend, 1);
        assert_eq!(backend.flush_syscall_count(), 2);
        assert!(matches!(second[0].1, Ok(CompletionKind::Fdatasync)));
    }

    /// Two files are two groups: identity, not "a flush is a flush".
    #[test]
    fn flushes_of_different_files_are_not_coalesced() {
        let first = TempFile::new("file-a");
        let second = TempFile::new("file-b");
        let backend = MioBackend::new().expect("mio backend");

        backend
            .submit(Op::Fdatasync {
                fd: first.file.as_raw_fd(),
            })
            .expect("submit first file");
        backend
            .submit(Op::Fdatasync {
                fd: second.file.as_raw_fd(),
            })
            .expect("submit second file");

        let completions = drain_until(&backend, 2);
        assert_eq!(backend.flush_syscall_count(), 2);
        for (_, result) in completions {
            assert!(matches!(result, Ok(CompletionKind::Fdatasync)));
        }
    }

    /// Same inode, two descriptors: `fsync(2)` is a property of the inode, so
    /// these are the same group. Proves identity is not the descriptor number.
    #[test]
    fn same_inode_through_two_descriptors_coalesces() {
        let temp = TempFile::new("two-fds");
        let second_fd = {
            // SAFETY: fd is a live open descriptor owned by the temp file and
            // is duplicated exactly once into a test-owned `File`.
            let duplicated = unsafe { libc::dup(temp.file.as_raw_fd()) };
            assert!(duplicated >= 0, "dup failed");
            // SAFETY: ownership of the fresh descriptor moves into the File.
            let file = unsafe { std::os::fd::OwnedFd::from_raw_fd(duplicated) };
            std::fs::File::from(file)
        };
        let backend = MioBackend::new().expect("mio backend");

        backend
            .submit(Op::Fdatasync {
                fd: temp.file.as_raw_fd(),
            })
            .expect("submit via first descriptor");
        backend
            .submit(Op::Fdatasync {
                fd: second_fd.as_raw_fd(),
            })
            .expect("submit via second descriptor");

        let completions = drain_until(&backend, 2);
        assert_eq!(backend.flush_syscall_count(), 1);
        for (_, result) in completions {
            assert!(matches!(result, Ok(CompletionKind::Fdatasync)));
        }
    }

    /// Identity lookup must fail closed. A descriptor number that cannot be
    /// statted must not be queued against a guessed identity — the backend
    /// rejects it instead, and nothing is counted as a request.
    ///
    /// `-1` is used directly rather than a closed descriptor: closing a real
    /// descriptor frees a number that a parallel test thread may reuse before
    /// this one runs, which would make the premise racy.
    #[test]
    fn flush_identity_rejects_a_descriptor_it_cannot_stat() {
        let error = super::flush_identity(-1).expect_err("fstat(-1) must fail");
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }
}

#[cfg(all(test, unix))]
mod mio_regression_tests {
    use super::{BlockingTestGate, MioBackend};
    use crate::buffer::Buffer;
    use crate::io::{CompletionKind, IoProvider, IoToken, Op};
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::process::Command;
    use std::sync::{Arc, Barrier};
    use std::task::Poll;
    use std::time::{Duration, Instant};

    struct TempFile {
        path: std::path::PathBuf,
        file: std::fs::File,
    }

    impl TempFile {
        fn new(tag: &str, data: &[u8]) -> Self {
            let scratch = std::env::current_dir()
                .expect("resolve workspace directory")
                .join(".scratch");
            std::fs::create_dir_all(&scratch).expect("create .scratch directory");
            let path = scratch.join(format!("miniss-mio-{tag}-{}.bin", std::process::id()));
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .expect("create temp file");
            file.write_all(data).expect("write temp file");
            Self { path, file }
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn blocking_gate() -> Arc<BlockingTestGate> {
        Arc::new(BlockingTestGate {
            started: Barrier::new(2),
            release: Barrier::new(2),
            sent: Barrier::new(2),
        })
    }

    fn drain_one(
        backend: &MioBackend,
    ) -> Vec<(IoToken, Result<CompletionKind, crate::io::IoError>)> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match backend.drain_completions() {
                Poll::Ready(batch) if !batch.is_empty() => return batch,
                Poll::Ready(_) | Poll::Pending => {
                    assert!(Instant::now() < deadline, "operation did not complete");
                    let _ = backend.park(Duration::from_millis(5));
                }
            }
        }
    }

    #[derive(Debug)]
    struct SlotSnapshot {
        pending_len: usize,
        pending_empty: bool,
        mio_tokens_len: usize,
        descriptor_leases_len: usize,
        descriptor_leases_empty: bool,
        descriptor_lease_tokens_empty: bool,
        udp_recv_buffers_empty: bool,
        free_slots: Vec<usize>,
    }

    fn slot_snapshot(backend: &MioBackend) -> SlotSnapshot {
        // SAFETY: this helper is called synchronously on the test thread; the
        // pool workers only use their captured leases and completion channel,
        // never these owner-thread-only slot tables.
        unsafe {
            let pending_ops = &*backend.pending_ops.get();
            let descriptor_leases = &*backend.descriptor_leases.get();
            let descriptor_lease_tokens = &*backend.descriptor_lease_tokens.get();
            let udp_recv_buffers = &*backend.udp_recv_buffers.get();
            SlotSnapshot {
                pending_len: pending_ops.len(),
                pending_empty: pending_ops.iter().all(Option::is_none),
                mio_tokens_len: (&*backend.mio_tokens.get()).len(),
                descriptor_leases_len: descriptor_leases.len(),
                descriptor_leases_empty: descriptor_leases.iter().all(Option::is_none),
                descriptor_lease_tokens_empty: descriptor_lease_tokens.iter().all(Option::is_none),
                udp_recv_buffers_empty: udp_recv_buffers.iter().all(Option::is_none),
                free_slots: (&*backend.free_slots.get()).clone(),
            }
        }
    }

    #[test]
    fn pool_and_inline_file_io_preserve_the_shared_file_offset() {
        let mut temp = TempFile::new("positioned", b"abcdefgh");
        let backend = MioBackend::new().expect("mio backend");
        temp.file
            .seek(SeekFrom::Start(6))
            .expect("set shared offset");
        let fd = temp.file.as_raw_fd();
        let read_token = backend
            .submit(Op::ReadFile {
                fd,
                offset: 1,
                buffer: Buffer::new_uninitialized(3),
            })
            .expect("submit positioned read");
        let write_token = backend
            .submit(Op::WriteFile {
                fd,
                offset: 4,
                data: Buffer::from_slice(b"XYZ"),
            })
            .expect("submit positioned write");

        let mut completions = Vec::new();
        while completions.len() < 2 {
            completions.extend(drain_one(&backend));
        }
        let mut saw_read = false;
        let mut saw_write = false;
        for (token, result) in completions {
            match (token, result.expect("positioned I/O succeeds")) {
                (token, CompletionKind::ReadFile { bytes_read, data }) if token == read_token => {
                    assert_eq!(bytes_read, 3);
                    assert_eq!(&data[..], b"bcd");
                    saw_read = true;
                }
                (token, CompletionKind::WriteFile { bytes_written, .. })
                    if token == write_token =>
                {
                    assert_eq!(bytes_written, 3);
                    saw_write = true;
                }
                other => panic!("unexpected positioned I/O completion: {other:?}"),
            }
        }
        assert!(saw_read && saw_write, "missing a positioned I/O completion");
        assert_eq!(temp.file.stream_position().expect("read file position"), 6);

        // The same helpers are used by the inline fallback arms in drain.
        temp.file
            .seek(SeekFrom::Start(7))
            .expect("reset shared offset");
        let read = super::read_file_at(&temp.file, 0, Buffer::new_uninitialized(2))
            .expect("inline positioned read");
        assert!(matches!(
            read,
            CompletionKind::ReadFile { bytes_read: 2, .. }
        ));
        let write = super::write_file_at(&temp.file, 2, Buffer::from_slice(b"!!"))
            .expect("inline positioned write");
        assert!(matches!(
            write,
            CompletionKind::WriteFile {
                bytes_written: 2,
                ..
            }
        ));
        assert_eq!(temp.file.stream_position().expect("read file position"), 7);
        let mut content = [0u8; 8];
        assert_eq!(temp.file.read_at(&mut content, 0).unwrap(), 8);
        assert_eq!(&content, b"ab!!XYZh");
    }

    #[test]
    fn blocking_file_and_flush_work_count_until_owner_drains_completion() {
        let temp = TempFile::new("count-file", b"payload");
        let backend = MioBackend::new().expect("mio backend");
        let gate = blocking_gate();
        // SAFETY: this test sets the per-instance gate before any jobs are
        // submitted, and no other thread accesses the backend field.
        unsafe { *backend.blocking_test_gate.get() = Some(gate.clone()) };
        backend
            .submit(Op::ReadFile {
                fd: temp.file.as_raw_fd(),
                offset: 0,
                buffer: Buffer::new_uninitialized(7),
            })
            .expect("submit file read");
        gate.started.wait();
        assert_eq!(backend.pending_operation_count(), 1);
        gate.release.wait();
        gate.sent.wait();
        assert_eq!(backend.pending_operation_count(), 1);
        assert_eq!(drain_one(&backend).len(), 1);
        assert_eq!(backend.pending_operation_count(), 0);

        let flush_backend = MioBackend::new().expect("mio backend");
        let flush_gate = blocking_gate();
        // SAFETY: as above, the gate is set once before work is dispatched.
        unsafe { *flush_backend.blocking_test_gate.get() = Some(flush_gate.clone()) };
        for _ in 0..3 {
            flush_backend
                .submit(Op::Fsync {
                    fd: temp.file.as_raw_fd(),
                })
                .expect("submit fsync");
        }
        assert_eq!(flush_backend.pending_operation_count(), 3);
        assert!(matches!(flush_backend.drain_completions(), Poll::Pending));
        flush_gate.started.wait();
        assert_eq!(flush_backend.pending_operation_count(), 3);
        flush_gate.release.wait();
        flush_gate.sent.wait();
        assert_eq!(flush_backend.pending_operation_count(), 3);
        assert_eq!(drain_one(&flush_backend).len(), 3);
        assert_eq!(flush_backend.pending_operation_count(), 0);
    }

    #[test]
    fn file_worker_keeps_its_descriptor_lease_if_backend_drops_early() {
        let temp = TempFile::new("drop-lease", b"before");
        let backend = MioBackend::new().expect("mio backend");
        let gate = blocking_gate();
        // SAFETY: this test sets the per-instance gate before submission; the
        // backend owner is the only thread that accesses the field.
        unsafe { *backend.blocking_test_gate.get() = Some(gate.clone()) };
        backend
            .submit(Op::WriteFile {
                fd: temp.file.as_raw_fd(),
                offset: 0,
                data: Buffer::from_slice(b"after!"),
            })
            .expect("submit gated file write");
        gate.started.wait();

        // The worker is paused before it duplicates the accepted descriptor.
        // Dropping the backend releases its slot state; the worker's explicit
        // lease must keep that same descriptor alive until the write finishes.
        drop(backend);
        gate.release.wait();
        gate.sent.wait();

        let mut contents = [0; 6];
        assert_eq!(temp.file.read_at(&mut contents, 0).expect("read result"), 6);
        assert_eq!(&contents, b"after!");
    }

    #[test]
    fn operation_slots_are_reused_and_stale_harvested_events_are_ignored() {
        let backend = MioBackend::new().expect("mio backend");
        for _ in 0..64 {
            let mut fds = [0; 2];
            // SAFETY: fds is a valid pair of slots for pipe(2).
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let token = backend
                .submit(Op::Read {
                    fd: fds[0],
                    offset: 0,
                    len: 1,
                })
                .expect("submit pending pipe read");
            assert!(backend.cancel(token));
            // SAFETY: both pipe ends belong to this test.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
        }
        // Repeatedly completed/canceled work uses one slot, not a new vector
        // entry per operation.
        let slots = slot_snapshot(&backend);
        assert_eq!(slots.pending_len, 1);
        assert_eq!(slots.mio_tokens_len, 1);
        assert_eq!(slots.descriptor_leases_len, 1);

        let mut old_fds = [0; 2];
        // SAFETY: old_fds is a valid pair of slots for pipe(2).
        assert_eq!(unsafe { libc::pipe(old_fds.as_mut_ptr()) }, 0);
        // SAFETY: `old_fds[1]` is a live pipe write end and `b"o"` is a
        // one-byte initialized source for the duration of the call.
        let old_written = unsafe { libc::write(old_fds[1], b"o".as_ptr().cast(), 1) };
        assert_eq!(old_written, 1);
        let old_token = backend
            .submit(Op::Read {
                fd: old_fds[0],
                offset: 0,
                len: 1,
            })
            .expect("submit old read");
        assert!(backend.park(Duration::from_millis(100)) > 0);
        assert!(backend.cancel(old_token));
        // SAFETY: cancellation released the backend lease; these descriptors
        // are still owned by this test and are now closed exactly once.
        unsafe {
            libc::close(old_fds[0]);
            libc::close(old_fds[1]);
        }

        let mut new_fds = [0; 2];
        // SAFETY: new_fds is a valid pair of slots for pipe(2).
        assert_eq!(unsafe { libc::pipe(new_fds.as_mut_ptr()) }, 0);
        // SAFETY: `new_fds[1]` is a live pipe write end and `b"n"` is a
        // one-byte initialized source for the duration of the call.
        let new_written = unsafe { libc::write(new_fds[1], b"n".as_ptr().cast(), 1) };
        assert_eq!(new_written, 1);
        let new_token = backend
            .submit(Op::Read {
                fd: new_fds[0],
                offset: 0,
                len: 1,
            })
            .expect("submit recycled-slot read");
        assert!(matches!(backend.drain_completions(), Poll::Pending));
        let completions = drain_one(&backend);
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].0, new_token);
        assert!(matches!(
            &completions[0].1,
            Ok(CompletionKind::Read { data, .. }) if &data[..] == b"n"
        ));
        // SAFETY: both descriptors remain owned by this test.
        unsafe {
            libc::close(new_fds[0]);
            libc::close(new_fds[1]);
        }
    }

    #[test]
    fn immediate_close_recycles_its_slot_after_staging_completion() {
        let backend = MioBackend::new().expect("mio backend");
        let mut fds = [0; 2];
        // SAFETY: fds is a valid pair of slots for pipe(2).
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        backend
            .submit(Op::Close { fd: fds[0] })
            .expect("submit immediate close");
        assert_eq!(backend.pending_operation_count(), 1);
        let closed = slot_snapshot(&backend);
        assert_eq!(closed.free_slots.as_slice(), &[0]);
        let completions = drain_one(&backend);
        assert!(matches!(completions[0].1, Ok(CompletionKind::Close)));
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(slot_snapshot(&backend).pending_len, 1);
        // SAFETY: only the write descriptor remains owned by this test.
        unsafe { libc::close(fds[1]) };
    }

    #[test]
    fn reregister_failure_completes_with_error_and_recycles_state() {
        let backend = MioBackend::new().expect("mio backend");
        let mut fds = [0; 2];
        // SAFETY: fds is a valid pair of slots for pipe(2).
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are live; fcntl only updates the read-end flags.
        let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFL) };
        assert!(flags >= 0, "F_GETFL failed");
        // SAFETY: `fds[0]` is still the live pipe read end and `flags` came from
        // its successful F_GETFL query above.
        let ret = unsafe { libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK) };
        assert_eq!(ret, 0);

        let token = backend
            .submit(Op::Read {
                fd: fds[0],
                offset: 0,
                len: 1,
            })
            .expect("submit nonblocking read");
        // Make the registered descriptor readable, and harvest its event.
        // SAFETY: fds[1] is writable and the source byte is valid for this call.
        assert_eq!(unsafe { libc::write(fds[1], b"x".as_ptr().cast(), 1) }, 1);
        assert!(backend.park(Duration::from_millis(100)) > 0);
        // Consume the byte after harvesting readiness so the backend's read
        // deterministically returns WouldBlock when drain processes the event.
        let mut byte = 0u8;
        // SAFETY: byte is writable and fds[0] names the pipe read end.
        let ret = unsafe { libc::read(fds[0], (&mut byte as *mut u8).cast(), 1) };
        assert_eq!(ret, 1);
        // SAFETY: this test is the sole backend owner and sets this one-shot
        // fault before drain.
        backend.fail_next_reregister.set(true);

        let completions = match backend.drain_completions() {
            Poll::Ready(completions) => completions,
            Poll::Pending => panic!("failed re-registration stranded the pending read"),
        };
        assert_eq!(completions.len(), 1);
        let (completed_token, result) = completions.into_iter().next().unwrap();
        assert_eq!(completed_token, token);
        assert!(matches!(
            result,
            Err(crate::io::IoError::Io(error))
                if error.kind() == std::io::ErrorKind::Other
                    && error.to_string() == "injected re-registration failure"
        ));
        assert_eq!(backend.pending_operation_count(), 0);
        let failed = slot_snapshot(&backend);
        assert!(failed.pending_empty);
        assert!(failed.descriptor_leases_empty);
        assert!(failed.descriptor_lease_tokens_empty);
        assert!(failed.udp_recv_buffers_empty);
        assert_eq!(failed.free_slots.as_slice(), &[0]);

        // SAFETY: both descriptors belong to this test.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn disconnected_socket_write_returns_error_without_sigpipe() {
        const CHILD: &str = "MINISS_MIO_SIGPIPE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            // Rust normally ignores SIGPIPE; restore the OS default in this
            // isolated process so the regression detects an unprotected write.
            // SAFETY: signal disposition is process-global and this branch only
            // runs in the dedicated child process spawned by the test below.
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
            let (writer, peer) = UnixStream::pair().expect("create socket pair");
            #[cfg(target_os = "macos")]
            {
                // SO_NOSIGPIPE must be set while the peer is still open: a
                // disconnected AF_UNIX socket rejects setsockopt with EINVAL.
                let enabled: libc::c_int = 1;
                // SAFETY: `writer` is a live stream socket and `enabled` is a
                // valid SO_NOSIGPIPE option value for this call.
                let result = unsafe {
                    libc::setsockopt(
                        writer.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_NOSIGPIPE,
                        (&enabled as *const libc::c_int).cast(),
                        std::mem::size_of_val(&enabled) as libc::socklen_t,
                    )
                };
                assert_eq!(result, 0, "set SO_NOSIGPIPE");
            }
            drop(peer);
            let backend = MioBackend::new().expect("mio backend");
            let token = backend
                .submit(Op::WriteStatic {
                    fd: writer.as_raw_fd(),
                    data: b"payload",
                })
                .expect("submit write to disconnected socket");
            let completions = drain_one(&backend);
            assert_eq!(completions.len(), 1);
            assert_eq!(completions[0].0, token);
            assert!(matches!(
                &completions[0].1,
                Err(crate::io::IoError::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe
            ));

            let rent_token = backend
                .submit(Op::WriteRent {
                    fd: writer.as_raw_fd(),
                    data: Buffer::from_slice(b"payload"),
                })
                .expect("submit rent write to disconnected socket");
            let rent_completions = drain_one(&backend);
            assert_eq!(rent_completions.len(), 1);
            assert_eq!(rent_completions[0].0, rent_token);
            assert!(matches!(
                &rent_completions[0].1,
                Err(crate::io::IoError::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe
            ));
            return;
        }

        let output = Command::new(std::env::current_exe().expect("resolve test executable"))
            .arg("--exact")
            .arg(concat!(
                "io::mio_poll::mio_regression_tests::",
                "disconnected_socket_write_returns_error_without_sigpipe"
            ))
            .arg("--nocapture")
            .env(CHILD, "1")
            .output()
            .expect("run SIGPIPE isolation child");
        assert!(
            output.status.success(),
            "child should return I/O error instead of SIGPIPE; status={:?}, stdout={}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn udp_send_registration_failure_returns_error_and_recycles_state() {
        let mut fds = [0; 2];
        // SAFETY: fds is a valid pair of slots for pipe(2).
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let backend = MioBackend::new().expect("mio backend");
        backend.fail_udp_send_registration.set(true);
        let result = backend.submit(Op::UdpSend {
            fd: fds[0],
            data: Buffer::from_slice(b"payload"),
            addr: "127.0.0.1:9".parse().expect("parse destination"),
        });
        assert!(matches!(result, Err(crate::io::IoError::Io(_))));
        assert_eq!(backend.pending_operation_count(), 0);
        let failed = slot_snapshot(&backend);
        assert!(failed.descriptor_leases_empty);
        assert!(failed.descriptor_lease_tokens_empty);
        assert!(failed.udp_recv_buffers_empty);
        assert_eq!(failed.pending_len, 1);
        assert_eq!(failed.free_slots.as_slice(), &[0]);

        let reused = backend
            .submit(Op::Read {
                fd: fds[0],
                offset: 0,
                len: 1,
            })
            .expect("reuse slot after failed UDP send registration");
        let reused_state = slot_snapshot(&backend);
        assert_eq!(reused_state.pending_len, 1);
        assert!(reused_state.free_slots.is_empty());
        assert!(backend.cancel(reused));
        // SAFETY: both descriptors belong to this test.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn udp_receive_registration_failure_discards_staged_buffer() {
        let backend = MioBackend::new().expect("mio backend");
        backend.fail_udp_recv_registration.set(true);
        let result = backend.submit(Op::UdpRecv {
            fd: 0,
            buffer: Buffer::with_capacity(32),
        });
        assert!(matches!(result, Err(crate::io::IoError::Io(_))));
        assert_eq!(backend.pending_operation_count(), 0);
        let failed = slot_snapshot(&backend);
        assert!(failed.descriptor_leases_empty);
        assert!(failed.descriptor_lease_tokens_empty);
        assert!(failed.udp_recv_buffers_empty);
        assert!(failed.pending_empty);
        assert_eq!(failed.free_slots.as_slice(), &[0]);
    }

    #[test]
    fn mio_backend_recycles_slot_with_bumped_generation() {
        let backend = MioBackend::new().expect("mio backend");
        let first = backend.allocate_io_token().expect("first token");
        assert_eq!(first.slot_index(), 1);
        assert_eq!(first.generation(), 1);

        // Recycle the first token: slot 1, generation bumped to 2.
        backend.recycle_io_slot(first);

        let second = backend.allocate_io_token().expect("second token");
        assert_eq!(second.slot_index(), 1);
        assert_eq!(second.generation(), 2);
        assert_eq!(second.id(), first.id() + (1u64 << 32));

        // Releasing again bumps generation to 3
        backend.recycle_io_slot(second);
        let third = backend.allocate_io_token().expect("third token");
        assert_eq!(third.slot_index(), 1);
        assert_eq!(third.generation(), 3);
    }

    #[test]
    fn mio_backend_recycle_pool_is_lifo() {
        let backend = MioBackend::new().expect("mio backend");
        let first = backend.allocate_io_token().expect("first token");
        let second = backend.allocate_io_token().expect("second token");
        assert_eq!(first.slot_index(), 1);
        assert_eq!(second.slot_index(), 2);

        backend.recycle_io_slot(second);
        backend.recycle_io_slot(first);

        // LIFO: last released is reissued first
        let pooled = backend.allocate_io_token().expect("pooled token");
        assert_eq!(pooled.slot_index(), 1);
        assert_eq!(pooled.generation(), 2);
    }
}
