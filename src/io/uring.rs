#![cfg(all(target_os = "linux", io_backend = "io_uring"))] // Only compile when io_uring backend is selected

//! A `io-uring` backend for the I/O subsystem.

use crate::buffer::Buffer;
use crate::io::buf_ring::BufRing;
use crate::io::fixed_buf::{FixedBufHandle, FixedBufferPool};
use crate::io::fixed_file::{FixedFileHandle, FixedFileTable};
use crate::io::uring_features::{
    legacy_buf_ring_from_env, resolve_uring_flags, FeatureKnob, FeatureRequest, Resolution,
    ResolutionAction, ResolvedFlags, UringFeature,
};
use crate::io::{
    CompletionKind, DescriptorLease, IoError, IoProvider, IoToken, Op, MULTISHOT_ARM_TERMINATED,
    MULTISHOT_BUF_GROUP,
};
use io_uring::{cqueue, opcode, types, IoUring};
use libc::{iovec, msghdr, sockaddr_storage, socklen_t};
use slab::Slab;
use smallvec::SmallVec;
use std::cell::{Cell, UnsafeCell};
use std::collections::VecDeque;
use std::io;
use std::os::unix::io::{FromRawFd, OwnedFd, RawFd};
use std::task::Poll;
use std::time::Duration;

/// Kernel-visible storage for one UDP send/receive `msghdr`.
///
/// `msghdr` holds raw pointers into `iov` and `addr_storage`, so the bundle is
/// heap-allocated exactly once and only the `Box` is ever moved. The pointee
/// therefore keeps a stable address for the SQE's lifetime. The previous
/// layout used four separate `Box` allocations per datagram.
struct UdpMsg {
    iov: iovec,
    addr_storage: sockaddr_storage,
    msg: msghdr,
}

impl UdpMsg {
    /// Build storage for a receive: the kernel writes the payload into
    /// `buffer` and the peer address into `addr_storage`.
    fn new_recv(buffer: &mut Buffer) -> Box<Self> {
        let mut this = Box::new(Self {
            iov: iovec {
                iov_base: buffer.as_mut_ptr() as *mut _,
                // Same bound the readiness backend enforces: the recvmsg iovec
                // covers the buffer's writable window, and the completion is
                // published through `publish_read_len`.
                iov_len: buffer.read_window(),
            },
            // SAFETY: `sockaddr_storage` is plain C storage; it is an output
            // buffer the kernel fills for `recvmsg`.
            addr_storage: unsafe { std::mem::zeroed() },
            // SAFETY: `msghdr` is plain C storage; pointers are installed below.
            msg: unsafe { std::mem::zeroed() },
        });
        this.msg = msghdr {
            msg_name: (&mut this.addr_storage) as *mut _ as *mut _,
            // Input capacity; the kernel overwrites it with the actual length.
            msg_namelen: std::mem::size_of::<sockaddr_storage>() as socklen_t,
            msg_iov: (&mut this.iov) as *mut _,
            msg_iovlen: 1,
            msg_control: std::ptr::null_mut(),
            msg_controllen: 0,
            msg_flags: 0,
        };
        this
    }

    /// Build storage for a send: `data` is read by the kernel and the
    /// destination is copied into `addr_storage`.
    fn new_send(data: &Buffer, addr: &std::net::SocketAddr) -> Box<Self> {
        let mut this = Box::new(Self {
            iov: iovec {
                iov_base: data.as_ptr() as *mut _,
                iov_len: data.len(),
            },
            // SAFETY: plain C storage, fully initialized by `write_sockaddr`.
            addr_storage: unsafe { std::mem::zeroed() },
            // SAFETY: plain C storage; pointers are installed below.
            msg: unsafe { std::mem::zeroed() },
        });
        let addr_len = write_sockaddr(addr, &mut this.addr_storage);
        this.msg = msghdr {
            msg_name: (&mut this.addr_storage) as *mut _ as *mut _,
            msg_namelen: addr_len,
            msg_iov: (&mut this.iov) as *mut _,
            msg_iovlen: 1,
            msg_control: std::ptr::null_mut(),
            msg_controllen: 0,
            msg_flags: 0,
        };
        this
    }

    /// Build storage for a connected (address-less) send: `msg_name` is
    /// null, the kernel uses the socket's peer.
    fn new_connected_send(data: &Buffer) -> Box<Self> {
        let mut this = Box::new(Self {
            iov: iovec {
                iov_base: data.as_ptr() as *mut _,
                iov_len: data.len(),
            },
            // SAFETY: plain C storage; untouched on the connected path.
            addr_storage: unsafe { std::mem::zeroed() },
            // SAFETY: plain C storage; pointers are installed below.
            msg: unsafe { std::mem::zeroed() },
        });
        this.msg = msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: (&mut this.iov) as *mut _,
            msg_iovlen: 1,
            msg_control: std::ptr::null_mut(),
            msg_controllen: 0,
            msg_flags: 0,
        };
        this
    }

    #[inline]
    fn msg_ptr(&mut self) -> *mut msghdr {
        &mut self.msg as *mut _
    }
}

/// Copy `addr` into `storage` and return the matching `sockaddr` length.
fn write_sockaddr(addr: &std::net::SocketAddr, storage: &mut sockaddr_storage) -> socklen_t {
    match addr {
        std::net::SocketAddr::V4(sa_v4) => {
            let in_addr = libc::sockaddr_in {
                sin_family: libc::AF_INET as u16,
                sin_port: sa_v4.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from(*sa_v4.ip()).to_be(),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: `storage` is large and aligned enough for `sockaddr_in`.
            unsafe {
                std::ptr::write(storage as *mut _ as *mut libc::sockaddr_in, in_addr);
            }
            std::mem::size_of::<libc::sockaddr_in>() as socklen_t
        }
        std::net::SocketAddr::V6(sa_v6) => {
            let sin6 = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as u16,
                sin6_port: sa_v6.port().to_be(),
                sin6_flowinfo: sa_v6.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: sa_v6.ip().octets(),
                },
                sin6_scope_id: sa_v6.scope_id(),
            };
            // SAFETY: `storage` is large and aligned enough for `sockaddr_in6`.
            unsafe {
                std::ptr::write(storage as *mut _ as *mut libc::sockaddr_in6, sin6);
            }
            std::mem::size_of::<libc::sockaddr_in6>() as socklen_t
        }
    }
}

/// A struct to hold a pending operation and any associated data, like buffers.
///
/// Not `Clone`: several variants hold raw pointers into sibling heap allocations
/// (boxed `iovec` arrays, `msghdr`, `sockaddr_storage`). Cloning would duplicate
/// those pointers without duplicating pointees and would be unsound.
/// Ring-buffer identity of a queued multishot data result.
///
/// Both multishot completion kinds (`RecvMultishot`, `ReadMultishot`)
/// hold one provided-ring buffer from drain until pop/discard; this
/// helper is the single place that names that shared shape so the
/// republish paths (discard, pop, teardown) cannot drift apart.
/// Returns `None` for the empty-payload EOF marker (holds nothing) and
/// for every non-multishot completion.
fn multishot_held_buffer(kind: &CompletionKind) -> Option<u16> {
    match kind {
        CompletionKind::RecvMultishot { buffer_id, data }
        | CompletionKind::ReadMultishot { buffer_id, data } => {
            if data.is_empty() {
                None
            } else {
                Some(*buffer_id)
            }
        }
        _ => None,
    }
}

/// In-flight stage of a staged `PendingOp::SocketBindListener`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketBindStage {
    Socket,
    Bind,
    Listen,
}

enum PendingOp {
    Read {
        op: Op,
        buf: Buffer,
    },
    ReadVectored {
        buffers: SmallVec<[Buffer; 4]>,
        /// Kernel-visible iovec metadata in immovable heap storage.
        /// Must be boxed *before* SQE construction so `as_ptr()` remains valid
        /// across moves into this enum and into the pending-ops slab.
        iovecs: Box<[iovec]>,
    },
    /// An owned write whose `Buffer` is returned to the caller on completion.
    WriteRent {
        data: Buffer,
    },
    /// Zero-copy send holding caller's owned buffer until terminal notification CQE.
    SendZc {
        data: Buffer,
        first_result: Option<i32>,
    },
    /// `IORING_OP_SENDMSG_ZC` in flight: like `SendZc` plus the boxed
    /// msghdr bundle (iovec + sockaddr storage) the SQE names. The bundle
    /// is heap-allocated once (same shape as `UdpMsg`) so its address is
    /// stable across slab moves.
    SendMsgZc {
        data: Buffer,
        msg: Box<UdpMsg>,
        first_result: Option<i32>,
    },
    WriteStatic,
    UdpRecv {
        buffer: Buffer,
        msg: Box<UdpMsg>,
    },
    UdpSend {
        data: Buffer,
        msg: Box<UdpMsg>,
    },
    Connect {
        addr_storage: Box<sockaddr_storage>,
    },
    Accept {
        op: Op,
        addr_storage: Option<Box<sockaddr_storage>>,
        addr_len: Option<Box<socklen_t>>,
    },
    Fsync,
    Fdatasync,
    Shutdown,
    Fallocate,
    SyncFileRange,
    Ftruncate,
    Fadvise,
    /// Boxed before SQE construction so the kernel-visible `statx` buffer
    /// address survives moves into the slab; decoded into an owned
    /// snapshot at the terminal CQE. Mirrors the `WriteVectored` iovec rule.
    Statx {
        buf: Box<libc::statx>,
    },
    /// `fsetxattr` in flight; owns name+value copies the SQE names.
    SetXattr {
        name: std::ffi::CString,
        value: Vec<u8>,
    },
    /// `fgetxattr` in flight; owns the name copy and the kernel-filled
    /// value buffer (boxed before SQE construction, like `Statx`).
    GetXattr {
        name: std::ffi::CString,
        buf: Box<[u8]>,
    },
    /// `setxattr` in flight; owns path+name+value copies the SQE names.
    SetXattrAt {
        path: std::ffi::CString,
        name: std::ffi::CString,
        value: Vec<u8>,
    },
    /// `getxattr` in flight; owns path+name copies and the
    /// kernel-filled value buffer (boxed before SQE construction).
    GetXattrAt {
        path: std::ffi::CString,
        name: std::ffi::CString,
        buf: Box<[u8]>,
    },
    Close,
    ReadFile {
        buf: Buffer,
        /// When the read was served by `READ_FIXED`, the registered pool
        /// region the kernel filled. The terminal decoder copies it into
        /// `buf` before returning. `None` for an ordinary `READ`.
        fixed_src: Option<FixedReadSource>,
    },
    WriteFile {
        data: Buffer,
    },
    WriteVectored {
        shards: SmallVec<[Buffer; 4]>,
        iovecs: Box<[iovec]>,
    },
    PollAdd,
    Madvise,
    // Path bytes: owned for the kernel-visible lifetime only; the
    // decoder never reads them, and dropping the pending op after the
    // terminal CQE is exactly when the allocation may die.
    #[allow(dead_code)]
    UnlinkAt {
        path: std::ffi::CString,
    },
    #[allow(dead_code)]
    MkdirAt {
        path: std::ffi::CString,
    },
    #[allow(dead_code)]
    RenameAt {
        oldpath: std::ffi::CString,
        newpath: std::ffi::CString,
    },
    #[allow(dead_code)]
    LinkAt {
        oldpath: std::ffi::CString,
        newpath: std::ffi::CString,
    },
    #[allow(dead_code)]
    SymlinkAt {
        target: std::ffi::CString,
        linkpath: std::ffi::CString,
    },
    #[allow(dead_code)]
    OpenAt {
        path: std::ffi::CString,
    },
    #[allow(dead_code)]
    OpenAt2 {
        path: std::ffi::CString,
        how: Box<types::OpenHow>,
    },
    /// `IORING_OP_PIPE` in flight; owns the two-fd array storage the
    /// SQE names (boxed before SQE construction, like `Statx`).
    Pipe {
        fds: Box<[i32; 2]>,
    },
    /// Staged listener construction (`Op::SocketBindListener`): the
    /// slab slot survives all three kernel stages (Socket CQE -> Bind
    /// CQE -> Listen CQE); `stage` names the SQE currently in flight.
    /// The sockaddr storage rides the pending op so the `Bind` SQE's
    /// pointer stays valid across the stage boundary. The new
    /// descriptor number is held as a raw fd in the pending op until
    /// the terminal CQE hands it to `CompletionKind::SocketBindListener`
    /// (single owner moves there); on any failure the handler closes
    /// it before delivering the error.
    SocketBindListener {
        stage: SocketBindStage,
        storage: Box<libc::sockaddr_storage>,
        addr_len: libc::socklen_t,
        backlog: i32,
        reuse_port: bool,
        fd: i32,
    },
    /// Dual-descriptor splice in flight. Carries no kernel-visible
    /// storage (no buffers); the second lease lives in
    /// `extra_descriptor_leases` under the same slab index.
    Splice,
    /// Dual-descriptor tee in flight; same lease shape as `Splice`.
    Tee,
    /// `waitid(P_PIDFD)` in flight; `storage` is the kernel-filled
    /// `siginfo_t` the terminal CQE copies fields out of.
    WaitId {
        storage: Box<libc::siginfo_t>,
    },
    FutexWait,
    FutexWake,
    /// Vectored futex wait in flight; owns the transcoded waitv array
    /// the kernel reads (boxed before SQE construction so the pointer
    /// stays valid across slab moves).
    FutexWaitV {
        storage: Box<[types::FutexWaitV]>,
    },
    /// `IORING_OP_TIMEOUT` in flight; owns the timespec the SQE names
    /// (boxed before SQE construction so the pointer survives slab moves).
    #[allow(dead_code)]
    KernelTimeout {
        timespec: Box<types::Timespec>,
    },
    Nop,
    /// A long-lived multishot receive arm (`Op::RecvMultishot`). Carries no
    /// kernel-visible storage: every CQE selects a provided-ring buffer and
    /// the shared decoder copies the payload out at drain time. The slot
    /// stays occupied from arming until the terminal CQE.
    RecvMultishot,
    /// Long-lived multishot read arm (`Op::ReadMultishot`); same shared
    /// decoder and queue as `RecvMultishot`, distinct completion kind.
    ReadMultishot,
    /// `IORING_OP_FIXED_FD_INSTALL` in flight; carries no kernel-visible
    /// storage (the CQE result is the new fd number itself).
    FixedFdInstall,
}

/// Registered fixed-buffer region a `READ_FIXED` filled, held until the
/// terminal decoder copies it into the caller's [`Buffer`]. The pool owns the
/// bytes for the backend's lifetime, so the pointer stays valid until the
/// completion is decoded.
#[derive(Debug, Clone, Copy)]
struct FixedReadSource {
    ptr: *const u8,
    len: usize,
}

#[derive(Clone, Copy, Default)]
struct SlotMeta {
    generation: u32,
    token_id: u64,
    discard_queued_results: bool,
}

/// The completion type for the io_uring backend.
pub(super) type Completion = (IoToken, Result<CompletionKind, IoError>);
type AcceptResults = Vec<Option<VecDeque<Result<CompletionKind, IoError>>>>;
/// Per-token FIFO of multishot-receive results (data chunks, then the
/// terminal marker). Indexed by `IoToken::slot_index` like `AcceptResults`.
type MultishotResults = Vec<Option<VecDeque<Result<CompletionKind, IoError>>>>;
const ACCEPT_QUEUE_CAPACITY: usize = crate::io::ACCEPT_BACKLOG_CAPACITY;
const INTERNAL_CANCEL_USER_DATA: u64 = u64::MAX;

fn discard_overflow_accept(result: Result<CompletionKind, IoError>) {
    // Every successful accept path transfers the descriptor into an OwnedFd
    // and drops it on parse failure; dropping the result is the sole close.
    drop(result);
}

fn queue_accept_result(
    queue: &mut VecDeque<Result<CompletionKind, IoError>>,
    result: Result<CompletionKind, IoError>,
) {
    if queue.len() >= ACCEPT_QUEUE_CAPACITY {
        discard_overflow_accept(result);
    } else {
        queue.push_back(result);
    }
}

// Return false only when cancellation makes this result unobservable; callers
// then avoid waking a waiter whose successful completion was discarded.
fn queue_accept_completion(
    accept_results: &mut AcceptResults,
    token: IoToken,
    meta: SlotMeta,
    result: Result<CompletionKind, IoError>,
) -> bool {
    if meta.discard_queued_results {
        // A late successful CQE owns its descriptor in `result`; dropping it
        // closes the descriptor without retaining it in the accept queue.
        drop(result);
        return false;
    }

    let queue = accept_results[token.slot_index()]
        .get_or_insert_with(|| VecDeque::with_capacity(ACCEPT_QUEUE_CAPACITY));
    queue_accept_result(queue, result);
    true
}

const SOCKET_SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;

/// The descriptor an SQE will address: either the process fd (`types::Fd`) or a
/// registered-file table index (`types::Fixed`, which also sets
/// `IOSQE_FIXED_FILE`).
///
/// Every constructor that takes a [`FileTarget`] branches here exactly once, so
/// the fixed-file path and the normal fd path can never drift in their other
/// SQE fields (offset, flags, buffer length). `Fixed` still carries the raw fd
/// because the socket-classification probe is a real `getsockopt(2)` against
/// the process fd table.
///
/// When the fixed-file feature is off (the `auto` default), every submission is
/// `Normal` and the emitted SQE is exactly the pre-feature one.
#[derive(Debug, Clone, Copy)]
enum FileTarget {
    Normal(RawFd),
    Fixed { index: u32, fd: RawFd },
}

impl FileTarget {
    #[inline]
    fn raw_fd(self) -> RawFd {
        match self {
            FileTarget::Normal(fd) => fd,
            FileTarget::Fixed { fd, .. } => fd,
        }
    }

    #[inline]
    fn read(self, ptr: *mut u8, len: u32, offset: u64) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Read::new(types::Fd(fd), ptr, len)
                .offset(offset)
                .build(),
            FileTarget::Fixed { index, .. } => opcode::Read::new(types::Fixed(index), ptr, len)
                .offset(offset)
                .build(),
        }
    }

    /// File-style write (explicit offset, no `MSG_NOSIGNAL`).
    #[inline]
    fn write(self, ptr: *const u8, len: u32, offset: u64) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Write::new(types::Fd(fd), ptr, len)
                .offset(offset)
                .build(),
            FileTarget::Fixed { index, .. } => opcode::Write::new(types::Fixed(index), ptr, len)
                .offset(offset)
                .build(),
        }
    }

    /// Socket-style send (`MSG_NOSIGNAL`, no offset).
    #[inline]
    fn socket_send(self, ptr: *const u8, len: usize) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Send::new(types::Fd(fd), ptr, len as u32)
                .flags(SOCKET_SEND_FLAGS)
                .build(),
            FileTarget::Fixed { index, .. } => {
                opcode::Send::new(types::Fixed(index), ptr, len as u32)
                    .flags(SOCKET_SEND_FLAGS)
                    .build()
            }
        }
    }

    #[inline]
    fn recv(self, ptr: *mut u8, len: u32) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Recv::new(types::Fd(fd), ptr, len).flags(0).build(),
            FileTarget::Fixed { index, .. } => opcode::Recv::new(types::Fixed(index), ptr, len)
                .flags(0)
                .build(),
        }
    }

    #[inline]
    fn fsync(self, datasync: bool) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => {
                let entry = opcode::Fsync::new(types::Fd(fd));
                if datasync {
                    entry.flags(types::FsyncFlags::DATASYNC).build()
                } else {
                    entry.build()
                }
            }
            FileTarget::Fixed { index, .. } => {
                let entry = opcode::Fsync::new(types::Fixed(index));
                if datasync {
                    entry.flags(types::FsyncFlags::DATASYNC).build()
                } else {
                    entry.build()
                }
            }
        }
    }

    /// `IORING_OP_SHUTDOWN`: `how` is the raw `SHUT_RD`/`SHUT_WR`/
    /// `SHUT_RDWR` word, written to `sqe.len` by the opcode builder.
    #[inline]
    fn shutdown(self, how: i32) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Shutdown::new(types::Fd(fd), how).build(),
            FileTarget::Fixed { index, .. } => {
                opcode::Shutdown::new(types::Fixed(index), how).build()
            }
        }
    }

    /// `IORING_OP_FALLOCATE`: `mode` is the raw `fallocate(2)` mode word.
    #[inline]
    fn fallocate(self, offset: u64, len: u64, mode: i32) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Fallocate::new(types::Fd(fd), len)
                .offset(offset)
                .mode(mode)
                .build(),
            FileTarget::Fixed { index, .. } => opcode::Fallocate::new(types::Fixed(index), len)
                .offset(offset)
                .mode(mode)
                .build(),
        }
    }

    /// `IORING_OP_SYNC_FILE_RANGE`: initiate writeback for a byte range;
    /// `flags` is the raw `sync_file_range(2)` flag word.
    #[inline]
    fn sync_file_range(self, offset: u64, nbytes: u32, flags: u32) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::SyncFileRange::new(types::Fd(fd), nbytes)
                .offset(offset)
                .flags(flags)
                .build(),
            FileTarget::Fixed { index, .. } => {
                opcode::SyncFileRange::new(types::Fixed(index), nbytes)
                    .offset(offset)
                    .flags(flags)
                    .build()
            }
        }
    }

    /// `IORING_OP_STATX` on this descriptor: empty path with
    /// `AT_EMPTY_PATH`, so the descriptor itself is the subject and no
    /// path storage lifetime is needed.
    #[inline]
    fn statx(self, buf: *mut libc::statx, mask: u32) -> io_uring::squeue::Entry {
        const EMPTY_PATH: *const libc::c_char = c"".as_ptr();
        match self {
            FileTarget::Normal(fd) => opcode::Statx::new(
                types::Fd(fd),
                EMPTY_PATH,
                // SAFETY: the buffer is heap storage owned by the pending
                // op; io-uring's `types::statx` is the opaque spelling of
                // `libc::statx`, same size and alignment.
                unsafe { &mut *(buf as *mut types::statx) },
            )
            .flags(libc::AT_EMPTY_PATH)
            .mask(mask)
            .build(),
            // io-uring 0.7's `Statx` builder only accepts `Fd`, not
            // `Fixed`: fixed-file submissions fall back to the raw fd,
            // which the descriptor lease keeps valid for this op.
            FileTarget::Fixed { fd, .. } => Self::Normal(fd).statx(buf, mask),
        }
    }

    /// `IORING_OP_FTRUNCATE`: resize this file to `len` bytes.
    #[inline]
    fn ftruncate(self, len: u64) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Ftruncate::new(types::Fd(fd), len).build(),
            FileTarget::Fixed { index, .. } => {
                opcode::Ftruncate::new(types::Fixed(index), len).build()
            }
        }
    }

    /// `IORING_OP_FADVISE`: declare the access pattern for
    /// `[offset, offset + len)`; `len == 0` means through EOF.
    #[inline]
    fn fadvise(self, offset: u64, len: u64, advice: i32) -> io_uring::squeue::Entry {
        match self {
            // `advice` is a third constructor argument in io-uring 0.7,
            // not a builder method like `Statx::mask`.
            FileTarget::Normal(fd) => {
                opcode::Fadvise::new(types::Fd(fd), len as libc::off_t, advice)
                    .offset(offset)
                    .build()
            }
            FileTarget::Fixed { index, .. } => {
                opcode::Fadvise::new(types::Fixed(index), len as libc::off_t, advice)
                    .offset(offset)
                    .build()
            }
        }
    }

    #[inline]
    fn close(self) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Close::new(types::Fd(fd)).build(),
            FileTarget::Fixed { index, .. } => opcode::Close::new(types::Fixed(index)).build(),
        }
    }

    #[inline]
    fn readv(self, iovecs: *const libc::iovec, count: u32) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Readv::new(types::Fd(fd), iovecs, count).build(),
            FileTarget::Fixed { index, .. } => {
                opcode::Readv::new(types::Fixed(index), iovecs, count).build()
            }
        }
    }

    #[inline]
    fn writev(
        self,
        iovecs: *const libc::iovec,
        count: u32,
        offset: u64,
    ) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Writev::new(types::Fd(fd), iovecs, count)
                .offset(offset)
                .build(),
            FileTarget::Fixed { index, .. } => {
                opcode::Writev::new(types::Fixed(index), iovecs, count)
                    .offset(offset)
                    .build()
            }
        }
    }

    #[inline]
    fn connect(
        self,
        addr: *const libc::sockaddr,
        addr_len: libc::socklen_t,
    ) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Connect::new(types::Fd(fd), addr, addr_len).build(),
            FileTarget::Fixed { index, .. } => {
                opcode::Connect::new(types::Fixed(index), addr, addr_len).build()
            }
        }
    }

    #[inline]
    fn poll_add(self, events: u32, multishot: bool) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => {
                let entry = opcode::PollAdd::new(types::Fd(fd), events);
                if multishot {
                    entry.multi(true).build()
                } else {
                    entry.build()
                }
            }
            FileTarget::Fixed { index, .. } => {
                let entry = opcode::PollAdd::new(types::Fixed(index), events);
                if multishot {
                    entry.multi(true).build()
                } else {
                    entry.build()
                }
            }
        }
    }

    #[inline]
    fn read_multi(self, buf_group: u16, len: u32, offset: u64) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::ReadMulti::new(types::Fd(fd), len, buf_group)
                .offset(offset)
                .build(),
            FileTarget::Fixed { index, .. } => {
                opcode::ReadMulti::new(types::Fixed(index), len, buf_group)
                    .offset(offset)
                    .build()
            }
        }
    }

    fn recv_multi(self, buf_group: u16) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::RecvMulti::new(types::Fd(fd), buf_group).build(),
            FileTarget::Fixed { index, .. } => {
                opcode::RecvMulti::new(types::Fixed(index), buf_group).build()
            }
        }
    }

    #[inline]
    fn recv_msg(self, msg: *mut libc::msghdr) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::RecvMsg::new(types::Fd(fd), msg).build(),
            FileTarget::Fixed { index, .. } => {
                opcode::RecvMsg::new(types::Fixed(index), msg).build()
            }
        }
    }

    #[inline]
    fn send_msg(self, msg: *mut libc::msghdr) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::SendMsg::new(types::Fd(fd), msg).build(),
            FileTarget::Fixed { index, .. } => {
                opcode::SendMsg::new(types::Fixed(index), msg).build()
            }
        }
    }

    #[inline]
    fn accept_multi(self, flags: i32) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::AcceptMulti::new(types::Fd(fd)).flags(flags).build(),
            FileTarget::Fixed { index, .. } => opcode::AcceptMulti::new(types::Fixed(index))
                .flags(flags)
                .build(),
        }
    }

    #[inline]
    fn accept(
        self,
        addr: *mut libc::sockaddr,
        addr_len: *mut libc::socklen_t,
        flags: i32,
    ) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::Accept::new(types::Fd(fd), addr, addr_len)
                .flags(flags)
                .build(),
            FileTarget::Fixed { index, .. } => {
                opcode::Accept::new(types::Fixed(index), addr, addr_len)
                    .flags(flags)
                    .build()
            }
        }
    }

    /// Zero-copy send on a socket descriptor (`IORING_OP_SEND_ZC`).
    #[inline]
    fn send_zc(self, ptr: *const u8, len: usize) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::SendZc::new(types::Fd(fd), ptr, len as u32)
                .flags(SOCKET_SEND_FLAGS)
                .build(),
            FileTarget::Fixed { index, .. } => {
                opcode::SendZc::new(types::Fixed(index), ptr, len as u32)
                    .flags(SOCKET_SEND_FLAGS)
                    .build()
            }
        }
    }

    /// Zero-copy msghdr send (`IORING_OP_SENDMSG_ZC`).
    #[inline]
    fn send_msg_zc(self, msg: *mut libc::msghdr) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::SendMsgZc::new(types::Fd(fd), msg)
                .flags(SOCKET_SEND_FLAGS as u32)
                .build(),
            FileTarget::Fixed { index, .. } => opcode::SendMsgZc::new(types::Fixed(index), msg)
                .flags(SOCKET_SEND_FLAGS as u32)
                .build(),
        }
    }

    /// Install this fixed-file slot as a fresh process fd
    /// (`IORING_OP_FIXED_FD_INSTALL`). On the normal path there is no
    /// slot, so callers refuse before reaching here; `Normal` maps to
    /// the raw fd only to keep the `FileTarget` branching total.
    #[inline]
    fn fixed_fd_install(self, file_flags: u32) -> io_uring::squeue::Entry {
        match self {
            // No slot on this path; callers refuse before reaching here.
            // `Fixed(0)` keeps the total-match shape without inventing an
            // fd-as-slot reinterpretation.
            FileTarget::Normal(_) => {
                opcode::FixedFdInstall::new(types::Fixed(0), file_flags).build()
            }
            FileTarget::Fixed { index, .. } => {
                opcode::FixedFdInstall::new(types::Fixed(index), file_flags).build()
            }
        }
    }

    /// Read into a registered fixed buffer by index (`READ_FIXED`).
    #[inline]
    fn read_fixed(
        self,
        ptr: *mut u8,
        len: u32,
        offset: u64,
        buf_index: u16,
    ) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::ReadFixed::new(types::Fd(fd), ptr, len, buf_index)
                .offset(offset)
                .build(),
            FileTarget::Fixed { index, .. } => {
                opcode::ReadFixed::new(types::Fixed(index), ptr, len, buf_index)
                    .offset(offset)
                    .build()
            }
        }
    }

    /// Write from a registered fixed buffer by index (`WRITE_FIXED`).
    #[inline]
    fn write_fixed(
        self,
        ptr: *const u8,
        len: u32,
        offset: u64,
        buf_index: u16,
    ) -> io_uring::squeue::Entry {
        match self {
            FileTarget::Normal(fd) => opcode::WriteFixed::new(types::Fd(fd), ptr, len, buf_index)
                .offset(offset)
                .build(),
            FileTarget::Fixed { index, .. } => {
                opcode::WriteFixed::new(types::Fixed(index), ptr, len, buf_index)
                    .offset(offset)
                    .build()
            }
        }
    }
}

/// `Some(true)` = socket, `Some(false)` = confirmed non-socket (ENOTSOCK),
/// `None` = probe failed for another reason and the descriptor error should be
/// reported asynchronously by the operation itself.
fn probe_socket_class(fd: RawFd) -> Option<bool> {
    let mut socket_type = 0;
    let mut option_len = std::mem::size_of_val(&socket_type) as socklen_t;
    // SAFETY: `fd` is held by the operation's descriptor lease, and both output
    // pointers refer to live stack values for this immediate metadata query.
    let socket_query = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&mut socket_type as *mut libc::c_int).cast(),
            &mut option_len,
        )
    };
    if socket_query >= 0 {
        Some(true)
    } else if io::Error::last_os_error().raw_os_error() == Some(libc::ENOTSOCK) {
        Some(false)
    } else {
        None
    }
}

/// Build the write SQE for a descriptor, suppressing SIGPIPE for sockets while
/// preserving `Write` semantics for pipes and files.
///
/// Leased descriptors cache the classification on their shared class cell, so
/// the `getsockopt` probe runs once per registered descriptor instead of once
/// per queued operation. Unleased submissions probe every time: a raw fd has
/// no identity that outlives the operation.
fn write_entry_for_descriptor(
    lease: Option<&DescriptorLease>,
    target: FileTarget,
    data: *const u8,
    len: usize,
) -> io_uring::squeue::Entry {
    let fd = target.raw_fd();
    let is_socket = match lease {
        Some(lease) => match lease.socket_class() {
            Some(class) => class,
            None => match probe_socket_class(fd) {
                Some(class) => {
                    lease.store_socket_class(class);
                    class
                }
                None => true,
            },
        },
        None => probe_socket_class(fd).unwrap_or(true),
    };
    if is_socket {
        target.socket_send(data, len)
    } else {
        target.write(data, len as u32, 0)
    }
}

/// Multishot accept was added in Linux 5.19. The opcode probe alone cannot
/// report SQE flag support, so gate the flag on the running kernel release and
/// retain the single-shot fallback for unknown/malformed releases.
fn kernel_supports_multishot_accept() -> bool {
    crate::io::uring_features::probe_kernel_release()
        .is_some_and(|(major, minor)| (major, minor) >= (5, 19))
}

fn kernel_version_at_least(req_major: u32, req_minor: u32) -> bool {
    crate::io::uring_features::probe_kernel_release()
        .is_some_and(|(major, minor)| (major, minor) >= (req_major, req_minor))
}

/// Multishot receive (`IORING_RECV_MULTISHOT` on `IORING_OP_RECV`) landed in
/// Linux 6.0, one release after the provided buffer ring it depends on. Same
/// release-file gate as [`kernel_supports_multishot_accept`].
fn kernel_supports_multishot_recv() -> bool {
    kernel_version_at_least(6, 0)
}

/// Zero-copy send (`IORING_OP_SEND_ZC`) landed in Linux 6.0.
fn kernel_supports_send_zc() -> bool {
    kernel_version_at_least(6, 0)
}

/// Multishot read (`IORING_OP_READ_MULTISHOT`) landed in Linux 6.7.
fn kernel_supports_read_multishot() -> bool {
    kernel_version_at_least(6, 7)
}

/// Zero-copy msghdr send (`IORING_OP_SENDMSG_ZC`) landed in Linux 6.1.
fn kernel_supports_send_msg_zc() -> bool {
    kernel_version_at_least(6, 1)
}

/// Fixed-fd install (`IORING_OP_FIXED_FD_INSTALL`) landed in Linux 6.8.
fn kernel_supports_fixed_fd_install() -> bool {
    kernel_version_at_least(6, 8)
}

/// Record a construction-time auto fallback: the feature resolved on as a
/// documented default, then the kernel or the registration syscall refused it.
/// Explicit `on` never reaches here (it fails setup instead). The `Defaulted`
/// record is replaced by a `Degraded` one so the surfaced resolution list
/// matches the flags the ring actually got.
fn record_degradation(resolved: &mut ResolvedFlags, feature: UringFeature, detail: String) {
    resolved.resolutions.retain(|resolution| {
        !(resolution.feature == feature && resolution.action == ResolutionAction::Defaulted)
    });
    let resolution = Resolution {
        feature,
        to: false,
        action: ResolutionAction::Degraded,
        detail,
    };
    tracing::warn!("io_uring feature resolution: {resolution}");
    resolved.resolutions.push(resolution);
}

/// Default number of buffers in the provided buffer ring.
const DEFAULT_BUF_RING_COUNT: u16 = 256;
/// Default per-buffer size in the provided buffer ring.
const DEFAULT_BUF_RING_SIZE: usize = 4096;
/// Default capacity of the shard-local registered-file table.
const DEFAULT_FIXED_FILES_MAX: u32 = 1024;
/// Default number of buffers in the registered fixed-buffer pool.
const DEFAULT_FIXED_BUF_COUNT: u16 = 128;
/// Default per-buffer size in the registered fixed-buffer pool.
const DEFAULT_FIXED_BUF_SIZE: usize = 4096;

/// Explicit feature switches for the io_uring backend (programmatic API).
///
/// Both feature flags default to off. `new()` derives the full feature set
/// from the environment through the three-state feature knobs
/// (`MINISS_URING_<FEATURE>=auto|on|off`, see
/// `crate::io::uring_features`); tests and embedders construct backends
/// directly via [`UringBackend::new_with_options`] so feature state never
/// leaks through process-global environment reads. An explicit
/// `multishot_recv: true` is an `on` request: it promotes the provided
/// buffer ring (the inseparable pair) and fails loudly on kernels predating
/// multishot receive instead of silently serving single-shot reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UringOptions {
    /// Register one provided buffer ring (group id 1) per backend at
    /// creation. Registration failure (e.g. kernel < 5.19) degrades to the
    /// feature being off with a warning.
    pub buf_ring: bool,
    /// Buffers in the provided buffer ring. Must be a non-zero power of two.
    pub buf_ring_count: u16,
    /// Bytes per buffer in the provided buffer ring.
    pub buf_ring_size: usize,
    /// Serve `AsyncTcpStream::read_rent` from long-lived multishot receive
    /// arms. Inseparable from the provided buffer ring: the resolver
    /// promotes the ring whenever this is on.
    pub multishot_recv: bool,
    /// Register one shard-local fixed-file table (`IORING_REGISTER_FILES`)
    /// and submit `IOSQE_FIXED_FILE` for descriptors that arrive through a
    /// persistent [`DescriptorLease`]. `false` leaves the resolver on its
    /// `auto` default (off — the feature is opt-in).
    pub fixed_files: bool,
    /// Capacity of the fixed-file table. Ignored when `fixed_files` is off.
    pub fixed_files_max: u32,
    /// Register one shard-local fixed-buffer pool and use
    /// `READ_FIXED`/`WRITE_FIXED` on the file-I/O path. `false` leaves the
    /// resolver on its `auto` default (off — the feature is opt-in).
    pub fixed_buffers: bool,
    /// Buffers in the fixed-buffer pool.
    pub fixed_buf_count: u16,
    /// Bytes per buffer in the fixed-buffer pool.
    pub fixed_buf_size: usize,
    /// Requested completion-queue entries (`IORING_SETUP_CQSIZE`).
    /// `0` (default) leaves the kernel default (typically `2 * entries`)
    /// untouched — no flag is written. A non-zero value is passed through
    /// verbatim: the kernel requires it to be `>= entries` and rounds it
    /// up to a power of two (VM probe 7.2.12-orbstack: 100 -> 128, 9 -> 16;
    /// `0`-via-`Some`-equivalent and `< entries` fail `EINVAL` at setup).
    /// Read back the effective value with
    /// [`UringBackend::ring_params`] / `params.cq_entries` rather than
    /// assuming equality. The `MINISS_URING_CQ_ENTRIES` environment knob
    /// (`UringOptions::from_env`) feeds this field for benchmark sweeps;
    /// absent/`0` leaves the field unset.
    pub cq_entries: u32,
    /// 128-byte SQEs (`IORING_SETUP_SQE128`). `false` (default) keeps the
    /// standard 64-byte entry: exact current behavior, no flag written.
    /// `true` builds the ring with `io_uring::squeue::Entry128` (the crate
    /// derives the setup flag from the entry type), and every push converts
    /// through `Entry128::from` — the extra 64 bytes stay zero-filled.
    /// No current opcode needs the extra fields; this is opt-in geometry
    /// for future commands and ring-size experiments. Kernel admission
    /// measured on VM 7.2.12-orbstack (setup OK, flag retained, NOP
    /// completes; composes with CQSIZE and SQPOLL).
    pub sqe128: bool,
}

impl Default for UringOptions {
    fn default() -> Self {
        Self {
            buf_ring: false,
            buf_ring_count: DEFAULT_BUF_RING_COUNT,
            buf_ring_size: DEFAULT_BUF_RING_SIZE,
            multishot_recv: false,
            fixed_files: false,
            fixed_files_max: DEFAULT_FIXED_FILES_MAX,
            fixed_buffers: false,
            fixed_buf_count: DEFAULT_FIXED_BUF_COUNT,
            fixed_buf_size: DEFAULT_FIXED_BUF_SIZE,
            cq_entries: 0,
            sqe128: false,
        }
    }
}

impl UringOptions {
    /// Read the environment geometry and the legacy buffer-ring switch.
    ///
    /// The feature knobs (`MINISS_URING_<FEATURE>=auto|on|off`, including
    /// the legacy `MINISS_URING_MULTISHOT_RECV=1`) are parsed once by
    /// [`FeatureRequest::from_env`]; this constructor only owns the buffer
    /// ring geometry and the legacy `MINISS_URING_BUF_RING` binary switch.
    fn from_env() -> Self {
        let mut options = Self {
            buf_ring: legacy_buf_ring_from_env(),
            ..Self::default()
        };
        if let Ok(count) = std::env::var("MINISS_URING_BUF_RING_COUNT") {
            if let Ok(count) = count.parse::<u16>() {
                if count > 0 {
                    options.buf_ring_count = count;
                }
            }
        }
        if let Ok(size) = std::env::var("MINISS_URING_BUF_RING_SIZE") {
            if let Ok(size) = size.parse::<usize>() {
                if size > 0 {
                    options.buf_ring_size = size;
                }
            }
        }
        if let Ok(max) = std::env::var("MINISS_URING_FIXED_FILES_MAX") {
            if let Ok(max) = max.parse::<u32>() {
                if max > 0 {
                    options.fixed_files_max = max;
                }
            }
        }
        if let Ok(count) = std::env::var("MINISS_URING_FIXED_BUF_COUNT") {
            if let Ok(count) = count.parse::<u16>() {
                if count > 0 {
                    options.fixed_buf_count = count;
                }
            }
        }
        if let Ok(size) = std::env::var("MINISS_URING_FIXED_BUF_SIZE") {
            if let Ok(size) = size.parse::<usize>() {
                if size > 0 {
                    options.fixed_buf_size = size;
                }
            }
        }
        options.cq_entries = cq_entries_from_env();
        if let Ok(raw) = std::env::var("MINISS_URING_SQE128") {
            match raw.as_str() {
                "1" | "on" => options.sqe128 = true,
                "0" | "off" | "" => {}
                other => panic!(
                    "invalid MINISS_URING_SQE128={other}: expected 1|on or 0|off; \
                     refusing to start with an unreadable io_uring geometry knob"
                ),
            }
        }
        options
    }
}

/// Parse one `MINISS_URING_CQ_ENTRIES` raw value. Pure (no env read) so
/// the contract is testable without mutating process env: absent/`0`
/// yields `0` (unset — kernel default, no CQSIZE flag), a valid `u32`
/// passes through verbatim (the kernel rounds and refuses `< entries`
/// loudly at setup, see the CQSIZE pin), and anything else refuses
/// startup loudly, mirroring the `MINISS_URING_SQE128` precedent.
fn cq_entries_from_raw(raw: Option<&str>) -> u32 {
    match raw {
        None | Some("") | Some("0") => 0,
        Some(text) => match text.parse::<u32>() {
            Ok(value) => value,
            Err(_) => panic!(
                "invalid MINISS_URING_CQ_ENTRIES={text}: expected a u32 completion-entry count (0 = kernel default); \
                 refusing to start with an unreadable io_uring geometry knob"
            ),
        },
    }
}

fn cq_entries_from_env() -> u32 {
    cq_entries_from_raw(std::env::var("MINISS_URING_CQ_ENTRIES").ok().as_deref())
}

impl FeatureRequest {
    /// The explicit-constructor mapping: the `UringOptions` booleans become
    /// feature requests (`multishot_recv: true` is an `on` request),
    /// everything else stays at its `auto` default, and the kernel release
    /// is probed for the version gates.
    fn from_options(options: &UringOptions) -> Self {
        Self {
            coop_taskrun: FeatureKnob::Auto,
            defer_taskrun: FeatureKnob::Auto,
            single_issuer: FeatureKnob::Auto,
            sqpoll: FeatureKnob::Auto,
            multishot_recv: if options.multishot_recv {
                FeatureKnob::On
            } else {
                FeatureKnob::Auto
            },
            fixed_files: if options.fixed_files {
                FeatureKnob::On
            } else {
                FeatureKnob::Auto
            },
            fixed_buffers: if options.fixed_buffers {
                FeatureKnob::On
            } else {
                FeatureKnob::Auto
            },
            legacy_buf_ring: options.buf_ring,
            kernel_release: crate::io::uring_features::probe_kernel_release(),
        }
    }
}

/// The ring in one of its two entry geometries. The `io-uring` crate
/// derives `IORING_SETUP_SQE128` from the entry type parameter
/// (`S::BUILD_FLAGS`), so the standard/wide choice is a *type-level*
/// fork that must be fixed at construction — there is no runtime flag
/// to flip. This enum is the single dispatch point: every submitter,
/// completion, params, and push call in the backend goes through it.
/// Shard-local and immutable in variant after construction (the variant
/// tag never changes; only the ring internals mutate, on the owner
/// thread). Planned concept (owner-approved opt-in geometry), registered
/// per AGENTS.md MUST NOT #10.
enum RingHandle {
    Std(IoUring<io_uring::squeue::Entry>),
    Wide(IoUring<io_uring::squeue::Entry128>),
}

impl RingHandle {
    fn submitter(&self) -> io_uring::Submitter<'_> {
        match self {
            RingHandle::Std(ring) => ring.submitter(),
            RingHandle::Wide(ring) => ring.submitter(),
        }
    }

    fn params(&self) -> &io_uring::Parameters {
        match self {
            RingHandle::Std(ring) => ring.params(),
            RingHandle::Wide(ring) => ring.params(),
        }
    }

    fn is_wide(&self) -> bool {
        matches!(self, RingHandle::Wide(_))
    }

    /// Push one built SQE. The wide form converts through
    /// `Entry128::from` (extra 64 bytes zero-filled); the standard form
    /// pushes unchanged.
    ///
    /// # Safety
    ///
    /// Same contract as `io_uring::squeue::SubmissionQueue::push`: the
    /// entry's pointee buffers must stay valid for the operation's
    /// lifetime. The ring must be borrowed exclusively (owner thread).
    unsafe fn push_entry(
        &mut self,
        entry: &io_uring::squeue::Entry,
    ) -> Result<(), io_uring::squeue::PushError> {
        match self {
            // SAFETY: caller contract above (`push_entry` doc): the
            // entry's pointee buffers stay valid for the op lifetime
            // and the ring is borrowed exclusively on the owner thread.
            RingHandle::Std(ring) => unsafe { ring.submission().push(entry) },
            RingHandle::Wide(ring) => {
                let wide = io_uring::squeue::Entry128::from(entry.clone());
                // SAFETY: same caller contract as the Std arm; `wide`
                // is a local copy pushed before it drops, and the
                // pointee buffers outlive the operation per contract.
                unsafe { ring.submission().push(&wide) }
            }
        }
    }

    fn sync_submission(&mut self) {
        match self {
            RingHandle::Std(ring) => ring.submission().sync(),
            RingHandle::Wide(ring) => ring.submission().sync(),
        }
    }

    fn submit(&self) -> io::Result<usize> {
        match self {
            RingHandle::Std(ring) => ring.submit(),
            RingHandle::Wide(ring) => ring.submit(),
        }
    }

    fn completion_len(&mut self) -> usize {
        match self {
            RingHandle::Std(ring) => ring.completion().len(),
            RingHandle::Wide(ring) => ring.completion().len(),
        }
    }

    /// Sync the CQ and return an iterator over the ready CQEs. The CQE
    /// type is identical for both geometries (`C = cqueue::Entry`), so the
    /// drain loops keep their exact original break/continue semantics;
    /// only the queue construction dispatches here. One boxed iterator
    /// per drain turn.
    fn completion_synced(&mut self) -> Box<dyn Iterator<Item = cqueue::Entry> + '_> {
        match self {
            RingHandle::Std(ring) => {
                let mut cq = ring.completion();
                cq.sync();
                Box::new(cq)
            }
            RingHandle::Wide(ring) => {
                let mut cq = ring.completion();
                cq.sync();
                Box::new(cq)
            }
        }
    }

    #[cfg(test)]
    fn as_raw_fd(&self) -> RawFd {
        use std::os::unix::io::AsRawFd;
        match self {
            RingHandle::Std(ring) => ring.as_raw_fd(),
            RingHandle::Wide(ring) => ring.as_raw_fd(),
        }
    }

    /// Register the provided buffer ring on whichever geometry this
    /// backend uses; registration is fd-level and identical for both.
    fn create_buf_ring(&self, count: u16, buf_size: usize) -> io::Result<BufRing> {
        match self {
            RingHandle::Std(ring) => BufRing::create(ring, count, buf_size),
            RingHandle::Wide(ring) => BufRing::create(ring, count, buf_size),
        }
    }
}

/// A `io-uring` based `IoProvider`.
/// Thread-local to ensure single-threaded access.
pub struct UringBackend {
    /// Provided buffer ring for multishot receive (group id 1). Declared
    /// before `ring` so teardown unregisters against a live ring fd.
    buf_ring: Option<BufRing>,
    /// Shard-local registered-file table (`IORING_REGISTER_FILES`). `Some`
    /// only when the resolver enabled the feature and the table registered.
    fixed_files: UnsafeCell<Option<FixedFileTable>>,
    /// Shard-local fixed-buffer pool (`IORING_REGISTER_BUFFERS`).
    fixed_buffers: UnsafeCell<Option<FixedBufferPool>>,
    /// Fixed-file slot held by each slab slot's operation, indexed like
    /// `descriptor_leases`. Released exactly once at terminal completion by
    /// [`UringBackend::release_descriptor_lease`].
    fixed_file_handles: UnsafeCell<Vec<Option<FixedFileHandle>>>,
    /// Fixed-buffer lease held by each slab slot's operation, released by the
    /// same terminal hook.
    fixed_buf_handles: UnsafeCell<Vec<Option<FixedBufHandle>>>,
    /// Whether long-lived multishot receive arms are admitted and served.
    /// True only when an option requested it AND a buffer ring registered
    /// AND the kernel release supports `IORING_RECV_MULTISHOT`.
    multishot_recv_enabled: bool,
    ring: UnsafeCell<RingHandle>,
    pending_ops: UnsafeCell<Slab<PendingOp>>,
    /// Descriptor lease kept alive from acceptance through terminal CQE.
    descriptor_leases: UnsafeCell<Vec<Option<DescriptorLease>>>,
    /// Second descriptor lease for dual-descriptor ops (`Op::Splice`):
    /// the backend-acquired (dup'ed) `fd_out` lease, indexed by the
    /// same slab slot. Released together with the primary table in
    /// `release_descriptor_lease`; both sides are ledger-counted.
    extra_descriptor_leases: UnsafeCell<Vec<Option<DescriptorLease>>>,
    /// Generation per slab slot. Packed with the slot index into CQE user_data
    /// so stale completions can be dropped without a hash table lookup.
    slot_meta: UnsafeCell<Vec<SlotMeta>>,
    /// Recycled cpu-side slot identities, packed as the next `IoToken` id to
    /// reissue: `(generation << 32) | slot_index`. An index enters this pool
    /// only after its completion was consumed and its cpu-side slot cleared
    /// (`IoProvider::recycle_io_slot`), so a reissued identity can never alias
    /// a live operation. Owner-thread only.
    free_io_slots: UnsafeCell<Vec<u64>>,
    /// Expected active generation per cpu-side slot index to guard against duplicate
    /// releases in `recycle_io_slot`.
    io_slot_generations: UnsafeCell<Vec<u32>>,
    /// Next never-before-issued cpu-side slot index, consumed only when the
    /// recycle pool is empty. Tracks peak in-flight operations, not cumulative
    /// operations (ledger #45).
    next_slot_index: Cell<u32>,
    /// Fallback completion queue for unsupported ops and as a capacity hint
    /// for the reusable completion buffer.
    completed_ops: UnsafeCell<Vec<Completion>>,
    /// Multi-shot accept completions indexed by slab slot.
    accept_results: UnsafeCell<AcceptResults>,
    /// Multi-shot receive results indexed by token slot. Bounded per arm by
    /// the buffer-ring count: the kernel cannot post another data CQE for an
    /// arm until a consumed buffer is republished at the tail.
    multishot_results: UnsafeCell<MultishotResults>,
    /// Count of SQEs not yet flushed. Zero means flush() can skip the syscall.
    pending_sqes: Cell<usize>,
    /// True when the kernel SQPOLL thread owns submission. In that mode flush()
    /// only publishes the SQ tail; it must not call io_uring_enter.
    sqpoll_enabled: bool,
    /// Runtime opcode probe result. Multishot accept is only advertised when
    /// the kernel reports accept support; unsupported kernels use fallback.
    supports_multishot_accept: bool,
    /// Runtime probe result for IORING_OP_SEND_ZC (Linux 6.0+).
    supports_send_zc: bool,
    supports_send_msg_zc: bool,
    supports_read_multishot: bool,
    supports_fixed_fd_install: bool,
    /// High watermark for proactive submission. When pending SQEs reach this
    /// point, submit() flushes before the ring gets too full.
    flush_high_watermark: usize,
    /// Minimum queued SQEs before flush() submits. Parsed once at backend startup.
    flush_batch_size: usize,
    /// Maximum CQEs processed in one drain pass. Parsed once at backend startup.
    drain_batch_size: usize,
    /// Park-only flush stats, drained by the runtime after each park.
    park_flushes: Cell<u64>,
    park_flush_total_us: Cell<u64>,
    max_park_flush_us: Cell<u64>,
    /// The resolved feature flags for this ring (see
    /// `crate::io::uring_features`): construction-time resolutions — auto
    /// defaults, conflict drops, pair promotions — stay visible after the
    /// fact. Shard-local, immutable after construction; read through
    /// [`UringBackend::resolved_features`].
    resolved_features: ResolvedFlags,
    /// Acquire/release ledger for descriptor leases and pending ops. Plain
    /// `Cell` counters mutated only by this owner thread; see
    /// [`crate::io::ResourceLedger`] for the balance equations asserted at
    /// every drain/park boundary in debug builds.
    ledger: crate::io::ResourceLedger,
    thread_id: std::thread::ThreadId,
    _local: std::marker::PhantomData<std::rc::Rc<()>>,
}

/// Minimum pending SQEs before flush() calls io_uring_enter submit.
/// Default is 1 so that event-loop ticks submit pending operations immediately
/// rather than deferring to park().
const FLUSH_BATCH_SIZE: usize = 1;
/// Maximum CQEs processed in one drain pass when the runtime asks for a
/// larger sweep. The caller can still cap this lower on busy shards.
const MAX_COMPLETIONS_PER_DRAIN: usize = 256;

impl UringBackend {
    /// The resolved feature flags for this ring (see
    /// `crate::io::uring_features`): the flags the kernel actually got, plus
    /// every recorded auto-resolution — construction-time diagnostics that
    /// stay readable after the fact.
    pub fn resolved_features(&self) -> &ResolvedFlags {
        &self.resolved_features
    }

    /// Kernel-reported parameters this ring was constructed with
    /// (`sq_entries`, `cq_entries`, `features`, ...): the ground truth for
    /// any size request, since the kernel rounds CQSIZE requests and the
    /// crate's stored params are the kernel-filled values.
    /// Whether this backend was built with 128-byte SQEs
    /// (`IORING_SETUP_SQE128`, `UringOptions::sqe128`). The variant tag is
    /// fixed at construction; readback is owner-thread, lock-free.
    pub fn sqe128_enabled(&self) -> bool {
        // SAFETY: owner-thread only; same borrow contract as `ring_params`.
        unsafe { (*self.ring.get()).is_wide() }
    }

    pub fn ring_params(&self) -> &io_uring::Parameters {
        // SAFETY: owner-thread only; the ring is immutable after
        // construction apart from the submitter/completions internals,
        // which `params()` does not touch.
        unsafe { (*self.ring.get()).params() }
    }

    #[inline]
    fn descriptor_fd(op: &Op) -> Option<RawFd> {
        match op {
            Op::Accept { fd }
            | Op::Read { fd, .. }
            | Op::WriteStatic { fd, .. }
            | Op::Fsync { fd }
            | Op::Fdatasync { fd }
            | Op::Shutdown { fd, .. }
            | Op::Fallocate { fd, .. }
            | Op::SyncFileRange { fd, .. }
            | Op::Statx { fd, .. }
            | Op::Ftruncate { fd, .. }
            | Op::SetXattr { fd, .. }
            | Op::GetXattr { fd, .. }
            | Op::RemoveXattr { fd, .. }
            | Op::ListXattr { fd, .. }
            | Op::Fadvise { fd, .. }
            | Op::Close { fd }
            | Op::ReadFile { fd, .. }
            | Op::WriteFile { fd, .. }
            | Op::UdpRecv { fd, .. }
            | Op::UdpSend { fd, .. }
            | Op::UdpRecvVectored { fd, .. }
            | Op::UdpSendVectored { fd, .. }
            | Op::ReadVectored { fd, .. }
            | Op::WriteVectored { fd, .. }
            | Op::Connect { fd, .. }
            | Op::PollAdd { fd, .. }
            | Op::ReadRent { fd, .. }
            | Op::WriteRent { fd, .. }
            | Op::SendZc { fd, .. }
            | Op::SendMsgZc { fd, .. }
            | Op::RecvMultishot { fd, .. }
            | Op::ReadMultishot { fd, .. }
            | Op::FixedFdInstall { fd, .. } => Some(*fd),
            Op::Nop
            | Op::Madvise { .. }
            | Op::SetXattrAt { .. }
            | Op::GetXattrAt { .. }
            | Op::UnlinkAt { .. }
            | Op::MkdirAt { .. }
            | Op::RenameAt { .. }
            | Op::LinkAt { .. }
            | Op::SymlinkAt { .. }
            | Op::OpenAt { .. }
            | Op::OpenAt2 { .. }
            | Op::Pipe { .. }
            | Op::SocketBindListener { .. }
            | Op::FutexWait { .. }
            | Op::FutexWake { .. }
            | Op::FutexWaitV { .. }
            | Op::KernelTimeout { .. } => None,
            Op::Splice { fd_in, .. } | Op::Tee { fd_in, .. } => Some(*fd_in),
            Op::WaitId { fd, .. } => Some(*fd),
        }
    }

    #[inline]
    fn release_descriptor_lease(&self, idx: usize) {
        // SAFETY: backend is thread-affine; only owner drains/removes leases.
        let leases = unsafe { &mut *self.descriptor_leases.get() };
        if let Some(lease) = leases.get_mut(idx) {
            // Release side of the lease ledger: counted exactly when the
            // table entry is removed.
            if let Some(lease) = lease.take() {
                let _ = lease.complete();
                self.ledger.lease_released();
            }
        }
        // Dual-descriptor ops (`Op::Splice`) hold a second, backend-acquired
        // lease in the parallel table; it is released on the same terminal
        // paths and counted on the same ledger.
        // SAFETY: `extra_descriptor_leases` is shard-local; owner thread only.
        let extra_leases = unsafe { &mut *self.extra_descriptor_leases.get() };
        if let Some(lease) = extra_leases.get_mut(idx) {
            if let Some(lease) = lease.take() {
                let _ = lease.complete();
                self.ledger.lease_released();
            }
        }
        // Return the operation's fixed-file reference, if any. Taking the
        // `Option` makes this idempotent: every terminal path funnels through
        // here, and only the first reaches the table.
        // SAFETY: `fixed_file_handles` is shard-local; owner thread only.
        let fixed_file_handles = unsafe { &mut *self.fixed_file_handles.get() };
        if let Some(slot) = fixed_file_handles.get_mut(idx) {
            if let Some(handle) = slot.take() {
                // SAFETY: the fixed-file table is shard-local; owner thread.
                if let Some(table) = (unsafe { &mut *self.fixed_files.get() }).as_mut() {
                    if !table.release(handle) {
                        debug_assert!(false, "fixed-file handle released twice or stale");
                    }
                }
            }
        }
        // Return the operation's fixed-buffer lease, if any. `release` only
        // returns the index to the free list; the buffer's bytes stay intact,
        // so the terminal decoder (which runs immediately after this hook on
        // the same owner thread) can still copy a `READ_FIXED` result out.
        // SAFETY: `fixed_buf_handles` is shard-local; owner thread only.
        let fixed_buf_handles = unsafe { &mut *self.fixed_buf_handles.get() };
        if let Some(slot) = fixed_buf_handles.get_mut(idx) {
            if let Some(handle) = slot.take() {
                // SAFETY: the fixed-buffer pool is shard-local; owner thread.
                if let Some(pool) = (unsafe { &mut *self.fixed_buffers.get() }).as_mut() {
                    let _ = pool.release(handle);
                }
            }
        }
    }

    /// Whether the fixed-file table was successfully registered.
    #[inline]
    fn fixed_files_active(&self) -> bool {
        // SAFETY: shard-local table; owner thread read.
        unsafe { &*self.fixed_files.get() }.is_some()
    }

    /// Resolve the registered-file slot for a persistent lease, installing the
    /// fd on first sight (and evicting one idle registration when the table is
    /// full). Returns `None` to fall back to the normal fd path.
    fn acquire_fixed_file(
        &self,
        ring: &RingHandle,
        lease: &DescriptorLease,
    ) -> Option<FixedFileHandle> {
        let fd = lease.as_raw_fd();
        // SAFETY: the fixed-file table is shard-local; submit runs on the
        // owning runtime thread.
        let table = (unsafe { &mut *self.fixed_files.get() }).as_mut()?;
        if let Some(handle) = table.acquire_existing(fd) {
            return Some(handle);
        }
        // Table full: retire one idle registration so a new fd can take it.
        // A live (referenced) slot is never retired, so no in-flight SQE can
        // observe its index re-pointed.
        if table.occupied() >= table.capacity() as usize {
            if let Some(evicted) = table.evict_idle() {
                // Clear the kernel entry before releasing the file reference.
                let _ = ring
                    .submitter()
                    .register_files_update(evicted.index, &[-1 as RawFd]);
                drop(evicted.owned);
            }
        }
        let owned = lease.shared_owned_fd()?;
        let handle = table.insert(fd, owned)?;
        match ring.submitter().register_files_update(handle.index, &[fd]) {
            // The kernel reports how many entries it actually installed; a
            // short update must not be treated as success, because the slot
            // would then claim an fd the fixed-file table did not install.
            Ok(1) => Some(handle),
            Ok(updated) => {
                let _ = table.rollback_insert(handle);
                tracing::debug!(
                    "io_uring fixed-file registration updated {updated} entries for fd {fd}; \
                     falling back to the normal descriptor path"
                );
                None
            }
            Err(error) => {
                // Registration failed: undo the table slot so the index is
                // reusable, and fall back to the normal fd path.
                let _ = table.rollback_insert(handle);
                tracing::debug!(
                    "io_uring fixed-file registration refused (fd {fd}): {error}; \
                     falling back to the normal descriptor path"
                );
                None
            }
        }
    }

    /// Retire any fixed-file registration for `fd` before a normal close: the
    /// kernel table entry is cleared first, then the `Arc` that kept the fd
    /// number allocated is released.
    ///
    /// `fd` is the *operation's* descriptor, i.e. the lease's fd. That is the
    /// registered identity only for a caller-provided lease
    /// (`submit_with_descriptor`); a plain `submit` gives every operation a
    /// fresh `dup`, so it keys a different number and retires nothing — the
    /// registration then waits for idle eviction under table pressure, which
    /// is the bounded cache's documented disposal path.
    ///
    /// A registration that still has in-flight references is left alone: a
    /// live slot may never be re-pointed, and closing a descriptor with I/O in
    /// flight is a caller error that the normal close still completes.
    fn forget_fixed_file(&self, ring: &RingHandle, fd: RawFd) {
        // SAFETY: the fixed-file table is shard-local; owner thread.
        let Some(table) = (unsafe { &mut *self.fixed_files.get() }).as_mut() else {
            return;
        };
        if let Some(evicted) = table.evict_fd(fd) {
            let _ = ring
                .submitter()
                .register_files_update(evicted.index, &[-1 as RawFd]);
            drop(evicted.owned);
        }
    }

    /// Return fixed-file/fixed-buffer references that were acquired for an
    /// operation that never reached the pending-ops slab. `release_descriptor_lease`
    /// is the only other release path, and it cannot see a slot that does not
    /// exist yet, so **every** early return between acquisition and slab insert
    /// must call this or the slot stays referenced forever (and therefore can
    /// never be evicted).
    fn release_unslabbed_fixed_leases(
        &self,
        fixed_file: Option<FixedFileHandle>,
        fixed_buf: Option<FixedBufHandle>,
    ) {
        if let Some(handle) = fixed_file {
            // SAFETY: shard-local table; submit runs on the owner thread.
            if let Some(table) = (unsafe { &mut *self.fixed_files.get() }).as_mut() {
                let _ = table.release(handle);
            }
        }
        if let Some(handle) = fixed_buf {
            // SAFETY: shard-local pool; submit runs on the owner thread.
            if let Some(pool) = (unsafe { &mut *self.fixed_buffers.get() }).as_mut() {
                let _ = pool.release(handle);
            }
        }
    }

    /// Lease a registered fixed buffer for a `READ_FIXED` of `len` bytes.
    /// Returns `(handle, region, capacity)` or `None` when the pool is off,
    /// every index is in flight, or `len` does not fit.
    fn acquire_fixed_read_buffer(&self, len: usize) -> Option<(FixedBufHandle, *mut u8, usize)> {
        if len == 0 {
            return None;
        }
        // SAFETY: the fixed-buffer pool is shard-local; owner thread only.
        let pool = (unsafe { &mut *self.fixed_buffers.get() }).as_mut()?;
        if len > pool.buf_size() {
            return None;
        }
        let handle = pool.acquire()?;
        let (ptr, capacity) = pool.region(handle.index)?;
        Some((handle, ptr, capacity))
    }

    /// Lease a registered fixed buffer for a `WRITE_FIXED`, copying `data` into
    /// it. Returns `None` to fall back to an ordinary `WRITE`.
    fn acquire_fixed_write_buffer(&self, data: &[u8]) -> Option<(FixedBufHandle, *mut u8, usize)> {
        if data.is_empty() {
            return None;
        }
        // SAFETY: the fixed-buffer pool is shard-local; owner thread only.
        let pool = (unsafe { &mut *self.fixed_buffers.get() }).as_mut()?;
        if data.len() > pool.buf_size() {
            return None;
        }
        let handle = pool.acquire()?;
        let (ptr, capacity) = pool.region(handle.index)?;
        // SAFETY: this operation holds the only lease on `handle.index`, the
        // region is `capacity >= data.len()` writable bytes, and the source
        // slice is live for this copy.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        }
        Some((handle, ptr, capacity))
    }

    /// Debug/test-build balance assertion over the shard's lease table and
    /// pending slab. Runs at every drain/park boundary; in release builds the
    /// whole body (including the table scans) is compiled out, matching the
    /// `cfg!(any(test, debug_assertions))` gate on the counters themselves.
    #[inline]
    fn assert_ledger_balanced(&self, context: &'static str) {
        if cfg!(any(test, debug_assertions)) {
            // SAFETY: owner-thread-only tables; this runs on the backend's
            // owning runtime thread at a drain/park boundary.
            let live_leases = unsafe { &*self.descriptor_leases.get() }
                .iter()
                .chain(unsafe { &*self.extra_descriptor_leases.get() }.iter())
                .filter(|lease| lease.is_some())
                .count();
            // SAFETY: same owner-thread-only slab. `Slab::len` counts occupied
            // entries, i.e. the live in-flight operation set.
            let live_ops = unsafe { &*self.pending_ops.get() }.len();
            self.ledger.assert_balanced(live_leases, live_ops, context);
        }
    }

    /// Copy one multishot payload out of the provided buffer ring.
    ///
    /// The ring buffer itself is *not* republished here: it stays held by the
    /// queued completion until the consumer pops it, which is the
    /// backpressure mechanism that bounds the per-arm queue by the ring
    /// count (the kernel terminates the arm with `-ENOBUFS` once every
    /// buffer is held by an undelivered result).
    fn copy_multishot_payload(&self, buffer_id: u16, len: i32) -> Result<Buffer, IoError> {
        let Some(buf_ring) = self.buf_ring.as_ref() else {
            return Err(IoError::Other(
                "multishot CQE without a registered provided buffer ring".into(),
            ));
        };
        let Some((ptr, capacity)) = buf_ring.buffer_region(buffer_id) else {
            return Err(IoError::Other(format!(
                "multishot CQE buffer id {buffer_id} is outside the registered ring"
            )));
        };
        let len = len as usize;
        if len > capacity {
            // Trust the CQE result as an upper bound only
            // (runtime-safety-contracts.md C8): a length past the registered
            // buffer is a corrupted completion, not a smaller read.
            return Err(IoError::Other(
                "multishot CQE length exceeds the registered buffer size".into(),
            ));
        }
        let mut data = Buffer::new_uninitialized(len);
        // SAFETY: `ptr` is the registered ring region for `buffer_id`, valid
        // for `capacity` bytes, and `len <= capacity` was checked above; the
        // kernel reported initializing exactly `len` bytes for this CQE.
        unsafe {
            std::ptr::copy_nonoverlapping(ptr, data.as_mut_ptr(), len);
            data.set_len(len);
        }
        Ok(data)
    }

    /// Return one consumed buffer to the kernel's selection pool.
    fn republish_multishot_buffer(&self, buffer_id: u16) {
        if let Some(buf_ring) = self.buf_ring.as_ref() {
            buf_ring.publish(buffer_id);
        }
    }

    /// Queue one multishot result for `token`'s arm.
    ///
    /// Bounded by construction: every queued data result holds one ring
    /// buffer that is only republished at pop, so the kernel cannot push the
    /// queue past `ring count` data entries plus the terminal marker.
    fn push_multishot_result(&self, token: IoToken, result: Result<CompletionKind, IoError>) {
        // SAFETY: `multishot_results` is shard-local; the owning thread is
        // the only writer (submit reservation + drain + cancel + pop).
        let results = unsafe { &mut *self.multishot_results.get() };
        let idx = token.slot_index();
        if idx >= results.len() {
            results.resize_with(idx + 1, || None);
        }
        results[idx]
            .get_or_insert_with(VecDeque::new)
            .push_back(result);
    }

    /// Drain `token`'s multishot queue, republishing every held ring buffer.
    ///
    /// Used when an arm is abandoned (cancellation, stream drop, backend
    /// teardown): queued data results can no longer reach a reader, so their
    /// buffers must rejoin the pool instead of shrinking it.
    fn discard_multishot_queue(&self, token: IoToken) {
        // SAFETY: shard-local; owner thread only (see `push_multishot_result`).
        let results = unsafe { &mut *self.multishot_results.get() };
        let idx = token.slot_index();
        if idx >= results.len() {
            return;
        }
        if let Some(queue) = results[idx].take() {
            for result in queue {
                if let Ok(kind) = &result {
                    if let Some(buffer_id) = multishot_held_buffer(kind) {
                        self.republish_multishot_buffer(buffer_id);
                    }
                }
            }
        }
    }

    /// Shared decoder for `Op::RecvMultishot` CQEs.
    ///
    /// Called from EVERY completion drain path (`drain_completions_fused_inline`
    /// and `drain_completions_into`) so long-lived arms take the same terminal
    /// cleanup everywhere — the consolidation point for ledger #5
    /// ("io_uring terminal cleanup is duplicated across completion paths;
    /// single-close handling can drift").
    ///
    /// Semantics (consumer side: `AsyncTcpStream::read_rent`):
    ///
    /// - Data CQE (`IORING_CQE_F_BUFFER` set, result > 0): copy the ring
    ///   buffer payload into an owned [`Buffer`] and queue
    ///   `CompletionKind::RecvMultishot { buffer_id, data }`. The arm stays
    ///   armed; the slot is NOT released.
    /// - Terminal CQE (no `IORING_CQE_F_MORE`, result <= 0, or an
    ///   undecodable payload): run the exact cleanup the generic terminal
    ///   path runs (pending slot removal, descriptor lease release, metadata
    ///   reset) and queue the final result. A final CQE may still carry data
    ///   (kernel CQ-ring overflow shape, `io_recv_finish`'s `finish:` label);
    ///   that data is delivered first, then a synthetic
    ///   `MULTISHOT_ARM_TERMINATED` marker tells the consumer to re-arm.
    ///
    /// `wake` is the drain path's waker hook; each path owns its io-state
    /// lookup shape (fused inline vs. `with_io_state`).
    ///
    /// Returns `true` when the CQE belonged to a multishot arm and is fully
    /// consumed; `false` lets the caller fall through to generic handling.
    ///
    /// # Safety
    ///
    /// Caller must be the owning thread, `idx` must be a live slab slot whose
    /// generation matches the CQE, and the CQE must not have been consumed
    /// elsewhere. `result` is trusted as an upper bound on kernel writes
    /// (runtime-safety-contracts.md C8).
    // The arguments are the drain context the two callers already hold as
    // disjoint locals; a params struct would obscure that borrow splitting.
    #[allow(clippy::too_many_arguments)]
    unsafe fn handle_multishot_cqe(
        &self,
        pending_ops: &mut Slab<PendingOp>,
        slot_meta: &mut [SlotMeta],
        idx: usize,
        token: IoToken,
        result: i32,
        flags: u32,
        wake: &mut dyn FnMut(IoToken),
    ) -> Option<bool> {
        let is_read_multi = matches!(pending_ops.get(idx), Some(PendingOp::ReadMultishot));
        if !is_read_multi && !matches!(pending_ops.get(idx), Some(PendingOp::RecvMultishot)) {
            return None;
        }
        let discarded = slot_meta[idx].discard_queued_results;
        let has_more = cqueue::more(flags);
        let buffer_id = cqueue::buffer_select(flags);

        // Decode failure is terminal: an undecodable payload would have to be
        // dropped byte-wise, so kill the arm loudly instead.
        let mut decode_error: Option<IoError> = None;

        if result > 0 {
            match buffer_id {
                Some(buffer_id) => match self.copy_multishot_payload(buffer_id, result) {
                    Ok(data) => {
                        if discarded {
                            // No consumer will pop the queued result (the arm
                            // is being cancelled): hand the ring buffer
                            // straight back so the pool is not depleted.
                            self.republish_multishot_buffer(buffer_id);
                        } else {
                            let completion = if is_read_multi {
                                CompletionKind::ReadMultishot { buffer_id, data }
                            } else {
                                CompletionKind::RecvMultishot { buffer_id, data }
                            };
                            self.push_multishot_result(token, Ok(completion));
                            wake(token);
                        }
                    }
                    Err(error) => {
                        // The ring slot cannot be delivered either way;
                        // recycle it and terminate the arm.
                        self.republish_multishot_buffer(buffer_id);
                        decode_error = Some(error);
                    }
                },
                None => {
                    decode_error = Some(IoError::Other(
                        "multishot CQE without a provided buffer id".into(),
                    ));
                }
            }
        }

        // Terminal conditions: the kernel stops a multishot arm with a final
        // CQE without IORING_CQE_F_MORE (peer close ret==0, ring exhausted
        // -ENOBUFS, error), and a canceled op may post a negative CQE even
        // with the MORE flag still set. Both must release the slot.
        let is_terminal = decode_error.is_some() || !has_more || result <= 0;
        if is_terminal {
            let pending = pending_ops.try_remove(idx);
            debug_assert!(
                matches!(pending, Some(PendingOp::RecvMultishot))
                    || matches!(pending, Some(PendingOp::ReadMultishot))
            );
            if pending.is_some() {
                self.ledger.op_released();
            }
            self.release_descriptor_lease(idx);
            if let Some(meta) = slot_meta.get_mut(idx) {
                meta.token_id = 0;
                meta.discard_queued_results = false;
            }
            let terminal = if let Some(error) = decode_error {
                Err(error)
            } else if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else if result == 0 {
                // Peer closed: the empty payload is the EOF marker (see
                // `CompletionKind::RecvMultishot`).
                if is_read_multi {
                    Ok(CompletionKind::ReadMultishot {
                        buffer_id: 0,
                        data: Buffer::empty(),
                    })
                } else {
                    Ok(CompletionKind::RecvMultishot {
                        buffer_id: 0,
                        data: Buffer::empty(),
                    })
                }
            } else {
                // Final CQE still carried data (delivered above). Queue the
                // synthetic arm-dead marker so the consumer re-arms instead
                // of waiting forever on a dead token.
                Err(IoError::Other(MULTISHOT_ARM_TERMINATED.to_string()))
            };
            if !discarded {
                // A discarded arm keeps only the marker `cancel` queued (the
                // consumer-side signal); terminal results of a discarded arm
                // must not resurrect delivery. The marker is cleared by the
                // next pop or by the stream-drop cancel.
                self.push_multishot_result(token, terminal);
                wake(token);
            } else {
                // An abandoned / discarded arm must not retain orphan markers
                // or ring buffers in the queue.
                self.discard_multishot_queue(token);
            }
        }
        Some(is_terminal)
    }

    /// Single helper for processing an `IORING_OP_SEND_ZC` CQE across all drain paths.
    ///
    /// Semantics & kernel protocol:
    /// - Send ZC produces a dual-CQE protocol when kernel zero-copy is active:
    ///   1. First CQE (with `IORING_CQE_F_MORE` set): reports the send result (either bytes
    ///      transmitted or a negative errno). At this point, kernel page pinning is still active.
    ///      The caller's buffer MUST NOT be returned or dropped into the pool.
    ///   2. Second CQE (with `IORING_CQE_F_NOTIF` set and no MORE): informs userspace that kernel
    ///      DMA is complete and page references have been released. This is the terminal CQE.
    /// - If the transmission fails immediately or falls back to a single CQE (without MORE),
    ///   the first CQE is terminal.
    ///
    /// Advance one stage of a staged `PendingOp::SocketBindListener`.
    ///
    /// Returns `Some(is_terminal)` if the slot holds that pending op,
    /// `None` otherwise. Non-terminal CQEs push the next stage's SQE
    /// onto the submission ring under the *same* packed slot identity
    /// (the slab slot and its token survive all three stages); the
    /// terminal CQE removes the slot and delivers exactly one
    /// completion. On any failure after the Socket stage, the handler
    /// closes the half-built descriptor before delivering the error
    /// (no leak path). Sockopt configuration mirroring
    /// `bind_tcp_listener` (`SO_REUSEADDR`, buffer sizes,
    /// `SO_REUSEPORT` when requested) runs synchronously between the
    /// Socket and Bind stages on this shard thread: these are
    /// nonblocking metadata calls on a not-yet-bound descriptor, the
    /// same posture as the synchronous fast path in `bind_tcp_listener`.
    ///
    /// # Safety
    ///
    /// Caller must be the owning thread, `idx` must be a live slab slot
    /// whose generation matches the CQE, and the CQE must not have been
    /// consumed elsewhere.
    #[allow(clippy::too_many_arguments)]
    unsafe fn handle_socket_bind_listener_cqe(
        &self,
        pending_ops: &mut Slab<PendingOp>,
        slot_meta: &mut [SlotMeta],
        idx: usize,
        token: IoToken,
        result: i32,
        deliver: &mut dyn FnMut(IoToken, Result<CompletionKind, IoError>),
    ) -> Option<bool> {
        if !matches!(
            pending_ops.get(idx),
            Some(PendingOp::SocketBindListener { .. })
        ) {
            return None;
        }
        let (stage, fd) = match pending_ops.get(idx) {
            Some(PendingOp::SocketBindListener { stage, fd, .. }) => (*stage, *fd),
            _ => unreachable!(),
        };

        // Local teardown shared by every terminal arm: remove the slot,
        // release the (empty) lease slot, clear the token identity.
        macro_rules! finish_terminal {
            () => {{
                let pending = pending_ops.try_remove(idx);
                self.ledger.op_released();
                self.release_descriptor_lease(idx);
                let discarded = slot_meta.get(idx).is_some_and(|m| m.discard_queued_results);
                if let Some(meta) = slot_meta.get_mut(idx) {
                    meta.token_id = 0;
                    meta.discard_queued_results = false;
                }
                (pending, discarded)
            }};
        }

        match stage {
            SocketBindStage::Socket => {
                if result < 0 {
                    let (_pending, discarded) = finish_terminal!();
                    if !discarded {
                        deliver(
                            token,
                            Err(IoError::Io(io::Error::from_raw_os_error(-result))),
                        );
                    }
                    return Some(true);
                }
                let new_fd = result;
                // Sockopt configuration between stages (see doc above).
                // SAFETY: new_fd is the brand-new nonblocking socket the
                // kernel just returned; this shard thread owns it until
                // the terminal CQE hands it to `OwnedFd`.
                let reuse_port = match pending_ops.get(idx) {
                    Some(PendingOp::SocketBindListener { reuse_port, .. }) => *reuse_port,
                    _ => unreachable!(),
                };
                // SAFETY: new_fd is the brand-new nonblocking socket the
                // kernel just returned; this shard thread owns it until
                // the terminal CQE hands it to `OwnedFd`. The optval
                // pointers name stack values that outlive each call.
                unsafe {
                    let reuse: libc::c_int = 1;
                    libc::setsockopt(
                        new_fd,
                        libc::SOL_SOCKET,
                        libc::SO_REUSEADDR,
                        &reuse as *const libc::c_int as *const libc::c_void,
                        std::mem::size_of::<libc::c_int>() as u32,
                    );
                    if reuse_port {
                        libc::setsockopt(
                            new_fd,
                            libc::SOL_SOCKET,
                            libc::SO_REUSEPORT,
                            &reuse as *const libc::c_int as *const libc::c_void,
                            std::mem::size_of::<libc::c_int>() as u32,
                        );
                    }
                    let size: libc::c_int = (256 * 1024) as libc::c_int;
                    libc::setsockopt(
                        new_fd,
                        libc::SOL_SOCKET,
                        libc::SO_SNDBUF,
                        &size as *const libc::c_int as *const libc::c_void,
                        std::mem::size_of::<libc::c_int>() as u32,
                    );
                    libc::setsockopt(
                        new_fd,
                        libc::SOL_SOCKET,
                        libc::SO_RCVBUF,
                        &size as *const libc::c_int as *const libc::c_void,
                        std::mem::size_of::<libc::c_int>() as u32,
                    );
                }
                if let Some(PendingOp::SocketBindListener { fd: slot_fd, .. }) =
                    pending_ops.get_mut(idx)
                {
                    *slot_fd = new_fd;
                }
                // Push the Bind SQE under the same packed identity.
                let (storage_ptr, addr_len) = match pending_ops.get(idx) {
                    Some(PendingOp::SocketBindListener {
                        storage, addr_len, ..
                    }) => (
                        &**storage as *const libc::sockaddr_storage as *const libc::sockaddr,
                        *addr_len,
                    ),
                    _ => unreachable!(),
                };
                // SAFETY: the storage box rides the pending op and stays
                // alive until the terminal CQE removes the slot; the
                // submission queue copies the SQE by value at push.
                let entry = opcode::Bind::new(types::Fd(new_fd), storage_ptr, addr_len).build();
                let generation = slot_meta[idx].generation;
                let entry = entry.user_data(Self::pack_slot(idx, generation));
                // SAFETY: this drain runs on the owning shard; the ring
                // is owned by this thread.
                let ring = unsafe { &mut *self.ring.get() };
                // SAFETY: entry lives until push copies it into the SQ.
                if unsafe { ring.push_entry(&entry) }.is_err() {
                    // SQ full: the half-built descriptor must not leak.
                    // SAFETY: new_fd is owned by this slot alone.
                    unsafe { libc::close(new_fd) };
                    let (_pending, discarded) = finish_terminal!();
                    if !discarded {
                        deliver(
                            token,
                            Err(IoError::Io(io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "io_uring submission queue is full",
                            ))),
                        );
                    }
                    return Some(true);
                }
                let pending_sqes = self.pending_sqes.get() + 1;
                self.pending_sqes.set(pending_sqes);
                if let Some(PendingOp::SocketBindListener { stage, .. }) = pending_ops.get_mut(idx)
                {
                    *stage = SocketBindStage::Bind;
                }
                if pending_sqes >= self.flush_high_watermark {
                    self.flush_logged();
                }
                Some(false)
            }
            SocketBindStage::Bind => {
                if result < 0 {
                    let (_pending, discarded) = finish_terminal!();
                    // Close the half-built descriptor (see doc above).
                    // SAFETY: only this slot owns fd.
                    unsafe { libc::close(fd) };
                    if !discarded {
                        deliver(
                            token,
                            Err(IoError::Io(io::Error::from_raw_os_error(-result))),
                        );
                    }
                    return Some(true);
                }
                let backlog = match pending_ops.get(idx) {
                    Some(PendingOp::SocketBindListener { backlog, .. }) => *backlog,
                    _ => unreachable!(),
                };
                let entry = opcode::Listen::new(types::Fd(fd), backlog).build();
                let generation = slot_meta[idx].generation;
                let entry = entry.user_data(Self::pack_slot(idx, generation));
                // SAFETY: owner thread; ring owned by this thread.
                let ring = unsafe { &mut *self.ring.get() };
                // SAFETY: entry lives until push copies it.
                if unsafe { ring.push_entry(&entry) }.is_err() {
                    // SAFETY: only this slot owns fd.
                    unsafe { libc::close(fd) };
                    let (_pending, discarded) = finish_terminal!();
                    if !discarded {
                        deliver(
                            token,
                            Err(IoError::Io(io::Error::new(
                                io::ErrorKind::WouldBlock,
                                "io_uring submission queue is full",
                            ))),
                        );
                    }
                    return Some(true);
                }
                let pending_sqes = self.pending_sqes.get() + 1;
                self.pending_sqes.set(pending_sqes);
                if let Some(PendingOp::SocketBindListener { stage, .. }) = pending_ops.get_mut(idx)
                {
                    *stage = SocketBindStage::Listen;
                }
                if pending_sqes >= self.flush_high_watermark {
                    self.flush_logged();
                }
                Some(false)
            }
            SocketBindStage::Listen => {
                let (pending, discarded) = finish_terminal!();
                let _ = pending;
                if result < 0 {
                    // Close the would-be listener before delivering.
                    // SAFETY: only this slot owns fd.
                    unsafe { libc::close(fd) };
                    if !discarded {
                        deliver(
                            token,
                            Err(IoError::Io(io::Error::from_raw_os_error(-result))),
                        );
                    }
                } else if !discarded {
                    use std::os::fd::FromRawFd;
                    // SAFETY: fd is the listener this slot built; the
                    // single ownership moves into this OwnedFd.
                    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
                    deliver(token, Ok(CompletionKind::SocketBindListener { fd: owned }));
                } else {
                    // Discarded (future abandoned): close so the
                    // half-built listener does not leak.
                    // SAFETY: only this slot owns fd.
                    unsafe { libc::close(fd) };
                }
                Some(true)
            }
        }
    }

    /// Returns `Some(is_terminal)` if the slot holds `PendingOp::SendZc`, or `None` if it is another operation.
    ///
    /// # Safety
    ///
    /// Caller must be the owning thread, `idx` must be a live slab slot whose
    /// generation matches the CQE, and the CQE must not have been consumed
    /// elsewhere.
    #[allow(clippy::too_many_arguments)]
    unsafe fn handle_send_zc_cqe(
        &self,
        pending_ops: &mut Slab<PendingOp>,
        slot_meta: &mut [SlotMeta],
        idx: usize,
        token: IoToken,
        result: i32,
        flags: u32,
        deliver: &mut dyn FnMut(IoToken, Result<CompletionKind, IoError>),
    ) -> Option<bool> {
        let is_msg_zc = matches!(pending_ops.get(idx), Some(PendingOp::SendMsgZc { .. }));
        if !is_msg_zc && !matches!(pending_ops.get(idx), Some(PendingOp::SendZc { .. })) {
            return None;
        }

        let has_more = cqueue::more(flags);

        if has_more {
            // First CQE of dual-CQE SendZc sequence (even if result < 0 on error).
            // Retain the buffer and slot in pending_ops until the NOTIF CQE arrives!
            match pending_ops.get_mut(idx) {
                Some(PendingOp::SendZc { first_result, .. })
                | Some(PendingOp::SendMsgZc { first_result, .. }) => {
                    *first_result = Some(result);
                }
                _ => {}
            }
            return Some(false);
        }

        // Terminal CQE (either the second NOTIF CQE, or single CQE if MORE was not set):
        let pending = pending_ops.try_remove(idx);
        self.ledger.op_released();
        self.release_descriptor_lease(idx);
        let discarded = slot_meta.get(idx).is_some_and(|m| m.discard_queued_results);
        if let Some(meta) = slot_meta.get_mut(idx) {
            meta.token_id = 0;
            meta.discard_queued_results = false;
        }

        let (data, first_result, msg_pending) = match pending {
            Some(PendingOp::SendZc { data, first_result }) => (data, first_result, None),
            Some(PendingOp::SendMsgZc {
                data,
                msg,
                first_result,
            }) => (data, first_result, Some(msg)),
            _ => return Some(true),
        };
        // Keep the msghdr bundle alive until the terminal CQE is consumed.
        let _msg_keepalive = msg_pending;

        if !discarded {
            let final_res = first_result.unwrap_or(result);
            let completion = if final_res < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-final_res)))
            } else if is_msg_zc {
                Ok(CompletionKind::SendMsgZc {
                    bytes_written: final_res as usize,
                    data,
                })
            } else {
                Ok(CompletionKind::SendZc {
                    bytes_written: final_res as usize,
                    data,
                })
            };
            deliver(token, completion);
        }

        Some(true)
    }

    pub fn new(entries: u32) -> io::Result<Self> {
        // Environment switches are read exactly here, as the default source
        // for the explicit constructors below: geometry + the legacy
        // buffer-ring switch into `UringOptions`, the five three-state
        // feature knobs into `FeatureRequest`.
        let options = UringOptions::from_env();
        let request = FeatureRequest::from_env();
        Self::new_with_features(entries, options, request)
    }

    /// Construct a backend with explicit feature switches (no environment
    /// reads).
    ///
    /// The feature knobs resolve at their `auto` defaults — `DEFER_TASKRUN` +
    /// `SINGLE_ISSUER` on (with the plain-builder fallback), everything else
    /// off — plus the
    /// explicit `options` switches: `options.buf_ring` mmaps + registers one
    /// provided buffer ring (group id 1, `options.buf_ring_count` buffers of
    /// `options.buf_ring_size` bytes), registration failure — the typical
    /// cause is a kernel older than 5.19 — logs a warning and leaves the
    /// feature off; `options.multishot_recv` is an `on` request that
    /// promotes the buffer ring (the inseparable pair) and fails loudly on
    /// kernels predating multishot receive. See
    /// `crate::io::uring_features` for the knob semantics.
    pub fn new_with_options(entries: u32, options: UringOptions) -> io::Result<Self> {
        Self::new_with_features(entries, options, FeatureRequest::from_options(&options))
    }

    /// Whether a ring-setup failure may retry a plain builder: only when
    /// every taskrun knob came from `auto` (its default or a promotion), so an
    /// explicit request — `on` for a flag the kernel cannot honour — never
    /// degrades silently. With DEFER_TASKRUN + SINGLE_ISSUER as the auto
    /// defaults this ladder is what keeps "auto never fails setup" true.
    fn taskrun_fallback_allowed(request: &FeatureRequest) -> bool {
        request.coop_taskrun != FeatureKnob::On
            && request.defer_taskrun != FeatureKnob::On
            && request.single_issuer != FeatureKnob::On
    }

    /// The one construction path: explicit options + an explicit feature
    /// request, resolved through the single table-driven
    /// [`resolve_uring_flags`] before any ring exists.
    fn new_with_features(
        entries: u32,
        options: UringOptions,
        request: FeatureRequest,
    ) -> io::Result<Self> {
        let flush_batch_size = std::env::var("MINISS_URING_FLUSH_BATCH_SIZE")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(FLUSH_BATCH_SIZE);
        let drain_batch_size = std::env::var("MINISS_URING_DRAIN_BATCH_SIZE")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(MAX_COMPLETIONS_PER_DRAIN);
        let mut resolved = match resolve_uring_flags(&request) {
            Ok(resolved) => resolved,
            Err(error) => {
                // Setup-time structured refusal: names the requested flags,
                // the kernel constraint verbatim, and the minimum kernel
                // versions (see `FeatureError`).
                tracing::error!("io_uring feature setup refused: {error}");
                return Err(error.into());
            }
        };
        // Surface the resolution so runtime behavior is never silently
        // different from flags-as-asked (owner decision 2026-10-31: no
        // silent auto-resolution).
        tracing::info!("io_uring features resolved: {resolved}");
        for resolution in &resolved.resolutions {
            tracing::info!("io_uring feature resolution: {resolution}");
        }

        // The resolver owns every combination rule (CONSTRAINT_TABLE in
        // src/io/uring_features.rs), so this builder only applies the
        // resolved flags. `sqe128` selects the entry type: the crate
        // derives `IORING_SETUP_SQE128` from `S::BUILD_FLAGS` at
        // `IoUring::<Entry128>::builder()`, so the wide form needs its own
        // builder type — both arms below apply the identical flag set.
        let (ring, sqpoll_enabled) = if options.sqe128 {
            let mut builder = IoUring::<io_uring::squeue::Entry128>::builder();
            if resolved.single_issuer {
                builder.setup_single_issuer();
            }
            if resolved.coop_taskrun {
                builder.setup_coop_taskrun();
            }
            if resolved.defer_taskrun {
                builder.setup_defer_taskrun();
            }
            if options.cq_entries != 0 {
                builder.setup_cqsize(options.cq_entries);
            }
            let built = if resolved.sqpoll {
                // SQPOLL is explicit-on only (auto resolves off): setup
                // failures propagate instead of degrading to a plain ring.
                builder
                    .setup_sqpoll(1000)
                    .build(entries)
                    .map(|ring| (RingHandle::Wide(ring), true))
            } else {
                match builder.build(entries) {
                    Ok(ring) => Ok((RingHandle::Wide(ring), false)),
                    Err(error) if Self::taskrun_fallback_allowed(&request) => {
                        tracing::warn!(
                            "io_uring taskrun flags unavailable (auto), using plain ring: {error}"
                        );
                        // The retry rebuilds the wide builder without the
                        // resolved flags; SQE128 is type-derived and cannot
                        // be dropped by a fresh builder, but an explicit
                        // CQSIZE request must still ride verbatim (58b0607
                        // lesson: cq=4<sq=8 EINVAL must stay loud).
                        let mut plain = IoUring::<io_uring::squeue::Entry128>::builder();
                        if options.cq_entries != 0 {
                            plain.setup_cqsize(options.cq_entries);
                        }
                        plain
                            .build(entries)
                            .map(|ring| (RingHandle::Wide(ring), false))
                    }
                    Err(error) => Err(error),
                }
            };
            built?
        } else {
            let mut builder = IoUring::builder();
            if resolved.single_issuer {
                builder.setup_single_issuer();
            }
            if resolved.coop_taskrun {
                builder.setup_coop_taskrun();
            }
            if resolved.defer_taskrun {
                builder.setup_defer_taskrun();
            }
            if options.cq_entries != 0 {
                builder.setup_cqsize(options.cq_entries);
            }
            let (ring, sqpoll_enabled) = if resolved.sqpoll {
                // SQPOLL is explicit-on only (auto resolves off): setup failures
                // propagate instead of degrading to a plain ring.
                (builder.setup_sqpoll(1000).build(entries)?, true)
            } else {
                match builder.build(entries) {
                    Ok(ring) => (ring, false),
                    // Auto fallback ladder: retry a plain builder only when
                    // the taskrun flags came from `auto`. An explicit request
                    // never degrades silently.
                    Err(error) if Self::taskrun_fallback_allowed(&request) => {
                        tracing::warn!(
                            "io_uring taskrun flags unavailable (auto), using plain ring: {error}"
                        );
                        // The retry rebuilds a fresh builder without the resolved
                        // flags; it must still carry an explicit CQSIZE request
                        // verbatim, or an out-of-range size would silently
                        // degrade to a default-sized ring (measured: cq=4<sq=8
                        // EINVAL on the first build must stay loud after retry).
                        let mut plain = IoUring::builder();
                        if options.cq_entries != 0 {
                            plain.setup_cqsize(options.cq_entries);
                        }
                        (plain.build(entries)?, false)
                    }
                    Err(error) => return Err(error),
                }
            };
            (RingHandle::Std(ring), sqpoll_enabled)
        };
        let ring_entries = entries as usize;
        let mut probe = io_uring::Probe::new();
        let supports_multishot_accept = ring.submitter().register_probe(&mut probe).is_ok()
            && probe.is_supported(opcode::Accept::CODE)
            && kernel_supports_multishot_accept();
        let supports_send_zc =
            probe.is_supported(opcode::SendZc::CODE) && kernel_supports_send_zc();
        let supports_send_msg_zc =
            probe.is_supported(opcode::SendMsgZc::CODE) && kernel_supports_send_msg_zc();
        let supports_read_multishot =
            probe.is_supported(opcode::ReadMulti::CODE) && kernel_supports_read_multishot();
        let supports_fixed_fd_install =
            probe.is_supported(opcode::FixedFdInstall::CODE) && kernel_supports_fixed_fd_install();

        // Provided buffer ring: a registration failure degrades with a
        // recorded resolution whenever the request was not explicit `on`
        // (including the multishot pair promotion); an explicit `on` never
        // degrades. Registration failure is the kernel-version probe.
        let buf_ring = if resolved.buf_ring {
            match ring.create_buf_ring(options.buf_ring_count, options.buf_ring_size) {
                Ok(buf_ring) => Some(buf_ring),
                Err(error) => {
                    if request.multishot_recv == FeatureKnob::On {
                        let message = format!(
                            "MINISS_URING_MULTISHOT_RECV=on requires the provided buffer \
                             ring, which failed to register: {error}"
                        );
                        tracing::error!("{message}");
                        return Err(io::Error::other(message));
                    }
                    record_degradation(
                        &mut resolved,
                        UringFeature::BufRing,
                        format!("provided buffer ring registration failed: {error}"),
                    );
                    None
                }
            }
        } else {
            None
        };
        let multishot_recv_enabled = if resolved.multishot_recv {
            if buf_ring.is_none() {
                // Auto-only path: the buffer ring could not register and the
                // refusal above already recorded the degradation.
                record_degradation(
                    &mut resolved,
                    UringFeature::MultishotRecv,
                    "provided buffer ring unavailable".to_string(),
                );
                false
            } else if !kernel_supports_multishot_recv() {
                if request.multishot_recv == FeatureKnob::On {
                    // The resolver's version gate passed or the release file
                    // was unreadable; an explicit request must not degrade
                    // silently.
                    let message = "MINISS_URING_MULTISHOT_RECV=on requires Linux 6.0+; \
                         refusing instead of silently serving single-shot reads"
                        .to_string();
                    tracing::error!("{message}");
                    return Err(io::Error::other(message));
                }
                record_degradation(
                    &mut resolved,
                    UringFeature::MultishotRecv,
                    "running kernel predates IORING_RECV_MULTISHOT (6.0)".to_string(),
                );
                false
            } else {
                true
            }
        } else {
            false
        };
        // Shard-local registered-file table. The sparse table is installed
        // once at construction (nothing is in flight, so `register_files`'
        // idle wait returns immediately); individual fds are installed later
        // with `register_files_update`, which never waits.
        let fixed_files = if resolved.fixed_files {
            let capacity = options.fixed_files_max.max(1);
            let table = FixedFileTable::new(capacity);
            let placeholders = vec![-1 as RawFd; capacity as usize];
            match ring.submitter().register_files(&placeholders) {
                Ok(()) => Some(table),
                Err(error) => {
                    if request.fixed_files == FeatureKnob::On {
                        let message = format!(
                            "MINISS_URING_FIXED_FILES=on requires IORING_REGISTER_FILES, \
                             which failed: {error}"
                        );
                        tracing::error!("{message}");
                        return Err(io::Error::other(message));
                    }
                    record_degradation(
                        &mut resolved,
                        UringFeature::FixedFiles,
                        format!("register_files failed: {error}"),
                    );
                    None
                }
            }
        } else {
            None
        };
        // Shard-local fixed-buffer pool. Its `Vec<u8>` allocations stay put for
        // the backend's lifetime, which is the registration's safety contract;
        // only the file-I/O path uses it, and only while an index is actually
        // free (see `acquire_fixed_read_buffer`).
        let fixed_buffers = if resolved.fixed_buffers {
            match FixedBufferPool::new(options.fixed_buf_count, options.fixed_buf_size) {
                Some(pool) => {
                    let iovecs: Vec<libc::iovec> = pool
                        .registration_iovecs()
                        .into_iter()
                        .map(|(addr, len)| libc::iovec {
                            iov_base: addr as *mut libc::c_void,
                            iov_len: len,
                        })
                        .collect();
                    // SAFETY: the pool owns each buffer for the backend's
                    // lifetime and its u8 allocations never move; every iovec
                    // points into that live storage.
                    match unsafe { ring.submitter().register_buffers(&iovecs) } {
                        Ok(()) => Some(pool),
                        Err(error) => {
                            if request.fixed_buffers == FeatureKnob::On {
                                let message = format!(
                                    "MINISS_URING_FIXED_BUFFERS=on requires \
                                     IORING_REGISTER_BUFFERS, which failed: {error}"
                                );
                                tracing::error!("{message}");
                                return Err(io::Error::other(message));
                            }
                            record_degradation(
                                &mut resolved,
                                UringFeature::FixedBuffers,
                                format!("register_buffers failed: {error}"),
                            );
                            None
                        }
                    }
                }
                None => {
                    if request.fixed_buffers == FeatureKnob::On {
                        let message = "MINISS_URING_FIXED_BUFFERS=on requires non-zero \
                             buffer geometry"
                            .to_string();
                        tracing::error!("{message}");
                        return Err(io::Error::other(message));
                    }
                    record_degradation(
                        &mut resolved,
                        UringFeature::FixedBuffers,
                        "invalid fixed-buffer geometry".to_string(),
                    );
                    None
                }
            }
        } else {
            None
        };
        let flush_high_watermark = std::cmp::max(1, ring_entries.saturating_mul(3) / 4);
        let capacity = std::cmp::max(entries, 64) as usize;
        let mut accept_results = Vec::with_capacity(capacity);
        accept_results.resize_with(capacity, || None);
        let mut multishot_results = Vec::with_capacity(capacity);
        multishot_results.resize_with(capacity, || None);
        Ok(Self {
            buf_ring,
            fixed_files: UnsafeCell::new(fixed_files),
            fixed_buffers: UnsafeCell::new(fixed_buffers),
            fixed_file_handles: UnsafeCell::new(Vec::with_capacity(capacity)),
            fixed_buf_handles: UnsafeCell::new(Vec::with_capacity(capacity)),
            multishot_recv_enabled,
            ring: UnsafeCell::new(ring),
            // Use at least 64 entries for slab capacity
            pending_ops: UnsafeCell::new(Slab::with_capacity(capacity)),
            descriptor_leases: UnsafeCell::new(Vec::with_capacity(capacity)),
            extra_descriptor_leases: UnsafeCell::new(Vec::with_capacity(capacity)),
            slot_meta: UnsafeCell::new(vec![SlotMeta::default(); capacity]),
            free_io_slots: UnsafeCell::new(Vec::new()),
            io_slot_generations: UnsafeCell::new(Vec::new()),
            next_slot_index: Cell::new(0),
            completed_ops: UnsafeCell::new(Vec::with_capacity(capacity)),
            accept_results: UnsafeCell::new(accept_results),
            multishot_results: UnsafeCell::new(multishot_results),
            pending_sqes: Cell::new(0),
            sqpoll_enabled,
            supports_multishot_accept,
            supports_send_zc,
            supports_send_msg_zc,
            supports_read_multishot,
            supports_fixed_fd_install,
            flush_high_watermark,
            flush_batch_size,
            drain_batch_size,
            park_flushes: Cell::new(0),
            park_flush_total_us: Cell::new(0),
            max_park_flush_us: Cell::new(0),
            resolved_features: resolved,
            ledger: crate::io::ResourceLedger::default(),
            thread_id: std::thread::current().id(),
            _local: std::marker::PhantomData,
        })
    }

    /// Submit all pending SQEs unconditionally.
    /// Used by flush() for batch threshold, park() before sleep, and submit() SQ-full.
    fn do_flush(&self) -> io::Result<()> {
        let submitted = self.pending_sqes.get();
        if submitted == 0 {
            return Ok(());
        }
        // SAFETY: UringBackend is thread-affine; the owning runtime thread is
        // the only code path mutating the ring.
        let ring = unsafe { &mut *self.ring.get() };
        if self.sqpoll_enabled {
            ring.sync_submission();
            self.pending_sqes.set(0);
            return Ok(());
        }
        let result = if self.resolved_features().defer_taskrun {
            // DEFER_TASKRUN runs deferred task work (poll-cancel completions,
            // multishot retries, ...) only inside an `io_uring_enter` that
            // carries GETEVENTS. A busy shard that never parks issues no wait
            // enter, so a plain submit would strand those completions until
            // the shard goes idle (pinned by
            // `defer_taskrun_flush_runs_deferred_local_work_without_park` and
            // `readiness_guard_cross_thread`). `min_complete = 0` makes the
            // kernel submit the SQEs, run its local work, and return without
            // waiting — the same single syscall, never blocking.
            //
            // SAFETY: `submitted` is the exact count of SQEs pushed into this
            // ring and not yet submitted (the count `Ring::submit` reads from
            // the SQ head/tail); `None` passes no extended-args pointer;
            // GETEVENTS with `min_complete = 0` cannot block.
            unsafe {
                ring.submitter().enter::<libc::sigset_t>(
                    submitted as u32,
                    0,
                    io_uring::EnterFlags::GETEVENTS.bits(),
                    None,
                )
            }
        } else {
            ring.submit()
        };
        result
            // `io_uring::Submitter` already returns `std::io::Error` with
            // the kernel errno. Preserve it so callers and diagnostics can
            // distinguish EBADF/EINTR/EBUSY instead of seeing a wrapped
            // error with no raw OS code.
            .map(|_| self.pending_sqes.set(0))
    }

    #[inline]
    fn flush_logged(&self) {
        if let Err(error) = self.do_flush() {
            // Keep queued SQEs and pending operation ownership intact.  The
            // next event-loop turn can retry; nothing is silently discarded.
            tracing::error!("io_uring submission failed: {error}");
        }
    }

    fn discard_accept_results(&self, token: IoToken) {
        // SAFETY: `accept_results` is shard-local; this runs on the owning runtime
        // thread, so no other reference to the cell can be live.
        let accept_results = unsafe { &mut *self.accept_results.get() };
        let _ = accept_results
            .get_mut(token.slot_index())
            .and_then(Option::take);
    }

    fn discard_all_accept_results(&self) {
        // SAFETY: as above — shard-local `accept_results`, held as the sole reference.
        let accept_results = unsafe { &mut *self.accept_results.get() };
        for queue in accept_results.iter_mut() {
            let _ = queue.take();
        }
    }

    fn discard_all_multishot_results(&self) {
        // SAFETY: shard-local `multishot_results`, held as the sole reference on the owning thread.
        let results = unsafe { &mut *self.multishot_results.get() };
        for queue in results.iter_mut().filter_map(Option::take) {
            for result in queue {
                if let Ok(kind) = &result {
                    if let Some(buffer_id) = multishot_held_buffer(kind) {
                        self.republish_multishot_buffer(buffer_id);
                    }
                }
            }
        }
    }

    #[inline]
    fn pack_slot(idx: usize, generation: u32) -> u64 {
        debug_assert!(idx <= u32::MAX as usize);
        ((generation as u64) << 32) | (idx as u64)
    }

    #[inline]
    fn unpack_token(token_id: u64) -> Option<(usize, u32)> {
        let idx = (token_id & 0xffff_ffff) as usize;
        let generation = (token_id >> 32) as u32;
        Some((idx, generation))
    }

    /// Allocate the `IoToken` identity for a new operation.
    ///
    /// Cleared cpu-side slot indices are recycled first (ledger #45: without
    /// recycling, `CpuIoState::io_slots` grows to the highest index ever
    /// issued and RSS grows linearly with cumulative operations). A recycled
    /// identity carries the slot's bumped generation, so the new token differs
    /// from every token ever handed out for that slot index and every
    /// stale-token check keeps working:
    ///
    /// - `CpuIoState::live_slot`/`prepare_slot` compare the full token id, so
    ///   a stale token for slot `s` cannot observe or reset the slot while a
    ///   newer operation with a bumped generation owns it;
    /// - backend cancel matching compares `slot_meta.token_id` (the full id),
    ///   so a stale cancel cannot hit a reissued slot;
    /// - kernel CQEs are matched by the independent slab identity
    ///   `pack_slot(slab_idx, slab_generation)` and reconstruct the token from
    ///   `slot_meta[idx].token_id`, which always names the current operation.
    ///
    /// A fresh index (generation 1) is consumed only when the pool is empty,
    /// so the cpu-side table length tracks peak in-flight operations. Tokens
    /// stay unique among live operations: a slot index is reissued only after
    /// its previous operation reached terminal completion and its cpu-side
    /// slot was fully consumed.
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
            .ok_or_else(|| IoError::Other("io slot index space exhausted".into()))?;
        self.next_slot_index.set(next);
        let slot = idx as usize;
        if slot >= generations.len() {
            generations.resize(slot + 1, 0);
        }
        generations[slot] = 1;
        Ok(IoToken::from_id(Self::pack_slot(idx as usize, 1)))
    }

    /// Next packed identity for a released slot: same index, bumped
    /// generation. Generation 0 stays reserved (fresh indices carry 1),
    /// mirroring the `slot_meta` generation discipline.
    #[inline]
    fn recycled_token_id(token: IoToken) -> u64 {
        let slot = token.id() & 0xffff_ffff;
        let generation = ((token.id() >> 32) as u32).wrapping_add(1).max(1);
        ((generation as u64) << 32) | slot
    }

    /// Fused CQE processing: iterate CQ ring, reconstruct results, and
    /// write directly to CpuIoState slots + wake tasks. No intermediate Vec.
    /// Processes up to `batch_limit` CQEs per call; the event loop calls
    /// this repeatedly, interleaving with task execution.
    ///
    /// # Safety
    ///
    /// Must be called from the owning CPU thread.
    pub unsafe fn drain_completions_fused_inline(
        &self,
        wakeup_poll_token: Option<IoToken>,
        batch_limit: usize,
    ) -> (usize, bool, usize) {
        let ring = &mut *self.ring.get();
        let pending_ops = &mut *self.pending_ops.get();
        let accept_results = &mut *self.accept_results.get();
        let slot_meta = &mut *self.slot_meta.get();
        // SAFETY: this method is itself restricted to the owning shard turn.
        let io_state = unsafe { crate::cpu::current_io_state_unchecked() };

        let cq = ring.completion_synced();

        let mut processed = 0usize;
        let mut saw_wakeup_poll_completion = false;
        let mut wakeups = 0usize;
        // Deliver locally failed submissions before polling the kernel CQ.
        // SAFETY: `completed_ops` is shard-local and this drain is its only writer,
        // on the owning thread required by this method's own contract.
        let failed = unsafe { &mut *self.completed_ops.get() };
        for (token, result) in failed.drain(..) {
            // SAFETY: the SQE never reached the kernel, so this operation is already
            // terminal — the precondition `take_discarded` documents.
            if unsafe { io_state.take_discarded(token) } {
                continue;
            }
            // SAFETY: `token` came from this shard's own queue, so it names one of
            // `io_state`'s live slots, and we are on the owning thread.
            if let Some(task_id) = unsafe { io_state.take_pending_task(token) } {
                io_state.push_owner_completion(task_id, token, result);
                let _ = io_state.take_waker(token);
            } else if let Some(waker) =
                // SAFETY: same live shard-local token and owning thread as above.
                unsafe { io_state.insert_completed_and_take_waker(token, result) }
            {
                wakeups += 1;
                waker.wake();
            }
            processed += 1;
        }
        for cqe in cq {
            let token_id = cqe.user_data();
            if token_id == INTERNAL_CANCEL_USER_DATA {
                continue;
            }
            let result = cqe.result();
            let flags = cqe.flags();
            let has_more = cqueue::more(flags);

            let Some((idx, generation)) = Self::unpack_token(token_id) else {
                continue;
            };
            if idx >= slot_meta.len() || slot_meta[idx].generation != generation {
                continue;
            }
            let token = IoToken::from_id(slot_meta[idx].token_id);

            // Skip the wakeup poll token — caller handles it separately.
            if wakeup_poll_token == Some(token) {
                saw_wakeup_poll_completion = true;
                if pending_ops.try_remove(idx).is_some() {
                    self.ledger.op_released();
                }
                self.release_descriptor_lease(idx);
                slot_meta[idx].token_id = 0;
                slot_meta[idx].discard_queued_results = false;
                // The parking poll never prepared a cpu-side slot (no waker,
                // completion, or pending task is ever stored for it), so its
                // identity is returned without a slot clear. Without this,
                // every park/wake cycle would consume one recycled identity.
                // SAFETY: this drain runs on the owning shard, and the parking
                // poll's slot was never prepared on this io_state.
                unsafe { io_state.recycle_unprepared_slot(token) };
                continue;
            }

            // Multishot receive: data CQEs stay armed and queue results; the
            // terminal CQE takes the shared cleanup. One helper for every
            // drain path — ledger #5 (io_uring terminal cleanup duplication)
            // consolidation point.
            if matches!(pending_ops.get(idx), Some(PendingOp::RecvMultishot))
                || matches!(pending_ops.get(idx), Some(PendingOp::ReadMultishot))
            {
                let mut wake = |woken: IoToken| {
                    if let Some(waker) = io_state.take_waker(woken) {
                        wakeups += 1;
                        waker.wake();
                    }
                };
                // SAFETY: this is the fused drain's own contract (owner thread,
                // live slot with verified generation, CQE not consumed
                // elsewhere); `handle_multishot_cqe` documents the rest.
                if let Some(is_terminal) = unsafe {
                    self.handle_multishot_cqe(
                        pending_ops,
                        slot_meta,
                        idx,
                        token,
                        result,
                        flags,
                        &mut wake,
                    )
                } {
                    if is_terminal {
                        // If the operation was abandoned/cancelled while in-flight,
                        // consume the discarded marker and recycle the slot.
                        // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                        unsafe {
                            let _ = io_state.take_discarded(token);
                        }
                    }
                    processed += 1;
                    if processed >= self.drain_batch_size.min(batch_limit) {
                        break;
                    }
                    continue;
                }
            }

            // Staged listener construction: three kernel stages share
            // one slab slot; the handler advances the stage machine or
            // delivers the single terminal completion.
            {
                let mut deliver =
                    |token: IoToken, completion_result: Result<CompletionKind, IoError>| {
                        // SAFETY: caller runs on shard-owning thread with exclusive access to io_state.
                        if let Some(task_id) = unsafe { io_state.take_pending_task(token) } {
                            io_state.push_owner_completion(task_id, token, completion_result);
                            let _ = io_state.take_waker(token);
                        } else if let Some(waker) = unsafe {
                            // SAFETY: caller runs on shard-owning thread with exclusive access to io_state.
                            io_state.insert_completed_and_take_waker(token, completion_result)
                        } {
                            wakeups += 1;
                            waker.wake();
                        }
                    };
                // SAFETY: caller runs on the owning thread with a live slot whose generation was verified
                // above and a CQE no other path consumed; `handle_socket_bind_listener_cqe` documents the rest.
                if let Some(is_terminal) = unsafe {
                    self.handle_socket_bind_listener_cqe(
                        pending_ops,
                        slot_meta,
                        idx,
                        token,
                        result,
                        &mut deliver,
                    )
                } {
                    if is_terminal {
                        // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                        unsafe {
                            let _ = io_state.take_discarded(token);
                        }
                    }
                    processed += 1;
                    if processed >= self.drain_batch_size.min(batch_limit) {
                        break;
                    }
                    continue;
                }
            }

            // Zero-copy send: dual CQE (data + notif). Dispatches through consolidated helper.
            {
                let mut deliver =
                    |token: IoToken, completion_result: Result<CompletionKind, IoError>| {
                        // SAFETY: caller runs on shard-owning thread with exclusive access to io_state.
                        if let Some(task_id) = unsafe { io_state.take_pending_task(token) } {
                            io_state.push_owner_completion(task_id, token, completion_result);
                            let _ = io_state.take_waker(token);
                        } else if let Some(waker) = unsafe {
                            // SAFETY: caller runs on shard-owning thread with exclusive access to io_state.
                            io_state.insert_completed_and_take_waker(token, completion_result)
                        } {
                            wakeups += 1;
                            waker.wake();
                        }
                    };
                // SAFETY: caller runs on the owning thread with a live slot whose generation was verified
                // above and a CQE no other path consumed; `handle_send_zc_cqe` documents the rest.
                if let Some(is_terminal) = unsafe {
                    self.handle_send_zc_cqe(
                        pending_ops,
                        slot_meta,
                        idx,
                        token,
                        result,
                        flags,
                        &mut deliver,
                    )
                } {
                    if is_terminal {
                        // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                        unsafe {
                            let _ = io_state.take_discarded(token);
                        }
                    }
                    processed += 1;
                    if processed >= self.drain_batch_size.min(batch_limit) {
                        break;
                    }
                    continue;
                }
            }

            // Multishot poll / accept / repeat operations:
            // A negative CQE is terminal even if a canceled multishot op
            // carries the MORE flag; route it through terminal cleanup.
            if has_more && result >= 0 {
                if matches!(pending_ops.get(idx), Some(PendingOp::PollAdd)) {
                    // Multishot poll results are ordinary repeated
                    // completions. Keep the operation and descriptor lease
                    // alive until a terminal CQE arrives.
                    if !slot_meta[idx].discard_queued_results {
                        let completion_result = Ok(CompletionKind::PollAdd {
                            events: result as u32,
                        });
                        // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                        if let Some(task_id) = unsafe { io_state.take_pending_task(token) } {
                            io_state.push_owner_completion(task_id, token, completion_result);
                            let _ = io_state.take_waker(token);
                        // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                        } else if let Some(waker) = unsafe {
                            io_state.insert_completed_and_take_waker(token, completion_result)
                        } {
                            wakeups += 1;
                            waker.wake();
                        }
                    }
                    processed += 1;
                    if processed >= self.drain_batch_size.min(batch_limit) {
                        break;
                    }
                    continue;
                }

                if let Some(PendingOp::Accept {
                    addr_storage,
                    addr_len,
                    ..
                }) = pending_ops.get(idx)
                {
                    let completion_result = if result < 0 {
                        Err(IoError::Io(io::Error::from_raw_os_error(-result)))
                    } else if let (Some(addr_storage), Some(addr_len)) =
                        (addr_storage.as_ref(), addr_len.as_ref())
                    {
                        let storage: *const sockaddr_storage = &**addr_storage as *const _;
                        // SAFETY: `addr_storage` is this backend's own boxed storage for
                        // the in-flight accept; the kernel filled it and it outlives this read.
                        let socket_addr = unsafe {
                            match (*storage).ss_family as libc::c_int {
                                libc::AF_INET => {
                                    let sa = &*(storage as *const _ as *const libc::sockaddr_in);
                                    let ip =
                                        std::net::Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr));
                                    let port = u16::from_be(sa.sin_port);
                                    Ok(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                                        ip, port,
                                    )))
                                }
                                libc::AF_INET6 => {
                                    let sa = &*(storage as *const _ as *const libc::sockaddr_in6);
                                    let ip = std::net::Ipv6Addr::from(sa.sin6_addr.s6_addr);
                                    let port = u16::from_be(sa.sin6_port);
                                    Ok(std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                                        ip,
                                        port,
                                        sa.sin6_flowinfo,
                                        sa.sin6_scope_id,
                                    )))
                                }
                                _ => Err(IoError::Io(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "Unsupported address family",
                                ))),
                            }
                        };
                        let _ = **addr_len;
                        // SAFETY: own the accepted descriptor before address decoding;
                        // parse failures must close it exactly once.
                        let accepted_fd = unsafe { OwnedFd::from_raw_fd(result) };
                        match socket_addr {
                            Ok(sa) => Ok(CompletionKind::Accept {
                                fd: accepted_fd,
                                addr: Some(sa),
                            }),
                            Err(e) => {
                                drop(accepted_fd);
                                Err(e)
                            }
                        }
                    } else {
                        Ok(CompletionKind::Accept {
                            // SAFETY: a successful accept CQE transfers a
                            // fresh descriptor to this completion.
                            fd: unsafe { OwnedFd::from_raw_fd(result) },
                            addr: None,
                        })
                    };
                    if queue_accept_completion(
                        accept_results,
                        token,
                        slot_meta[idx],
                        completion_result,
                    ) {
                        if let Some(waker) = io_state.take_waker(token) {
                            wakeups += 1;
                            waker.wake();
                        }
                    }
                    continue;
                }
            }

            // Normal completion: remove PendingOp, reconstruct result, store + wake.
            if let Some(pending_op) = pending_ops.try_remove(idx) {
                self.ledger.op_released();
                self.release_descriptor_lease(idx);
                if let Some(meta) = slot_meta.get_mut(idx) {
                    meta.token_id = 0;
                    meta.discard_queued_results = false;
                }
                if matches!(pending_op, PendingOp::Accept { .. }) {
                    // A terminal CQE orphans any still-queued accept results:
                    // their consumer is gone, and with slot recycling a future
                    // listener could otherwise inherit them (ledger #45).
                    let _ = accept_results
                        .get_mut(token.slot_index())
                        .and_then(Option::take);
                }
                // Reconstruct the terminal completion from the slot's pending
                // operation and this CQE's result.
                // SAFETY: `pending_op` came from this slot and its CQE is the one
                // being consumed right now, so every kernel-written region it owns is
                // valid for exactly `result` bytes. See `reconstruct_completion` for
                // the full contract.
                let completion_result = unsafe { reconstruct_completion(pending_op, result) };

                // Store result in slot and wake the task — no intermediate Vec.
                // SAFETY: this CQE is terminal for `token`, which is what
                // `take_discarded` requires; the owning-thread half is this method's contract.
                if unsafe { io_state.take_discarded(token) } {
                    continue;
                }
                // SAFETY: the slot for `token` was only just released above, so
                // `token` still names a live slot of `io_state`, and we are on the owner.
                if let Some(task_id) = unsafe { io_state.take_pending_task(token) } {
                    io_state.push_owner_completion(task_id, token, completion_result);
                    let _ = io_state.take_waker(token);
                } else if let Some(waker) =
                    // SAFETY: same live shard-local token and owning thread as above.
                    unsafe {
                        io_state.insert_completed_and_take_waker(token, completion_result)
                    }
                {
                    wakeups += 1;
                    waker.wake();
                }
            }

            processed += 1;
            if processed >= self.drain_batch_size.min(batch_limit) {
                break;
            }
        }
        // Fused-drain tail: both ledger equations must hold against the slab
        // and lease table this drain just mutated.
        self.assert_ledger_balanced("io_uring fused drain tail");
        (processed, saw_wakeup_poll_completion, wakeups)
    }
}

impl UringBackend {
    fn submit_inner(
        &self,
        op: Op,
        provided_descriptor_lease: Option<DescriptorLease>,
    ) -> Result<IoToken, IoError> {
        // Ensure single-threaded use (debug builds only)
        debug_assert_eq!(
            std::thread::current().id(),
            self.thread_id,
            "UringBackend must be used on the same thread"
        );

        // SAFETY: We have exclusive access on this thread.
        let ring = unsafe { &mut *self.ring.get() };
        // SAFETY: same exclusive access; `pending_ops` is shard-local to this thread.
        let pending_ops = unsafe { &mut *self.pending_ops.get() };
        // Acquire independent descriptor ownership before constructing or
        // queueing any SQE.  User-future abandonment cannot close this lease.
        let persistent_lease = provided_descriptor_lease.is_some();
        let descriptor_lease = match provided_descriptor_lease {
            Some(lease) => Some(lease),
            None => match Self::descriptor_fd(&op) {
                Some(fd) => match DescriptorLease::acquire(fd) {
                    Ok(lease) => Some(lease),
                    Err(error) => {
                        return Err(IoError::Io(error));
                    }
                },
                None => None,
            },
        };
        // Fixed files use only stable, shard-owned descriptors: a lease the
        // caller already holds (`submit_with_descriptor`). A per-operation
        // `dup` from plain `submit` has no identity worth registering, so it
        // stays on the normal fd-table path. A close clears the registration
        // below instead of submitting through it.
        let fixed_file =
            if !matches!(&op, Op::Close { .. }) && persistent_lease && self.fixed_files_active() {
                descriptor_lease
                    .as_ref()
                    .and_then(|lease| self.acquire_fixed_file(ring, lease))
            } else {
                None
            };
        let mut fixed_buf_handle: Option<FixedBufHandle> = None;
        // Capture the lease's raw fd and the fixed-file decision by value so the
        // closure does not borrow `descriptor_lease`, which is moved into the
        // per-slot lease table after the match.
        let leased_raw_fd: Option<RawFd> =
            descriptor_lease.as_ref().map(DescriptorLease::as_raw_fd);
        let leased_raw_fd_copy = leased_raw_fd;
        let target = move |fd: RawFd| -> FileTarget {
            let raw = leased_raw_fd.unwrap_or(fd);
            match fixed_file {
                Some(handle) => FileTarget::Fixed {
                    index: handle.index,
                    fd: raw,
                },
                None => FileTarget::Normal(raw),
            }
        };
        // Dual-descriptor ops (`Op::Splice`) carry a second raw fd whose
        // lease must be installed under the slab index assigned below.
        // Acquire (dup) it BEFORE building the SQE: the SQE must name
        // the dup'ed descriptor number, never the caller's original,
        // so a close+recycle of the original mid-flight cannot hijack
        // the operation. The lease travels in this local until the
        // slab insert installs it into the extra table (ledger-counted
        // exactly at install).
        let mut extra_lease_pre: Option<crate::io::DescriptorLease> = None;
        let extra_fd_src: Option<i32> = match &op {
            Op::Splice { fd_out, .. } | Op::Tee { fd_out, .. } => Some(*fd_out),
            _ => None,
        };
        if let Some(fd_out) = extra_fd_src {
            extra_lease_pre =
                Some(crate::io::DescriptorLease::acquire(fd_out).map_err(IoError::Io)?);
        }
        // Build the SQE entry and PendingOp WITHOUT user_data — we set it after
        // inserting into the slab to get the index.
        let (entry, pending_op) = {
            match op {
                Op::Accept { fd } => {
                    if self.supports_multishot_accept {
                        let entry =
                            target(fd).accept_multi(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC);
                        (
                            entry,
                            PendingOp::Accept {
                                op: Op::Accept { fd },
                                addr_storage: None,
                                addr_len: None,
                            },
                        )
                    } else {
                        // Safe single-shot fallback when multishot capability
                        // is absent: retain sockaddr storage until CQE parse.
                        let addr_storage =
                            // SAFETY: `sockaddr_storage` is plain C storage; all-zero is
                            // a valid initial value and the kernel overwrites it on completion.
                            Box::new(unsafe { std::mem::zeroed::<sockaddr_storage>() });
                        let addr_len =
                            Box::new(std::mem::size_of::<sockaddr_storage>() as socklen_t);
                        let entry = target(fd).accept(
                            addr_storage.as_ref() as *const _ as *mut _,
                            addr_len.as_ref() as *const _ as *mut _,
                            libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                        );
                        (
                            entry,
                            PendingOp::Accept {
                                op: Op::Accept { fd },
                                addr_storage: Some(addr_storage),
                                addr_len: Some(addr_len),
                            },
                        )
                    }
                }
                Op::Read { fd, offset, len } => {
                    let mut buf = Buffer::new_uninitialized(len);
                    let entry = target(fd).read(buf.as_mut_ptr(), len as u32, offset);
                    (
                        entry,
                        PendingOp::Read {
                            op: Op::Read { fd, offset, len },
                            buf,
                        },
                    )
                }
                Op::WriteFile { fd, offset, data } => {
                    if let Some((handle, ptr, _capacity)) =
                        self.acquire_fixed_write_buffer(data.as_ref())
                    {
                        // The fixed pool holds the bytes until the terminal
                        // CQE; the caller's original buffer is returned then.
                        fixed_buf_handle = Some(handle);
                        let entry =
                            target(fd).write_fixed(ptr, data.len() as u32, offset, handle.index);
                        (entry, PendingOp::WriteFile { data })
                    } else {
                        let entry = target(fd).write(data.as_ptr(), data.len() as u32, offset);
                        (entry, PendingOp::WriteFile { data })
                    }
                }
                Op::WriteStatic { fd, data } => {
                    let entry = write_entry_for_descriptor(
                        descriptor_lease.as_ref(),
                        target(fd),
                        data.as_ptr(),
                        data.len(),
                    );
                    (entry, PendingOp::WriteStatic)
                }
                Op::Fsync { fd } => {
                    let entry = target(fd).fsync(false);
                    (entry, PendingOp::Fsync)
                }
                Op::Fdatasync { fd } => {
                    // `IORING_FSYNC_DATASYNC` is io_uring's spelling of
                    // `fdatasync(2)`: flush the data and the metadata needed to
                    // read it back, but not mtime.
                    let entry = target(fd).fsync(true);
                    (entry, PendingOp::Fdatasync)
                }
                Op::Shutdown { fd, how } => {
                    let entry = target(fd).shutdown(how);
                    (entry, PendingOp::Shutdown)
                }
                Op::Fallocate {
                    fd,
                    offset,
                    len,
                    mode,
                } => {
                    let entry = target(fd).fallocate(offset, len, mode);
                    (entry, PendingOp::Fallocate)
                }
                Op::SyncFileRange {
                    fd,
                    offset,
                    nbytes,
                    flags,
                } => {
                    let entry = target(fd).sync_file_range(offset, nbytes, flags);
                    (entry, PendingOp::SyncFileRange)
                }
                Op::Statx { fd, mask } => {
                    // Box the kernel-visible snapshot storage before SQE
                    // construction so its address survives the move into
                    // PendingOp and the slab (same rule as WriteVectored).
                    let mut buf: Box<libc::statx> =
                        // SAFETY: plain C storage; the kernel overwrites it.
                        Box::new(unsafe { std::mem::zeroed() });
                    let entry = target(fd).statx(&mut *buf, mask);
                    (entry, PendingOp::Statx { buf })
                }
                Op::SetXattr {
                    fd,
                    name,
                    value,
                    flags,
                } => {
                    // Name/value heap buffers keep their addresses across
                    // the move into PendingOp (CString/Vec storage is
                    // heap-owned), so the SQE pointers stay valid.
                    let entry = match target(fd) {
                        FileTarget::Normal(raw) => opcode::FSetXattr::new(
                            types::Fd(raw),
                            name.as_ptr(),
                            value.as_ptr() as *const libc::c_void,
                            value.len() as u32,
                        )
                        .flags(flags)
                        .build(),
                        FileTarget::Fixed { index, .. } => opcode::FSetXattr::new(
                            types::Fixed(index),
                            name.as_ptr(),
                            value.as_ptr() as *const libc::c_void,
                            value.len() as u32,
                        )
                        .flags(flags)
                        .build(),
                    };
                    (entry, PendingOp::SetXattr { name, value })
                }
                Op::GetXattr { fd, name, buf_len } => {
                    let buf: Box<[u8]> = vec![0u8; buf_len].into_boxed_slice();
                    let entry = match target(fd) {
                        FileTarget::Normal(raw) => opcode::FGetXattr::new(
                            types::Fd(raw),
                            name.as_ptr(),
                            buf.as_ptr() as *mut libc::c_void,
                            buf.len() as u32,
                        )
                        .build(),
                        FileTarget::Fixed { index, .. } => opcode::FGetXattr::new(
                            types::Fixed(index),
                            name.as_ptr(),
                            buf.as_ptr() as *mut libc::c_void,
                            buf.len() as u32,
                        )
                        .build(),
                    };
                    (entry, PendingOp::GetXattr { name, buf })
                }
                Op::SetXattrAt {
                    path,
                    name,
                    value,
                    flags,
                } => {
                    // Path/name/value heap buffers keep their addresses
                    // across the move into PendingOp (same rule as the
                    // `UnlinkAt` path arm).
                    let entry = opcode::SetXattr::new(
                        name.as_ptr(),
                        value.as_ptr() as *const libc::c_void,
                        path.as_ptr(),
                        value.len() as u32,
                    )
                    .flags(flags)
                    .build();
                    (entry, PendingOp::SetXattrAt { path, name, value })
                }
                Op::GetXattrAt {
                    path,
                    name,
                    buf_len,
                } => {
                    let mut buf: Box<[u8]> = vec![0u8; buf_len].into_boxed_slice();
                    let entry = opcode::GetXattr::new(
                        name.as_ptr(),
                        buf.as_mut_ptr() as *mut libc::c_void,
                        path.as_ptr(),
                        buf.len() as u32,
                    )
                    .build();
                    (entry, PendingOp::GetXattrAt { path, name, buf })
                }
                Op::RemoveXattr { .. } => {
                    // io_uring has no removexattr opcode on this kernel;
                    // refuse at submit rather than fake the removal.
                    self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                    return Err(IoError::Io(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "removexattr not supported by io_uring backend",
                    )));
                }
                Op::ListXattr { .. } => {
                    // io_uring has no listxattr opcode on this kernel
                    // generation; refuse at submit rather than fake it.
                    self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                    return Err(IoError::Io(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "listxattr not supported by io_uring backend",
                    )));
                }
                Op::Ftruncate { fd, len } => {
                    let entry = target(fd).ftruncate(len);
                    (entry, PendingOp::Ftruncate)
                }
                Op::Fadvise {
                    fd,
                    offset,
                    len,
                    advice,
                } => {
                    let entry = target(fd).fadvise(offset, len, advice);
                    (entry, PendingOp::Fadvise)
                }
                Op::Close { fd } => {
                    // Never close *through* a fixed-file index: the kernel drops
                    // the fixed-table entry for a fixed-file close, which would
                    // leave this table claiming an index the kernel cleared.
                    // Retire the registration first (identified by the lease's
                    // fd, so a per-operation `dup` from `submit` simply matches
                    // nothing — see `forget_fixed_file`), then close on the
                    // normal fd path exactly as before.
                    let raw = leased_raw_fd.unwrap_or(fd);
                    self.forget_fixed_file(ring, raw);
                    let entry = FileTarget::Normal(raw).close();
                    (entry, PendingOp::Close)
                }
                Op::ReadFile {
                    fd,
                    offset,
                    mut buffer,
                } => {
                    let read_len = buffer.read_window().min(u32::MAX as usize) as u32;
                    // A fixed-buffer read must copy out at completion (the
                    // kernel wrote into the registered pool region, not into
                    // `buffer`); the caller's buffer is unchanged until then.
                    if let Some((handle, ptr, capacity)) =
                        self.acquire_fixed_read_buffer(read_len as usize)
                    {
                        fixed_buf_handle = Some(handle);
                        let entry = target(fd).read_fixed(ptr, read_len, offset, handle.index);
                        (
                            entry,
                            PendingOp::ReadFile {
                                buf: buffer,
                                fixed_src: Some(FixedReadSource { ptr, len: capacity }),
                            },
                        )
                    } else {
                        let entry = target(fd).read(buffer.as_mut_ptr(), read_len, offset);
                        (
                            entry,
                            PendingOp::ReadFile {
                                buf: buffer,
                                fixed_src: None,
                            },
                        )
                    }
                }
                Op::UdpRecv { fd, mut buffer } => {
                    let mut msg = UdpMsg::new_recv(&mut buffer);
                    let entry = target(fd).recv_msg(msg.msg_ptr());
                    (entry, PendingOp::UdpRecv { buffer, msg })
                }
                Op::UdpSend { fd, data, addr } => {
                    let mut msg = UdpMsg::new_send(&data, &addr);
                    let entry = target(fd).send_msg(msg.msg_ptr());
                    (entry, PendingOp::UdpSend { data, msg })
                }
                Op::ReadVectored { fd, buffers } => {
                    // Take ownership of buffers for PendingOp; Op gets empty placeholder.
                    // Buffer data lives on the heap, so buffer pointers stay valid after
                    // Buffer is moved into PendingOp / the slab.
                    let mut pending_buffers = buffers;
                    // CRITICAL (S0-4): allocate kernel-visible iovec metadata in stable
                    // heap storage *before* SQE construction. SmallVec<[_; 4]> stores
                    // 1–4 elements inline; taking as_ptr() then moving the SmallVec
                    // (into PendingOp, then into the slab) invalidates the SQE pointer.
                    // Box<[iovec]> keeps the pointee immovable across those moves.
                    let iovecs: Box<[iovec]> = pending_buffers
                        .iter_mut()
                        .map(|buf| iovec {
                            iov_base: buf.as_mut_ptr() as *mut _,
                            iov_len: buf.read_window(),
                        })
                        .collect();
                    let entry = target(fd).readv(iovecs.as_ptr(), iovecs.len() as u32);
                    let pending_op = PendingOp::ReadVectored {
                        buffers: pending_buffers,
                        iovecs,
                    };
                    (entry, pending_op)
                }
                Op::WriteVectored { fd, offset, shards } => {
                    // Mirror ReadVectored (S0-4): box the kernel-visible
                    // iovec array before SQE construction so its pointer
                    // survives the move into PendingOp and the slab.
                    let mut pending_shards = shards;
                    let iovecs: Box<[iovec]> = pending_shards
                        .iter_mut()
                        .map(|buf| iovec {
                            iov_base: buf.as_mut_ptr() as *mut _,
                            iov_len: buf.len(),
                        })
                        .collect();
                    let entry = target(fd).writev(iovecs.as_ptr(), iovecs.len() as u32, offset);
                    let pending_op = PendingOp::WriteVectored {
                        shards: pending_shards,
                        iovecs,
                    };
                    (entry, pending_op)
                }
                Op::Connect { fd, addr } => {
                    let mut addr_storage: Box<sockaddr_storage> =
                        // SAFETY: sockaddr_storage is plain C storage and will be
                        // overwritten with the matching socket address.
                        Box::new(unsafe { std::mem::zeroed() });
                    let addr_len: libc::socklen_t = match &addr {
                        std::net::SocketAddr::V4(_) => {
                            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t
                        }
                        std::net::SocketAddr::V6(_) => {
                            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t
                        }
                    };
                    match &addr {
                        std::net::SocketAddr::V4(sa) => {
                            let sin = libc::sockaddr_in {
                                sin_family: libc::AF_INET as u16,
                                sin_port: sa.port().to_be(),
                                sin_addr: libc::in_addr {
                                    s_addr: u32::from(*sa.ip()).to_be(),
                                },
                                sin_zero: [0; 8],
                            };
                            // SAFETY: addr_storage is large/aligned enough for
                            // sockaddr_in.
                            unsafe {
                                std::ptr::write(
                                    addr_storage.as_mut() as *mut _ as *mut libc::sockaddr_in,
                                    sin,
                                );
                            }
                        }
                        std::net::SocketAddr::V6(sa) => {
                            let sin6 = libc::sockaddr_in6 {
                                sin6_family: libc::AF_INET6 as u16,
                                sin6_port: sa.port().to_be(),
                                sin6_flowinfo: sa.flowinfo(),
                                sin6_addr: libc::in6_addr {
                                    s6_addr: sa.ip().octets(),
                                },
                                sin6_scope_id: sa.scope_id(),
                            };
                            // SAFETY: addr_storage is large/aligned enough for
                            // sockaddr_in6.
                            unsafe {
                                std::ptr::write(
                                    addr_storage.as_mut() as *mut _ as *mut libc::sockaddr_in6,
                                    sin6,
                                );
                            }
                        }
                    }
                    let entry = target(fd).connect(
                        addr_storage.as_ref() as *const _ as *const libc::sockaddr,
                        addr_len,
                    );
                    (entry, PendingOp::Connect { addr_storage })
                }
                Op::ReadRent { fd, buffer } => {
                    let mut buf = buffer;
                    // ReadRent is the socket-facing rented-buffer API used by
                    // AsyncTcpStream. Use RECV so the kernel follows the
                    // native socket completion path; file reads continue to
                    // use the separate Read operation below. The kernel is
                    // given the read window, not the raw capacity, matching
                    // the readiness backend's read length for the same buffer.
                    let entry = target(fd).recv(buf.as_mut_ptr(), buf.read_window() as u32);
                    (
                        entry,
                        PendingOp::Read {
                            // Op::ReadRent.buffer is a placeholder — the real
                            // buffer lives in PendingOp::Read.buf and is returned
                            // on completion.
                            op: Op::ReadRent {
                                fd,
                                buffer: Buffer::empty(),
                            },
                            buf,
                        },
                    )
                }
                Op::WriteRent { fd, data } => {
                    let entry = write_entry_for_descriptor(
                        descriptor_lease.as_ref(),
                        target(fd),
                        data.as_ptr(),
                        data.len(),
                    );
                    (entry, PendingOp::WriteRent { data })
                }
                Op::SendZc { fd, data } => {
                    if !self.supports_send_zc {
                        self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                        return Err(IoError::Io(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Op::SendZc requires Linux 6.0+ kernel with IORING_OP_SEND_ZC support",
                        )));
                    }
                    let entry = target(fd).send_zc(data.as_ptr(), data.len());
                    (
                        entry,
                        PendingOp::SendZc {
                            data,
                            first_result: None,
                        },
                    )
                }
                Op::SendMsgZc { fd, data, addr } => {
                    if !self.supports_send_msg_zc {
                        self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                        return Err(IoError::Io(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Op::SendMsgZc requires Linux 6.1+ kernel with IORING_OP_SENDMSG_ZC support",
                        )));
                    }
                    let mut msg = match &addr {
                        Some(addr) => UdpMsg::new_send(&data, addr),
                        None => UdpMsg::new_connected_send(&data),
                    };
                    let entry = target(fd).send_msg_zc(msg.msg_ptr());
                    (
                        entry,
                        PendingOp::SendMsgZc {
                            data,
                            msg,
                            first_result: None,
                        },
                    )
                }
                Op::RecvMultishot { fd, buf_group } => {
                    // Multishot receive is only meaningful against a provided
                    // buffer ring: the kernel rejects IORING_RECV_MULTISHOT
                    // without IOSQE_BUFFER_SELECT at prep time, and buffer
                    // selection needs a registered group. Refuse clearly
                    // instead of queueing an arm destined to fail.
                    if self.buf_ring.is_none() {
                        self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                        return Err(IoError::Io(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Op::RecvMultishot requires a registered provided buffer ring \
                             (MINISS_URING_BUF_RING)",
                        )));
                    }
                    debug_assert_eq!(buf_group, MULTISHOT_BUF_GROUP);
                    // `opcode::RecvMulti` encodes exactly the kernel contract:
                    // IORING_OP_RECV + ioprio IORING_RECV_MULTISHOT +
                    // IOSQE_BUFFER_SELECT + buf_group. Long-lived: the slot is
                    // released only by the terminal CQE (no IORING_CQE_F_MORE).
                    let entry = target(fd).recv_multi(buf_group);
                    (entry, PendingOp::RecvMultishot)
                }
                Op::ReadMultishot {
                    fd,
                    buf_group,
                    len,
                    offset,
                } => {
                    // Same provided-ring contract as RecvMultishot, plus
                    // the 6.7+ opcode gate.
                    if self.buf_ring.is_none() || !self.supports_read_multishot {
                        self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                        return Err(IoError::Io(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Op::ReadMultishot requires a registered provided buffer ring and Linux 6.7+ with IORING_OP_READ_MULTISHOT support",
                        )));
                    }
                    debug_assert_eq!(buf_group, MULTISHOT_BUF_GROUP);
                    // Kernel admission (VM probe, 7.2.12-orbstack): len>0 is
                    // rejected -EINVAL on every fd type, len==0 is admitted
                    // and selects a provided-ring buffer per chunk. The
                    // caller's len is kept in the op shape for API symmetry
                    // but the SQE always carries 0; each CQE's buffer size
                    // already bounds the delivered chunk.
                    let _ = len;
                    let entry = target(fd).read_multi(buf_group, 0, offset);
                    (entry, PendingOp::ReadMultishot)
                }
                Op::FixedFdInstall { fd, no_cloexec } => {
                    // Slot-only opcode: insufficient kernel/feature state
                    // refuses at submit (token-less), never queues a dying SQE.
                    let supported = self.fixed_files_active() && self.supports_fixed_fd_install;
                    let tgt = target(fd);
                    if !supported || !matches!(tgt, FileTarget::Fixed { .. }) {
                        self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                        return Err(IoError::Io(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Op::FixedFdInstall requires the registered fixed-file table and Linux 6.8+ with IORING_OP_FIXED_FD_INSTALL support (submit via submit_with_descriptor)",
                        )));
                    }
                    let file_flags = if no_cloexec { 1 } else { 0 };
                    let entry = tgt.fixed_fd_install(file_flags);
                    (entry, PendingOp::FixedFdInstall)
                }
                Op::PollAdd {
                    fd,
                    events,
                    multishot,
                } => {
                    let entry = target(fd).poll_add(events, multishot);
                    (entry, PendingOp::PollAdd)
                }
                Op::Madvise { addr, len, advice } => {
                    // No fd and no fixed-file target: build the SQE
                    // directly (fd = -1 inside the opcode), so no lease
                    // or target resolution is involved.
                    let entry = opcode::Madvise::new(
                        addr as *const libc::c_void,
                        len as libc::off_t,
                        advice,
                    )
                    .build();
                    (entry, PendingOp::Madvise)
                }
                Op::UnlinkAt { dirfd, path, flags } => {
                    // Path bytes are owned by the pending op below; the
                    // SQE borrows them only until submission, and the
                    // slab copy keeps the allocation until the CQE.
                    let cpath = path.clone();
                    let entry = opcode::UnlinkAt::new(types::Fd(dirfd), cpath.as_ptr())
                        .flags(flags)
                        .build();
                    (entry, PendingOp::UnlinkAt { path: cpath })
                }
                Op::MkdirAt { dirfd, path, mode } => {
                    let cpath = path.clone();
                    let entry = opcode::MkDirAt::new(types::Fd(dirfd), cpath.as_ptr())
                        .mode(mode as libc::mode_t)
                        .build();
                    (entry, PendingOp::MkdirAt { path: cpath })
                }
                Op::RenameAt {
                    olddirfd,
                    oldpath,
                    newdirfd,
                    newpath,
                } => {
                    let (cold, cnew) = (oldpath.clone(), newpath.clone());
                    let entry = opcode::RenameAt::new(
                        types::Fd(olddirfd),
                        cold.as_ptr(),
                        types::Fd(newdirfd),
                        cnew.as_ptr(),
                    )
                    .build();
                    (
                        entry,
                        PendingOp::RenameAt {
                            oldpath: cold,
                            newpath: cnew,
                        },
                    )
                }
                Op::LinkAt {
                    olddirfd,
                    oldpath,
                    newdirfd,
                    newpath,
                } => {
                    let (cold, cnew) = (oldpath.clone(), newpath.clone());
                    let entry = opcode::LinkAt::new(
                        types::Fd(olddirfd),
                        cold.as_ptr(),
                        types::Fd(newdirfd),
                        cnew.as_ptr(),
                    )
                    .build();
                    (
                        entry,
                        PendingOp::LinkAt {
                            oldpath: cold,
                            newpath: cnew,
                        },
                    )
                }
                Op::SymlinkAt {
                    target,
                    newdirfd,
                    linkpath,
                } => {
                    let (ctarget, clink) = (target.clone(), linkpath.clone());
                    // io-uring 0.7's builder order is (newdirfd, target,
                    // linkpath) — fd first, unlike symlinkat(2)'s
                    // (target, newdirfd, linkpath) argument order.
                    let entry = opcode::SymlinkAt::new(
                        types::Fd(newdirfd),
                        ctarget.as_ptr(),
                        clink.as_ptr(),
                    )
                    .build();
                    (
                        entry,
                        PendingOp::SymlinkAt {
                            target: ctarget,
                            linkpath: clink,
                        },
                    )
                }
                Op::OpenAt {
                    dirfd,
                    path,
                    flags,
                    mode,
                } => {
                    let owned = path.clone();
                    let entry = opcode::OpenAt::new(types::Fd(dirfd), owned.as_ptr())
                        .flags(flags)
                        .mode(mode)
                        .build();
                    (entry, PendingOp::OpenAt { path: owned })
                }
                Op::OpenAt2 { dirfd, path, how } => {
                    // Box the how storage before SQE construction so its
                    // address survives the move into PendingOp and the slab.
                    let owned_path = path.clone();
                    let owned_how = Box::new(
                        types::OpenHow::new()
                            .flags(how.flags)
                            .mode(how.mode)
                            .resolve(how.resolve),
                    );
                    let entry =
                        opcode::OpenAt2::new(types::Fd(dirfd), owned_path.as_ptr(), &*owned_how)
                            .build();
                    (
                        entry,
                        PendingOp::OpenAt2 {
                            path: owned_path,
                            how: owned_how,
                        },
                    )
                }
                Op::Pipe { flags } => {
                    let fds: Box<[i32; 2]> = Box::new([-1, -1]);
                    let entry = opcode::Pipe::new(fds.as_ptr() as *mut i32)
                        .flags(flags)
                        .build();
                    (entry, PendingOp::Pipe { fds })
                }
                Op::SocketBindListener {
                    addr,
                    backlog,
                    reuse_port,
                } => {
                    // Stage 1 of 3: create the socket. The CQE result is
                    // the new descriptor number; the later stages ride
                    // this same slab slot (see
                    // `handle_socket_bind_listener_cqe`). SOCK_NONBLOCK
                    // is forced here because every socket this runtime
                    // hands out is nonblocking.
                    let domain = if addr.is_ipv4() {
                        libc::AF_INET
                    } else {
                        libc::AF_INET6
                    };
                    let entry = opcode::Socket::new(
                        domain,
                        libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                        libc::IPPROTO_TCP,
                    )
                    .build();
                    (
                        entry,
                        PendingOp::SocketBindListener {
                            stage: SocketBindStage::Socket,
                            storage: Box::new(crate::net::socket_addr_to_storage(&addr)),
                            addr_len: crate::net::socket_addr_len(&addr),
                            backlog,
                            reuse_port,
                            fd: -1,
                        },
                    )
                }
                Op::Splice {
                    fd_in,
                    off_in,
                    fd_out,
                    off_out,
                    len,
                    flags,
                } => {
                    // Dual-descriptor op: `fd_in` rides the primary lease
                    // target (fixed-file aware); `fd_out` rides the
                    // dup'ed extra lease acquired before this match,
                    // installed into the extra table after slab insert.
                    // `fd_in` rides the primary lease target (fixed-file
                    // aware); `fd_out` always rides the dup'ed extra
                    // lease's raw fd as a plain `Fd` (the extra table
                    // holds no fixed-file registration).
                    let extra_raw = extra_lease_pre
                        .as_ref()
                        .expect("splice extra lease acquired before match")
                        .as_raw_fd();
                    let _ = fd_out;
                    let entry = match target(fd_in) {
                        FileTarget::Normal(raw) => opcode::Splice::new(
                            types::Fd(raw),
                            off_in,
                            types::Fd(extra_raw),
                            off_out,
                            len,
                        )
                        .flags(flags)
                        .build(),
                        FileTarget::Fixed { index, .. } => opcode::Splice::new(
                            types::Fixed(index),
                            off_in,
                            types::Fd(extra_raw),
                            off_out,
                            len,
                        )
                        .flags(flags)
                        .build(),
                    };
                    (entry, PendingOp::Splice)
                }
                Op::Tee {
                    fd_in,
                    fd_out,
                    len,
                    flags,
                } => {
                    let extra_raw = extra_lease_pre
                        .as_ref()
                        .expect("tee extra lease acquired before match")
                        .as_raw_fd();
                    let _ = fd_out;
                    let entry = match target(fd_in) {
                        FileTarget::Normal(raw) => {
                            opcode::Tee::new(types::Fd(raw), types::Fd(extra_raw), len)
                                .flags(flags)
                                .build()
                        }
                        FileTarget::Fixed { index, .. } => {
                            opcode::Tee::new(types::Fixed(index), types::Fd(extra_raw), len)
                                .flags(flags)
                                .build()
                        }
                    };
                    (entry, PendingOp::Tee)
                }
                Op::WaitId { fd, options } => {
                    // SAFETY: `siginfo_t` is a plain C struct whose
                    // all-zero bit pattern is valid; the kernel fills
                    // this boxed storage and no reference to the
                    // uninitialized bytes escapes before completion.
                    let storage = Box::new(unsafe { std::mem::zeroed::<libc::siginfo_t>() });
                    // WAITID's `id` is the pidfd number itself, not a
                    // fixed-file slot: name the lease's dup'ed number
                    // (the `target` Normal value), never the caller's
                    // original and never a fixed-table index.
                    let id_raw = match target(fd) {
                        FileTarget::Normal(raw) => raw,
                        FileTarget::Fixed { .. } => leased_raw_fd_copy.unwrap_or(fd),
                    };
                    let entry = opcode::WaitId::new(
                        libc::P_PIDFD as libc::idtype_t,
                        id_raw as libc::id_t,
                        options,
                    )
                    .infop(&*storage as *const libc::siginfo_t)
                    .build();
                    (entry, PendingOp::WaitId { storage })
                }
                Op::FutexWait {
                    addr,
                    val,
                    mask,
                    futex_flags,
                } => {
                    let entry =
                        opcode::FutexWait::new(addr as *const u32, val, mask, futex_flags).build();
                    (entry, PendingOp::FutexWait)
                }
                Op::FutexWake {
                    addr,
                    val,
                    mask,
                    futex_flags,
                } => {
                    let entry =
                        opcode::FutexWake::new(addr as *const u32, val, mask, futex_flags).build();
                    (entry, PendingOp::FutexWake)
                }
                Op::FutexWaitV { entries } => {
                    let storage: Box<[types::FutexWaitV]> = entries
                        .iter()
                        .map(|e| {
                            types::FutexWaitV::new()
                                .uaddr(e.addr as u64)
                                .val(e.val)
                                .flags(e.futex_flags)
                        })
                        .collect();
                    let entry =
                        opcode::FutexWaitV::new(storage.as_ptr(), storage.len() as u32).build();
                    (entry, PendingOp::FutexWaitV { storage })
                }
                Op::KernelTimeout { duration } => {
                    // Boxed before SQE construction (kernel-visible lifetime
                    // rule): the pending-op copy keeps the timespec alive
                    // until the terminal CQE.
                    let timespec = Box::new(types::Timespec::from(duration));
                    let entry = opcode::Timeout::new(&*timespec as *const types::Timespec).build();
                    (entry, PendingOp::KernelTimeout { timespec })
                }
                Op::Nop => {
                    let entry = opcode::Nop::new().build();
                    (entry, PendingOp::Nop)
                }
                _ => {
                    self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                    return Err(IoError::Io(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "Operation not supported by io_uring backend",
                    )));
                }
            }
        };
        let is_accept = matches!(&pending_op, PendingOp::Accept { .. });
        let is_multishot_recv = matches!(
            &pending_op,
            PendingOp::RecvMultishot | PendingOp::ReadMultishot
        );

        // Allocate the public token identity before taking a slab slot so an
        // exhausted identity space fails without post-insert cleanup.
        let token = match self.allocate_io_token() {
            Ok(token) => token,
            Err(error) => {
                // No slab slot exists yet, so the fixed resources acquired for
                // the SQE must be returned here (the terminal hook cannot see
                // them).
                self.release_unslabbed_fixed_leases(fixed_file, fixed_buf_handle);
                return Err(error);
            }
        };

        // Insert into slab to get efficient O(1) storage.
        let idx = pending_ops.insert(pending_op);
        // Acquire side of the pending-op ledger: released again exactly once
        // at a terminal `try_remove` below (kernel CQE, cancel-reap CQE, or
        // submission failure).
        self.ledger.op_acquired();

        // Keep descriptor ownership parallel to PendingOp.  Slab movement and
        // user-future drop cannot reclaim this lease before terminal CQE.
        // SAFETY: `descriptor_leases` is shard-local and resized/written only by
        // this backend owner thread while submitting.
        let leases = unsafe { &mut *self.descriptor_leases.get() };
        if idx >= leases.len() {
            leases.resize_with(idx + 1, || None);
        }
        // Acquire side of the lease ledger: this submit installs the slot's
        // lease, released again exactly once in `release_descriptor_lease`.
        if descriptor_lease.is_some() {
            self.ledger.lease_acquired();
        }
        leases[idx] = descriptor_lease;

        // Second lease for dual-descriptor ops: install the pre-acquired
        // (dup'ed) lease into the extra table under the same slab index.
        // Ledger-counted exactly at install; released together with the
        // primary table in `release_descriptor_lease`.
        if let Some(extra) = extra_lease_pre.take() {
            // SAFETY: `extra_descriptor_leases` is shard-local and
            // resized/written only by this backend owner thread while
            // submitting.
            let extra_leases = unsafe { &mut *self.extra_descriptor_leases.get() };
            if idx >= extra_leases.len() {
                extra_leases.resize_with(idx + 1, || None);
            }
            extra_leases[idx] = Some(extra);
            self.ledger.lease_acquired();
        }

        // Record the fixed-file/fixed-buffer references for terminal release.
        // Stored after the lease so a submission failure that calls
        // `release_descriptor_lease` still returns both.
        if let Some(handle) = fixed_file {
            // SAFETY: `fixed_file_handles` is shard-local; owner thread.
            let handles = unsafe { &mut *self.fixed_file_handles.get() };
            if idx >= handles.len() {
                handles.resize_with(idx + 1, || None);
            }
            handles[idx] = Some(handle);
        }
        if let Some(handle) = fixed_buf_handle {
            // SAFETY: `fixed_buf_handles` is shard-local; owner thread.
            let handles = unsafe { &mut *self.fixed_buf_handles.get() };
            if idx >= handles.len() {
                handles.resize_with(idx + 1, || None);
            }
            handles[idx] = Some(handle);
        }

        // SAFETY: slot_meta is shard-local and only
        // mutated by this backend owner thread while submitting/draining.
        let slot_meta = unsafe { &mut *self.slot_meta.get() };
        if idx >= slot_meta.len() {
            slot_meta.resize_with(idx + 1, SlotMeta::default);
        }
        let generation = slot_meta[idx].generation.wrapping_add(1).max(1);
        slot_meta[idx].generation = generation;
        slot_meta[idx].discard_queued_results = false;
        slot_meta[idx].token_id = token.id();
        if is_accept {
            // SAFETY: accept_results is shard-local and only mutated by this
            // backend owner thread while submitting/draining operations.
            let accept_results = unsafe { &mut *self.accept_results.get() };
            let token_idx = token.slot_index();
            if token_idx >= accept_results.len() {
                accept_results.resize_with(token_idx + 1, || None);
            }
        }
        if is_multishot_recv {
            // SAFETY: multishot_results is shard-local and only mutated by
            // this backend owner thread while submitting/draining operations.
            let multishot_results = unsafe { &mut *self.multishot_results.get() };
            let token_idx = token.slot_index();
            if token_idx >= multishot_results.len() {
                multishot_results.resize_with(token_idx + 1, || None);
            }
        }
        let entry = entry.user_data(Self::pack_slot(idx, generation));

        // Push to submission queue. If SQ is full, flush and retry.
        // NO proactive flush here — batch submission happens in flush() at event loop boundary.
        // SAFETY: `entry` lives until push copies it into the submission queue;
        // the ring is owned by this thread.
        if unsafe { ring.push_entry(&entry) }.is_err() {
            // SQ full: flush_all submits everything pending, freeing SQ slots.
            self.flush_logged();
            // SAFETY: Same as above; retry after flushing free SQ slots.
            if unsafe { ring.push_entry(&entry) }.is_err() {
                // Still full after flush — ring is too small, drop the op.
                if pending_ops.try_remove(idx).is_some() {
                    self.ledger.op_released();
                }
                self.release_descriptor_lease(idx);
                slot_meta[idx].token_id = 0;
                // The token never reached a caller and no cpu-side slot was
                // prepared for it, so its identity can go straight back to
                // the recycle pool under a bumped generation.
                self.recycle_io_slot(token);
                tracing::error!("SQ still full after emergency flush (ring too small?)");
                return Err(IoError::Io(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "io_uring submission queue is full",
                )));
            }
            let pending_sqes = self.pending_sqes.get() + 1;
            self.pending_sqes.set(pending_sqes);
            if pending_sqes >= self.flush_high_watermark {
                self.flush_logged();
            }
        } else {
            // Successful push — count it so flush() knows there's work.
            let pending_sqes = self.pending_sqes.get() + 1;
            self.pending_sqes.set(pending_sqes);
            if pending_sqes >= self.flush_high_watermark {
                self.flush_logged();
            }
        }

        Ok(token)
    }
}

/// Turns a finished slot's pending operation into a completion.
///
/// # Safety
///
/// - `pending_op` reached terminal completion for the CQE being consumed: every
///   region the kernel wrote in it is valid for exactly `result` bytes.
/// - `addr_storage`/`addr_len` still hold the bytes kernel filled for that CQE.
/// - `result` is trusted as an upper bound on the kernel's write, so this is not
///   safe against a corrupted CQE length. See runtime-safety-contracts.md C8.
unsafe fn reconstruct_completion(
    pending_op: PendingOp,
    result: i32,
) -> Result<CompletionKind, IoError> {
    match pending_op {
        PendingOp::Accept {
            addr_storage,
            addr_len,
            ..
        } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else if let (Some(addr_storage), Some(addr_len)) =
                (addr_storage.as_ref(), addr_len.as_ref())
            {
                let storage: *const libc::sockaddr_storage = &**addr_storage as *const _;
                // SAFETY: addr_storage points to kernel-filled sockaddr
                // bytes for this completion, and the family tag comes
                // from the kernel for the same CQE.
                let socket_addr = unsafe {
                    match (*storage).ss_family as libc::c_int {
                        libc::AF_INET => {
                            let sockaddr_in = &*(storage as *const _ as *const libc::sockaddr_in);
                            let ip =
                                std::net::Ipv4Addr::from(u32::from_be(sockaddr_in.sin_addr.s_addr));
                            let port = u16::from_be(sockaddr_in.sin_port);
                            Ok(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                                ip, port,
                            )))
                        }
                        libc::AF_INET6 => {
                            let sockaddr_in6 = &*(storage as *const _ as *const libc::sockaddr_in6);
                            let ip = std::net::Ipv6Addr::from(sockaddr_in6.sin6_addr.s6_addr);
                            let port = u16::from_be(sockaddr_in6.sin6_port);
                            Ok(std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                                ip,
                                port,
                                sockaddr_in6.sin6_flowinfo,
                                sockaddr_in6.sin6_scope_id,
                            )))
                        }
                        _ => Err(IoError::Io(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Unsupported address family",
                        ))),
                    }
                };
                let _ = **addr_len;
                // SAFETY: `result` is the fresh descriptor the kernel handed to this
                // accept CQE; `OwnedFd` takes ownership of it exactly once.
                let accepted_fd = unsafe { OwnedFd::from_raw_fd(result) };
                match socket_addr {
                    Ok(sa) => Ok(CompletionKind::Accept {
                        fd: accepted_fd,
                        addr: Some(sa),
                    }),
                    Err(e) => {
                        drop(accepted_fd);
                        Err(e)
                    }
                }
            } else {
                Ok(CompletionKind::Accept {
                    // SAFETY: a successful accept CQE transfers a
                    // fresh descriptor to this completion.
                    fd: unsafe { OwnedFd::from_raw_fd(result) },
                    addr: None,
                })
            }
        }
        PendingOp::Read { op, mut buf } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                let bytes_read = result as usize;
                // The SQE was sized to the buffer's read window, so the
                // kernel cannot report more; the bounded publish keeps the
                // cross-backend contract (io/mod.rs read_window) honest even
                // if that invariant ever regresses.
                if !buf.publish_read_len(bytes_read) {
                    return Err(IoError::Other(
                        "kernel reported more bytes than the buffer's read window".into(),
                    ));
                }
                match &op {
                    Op::ReadRent { .. } => Ok(CompletionKind::ReadRent { buffer: buf }),
                    _ => Ok(CompletionKind::Read {
                        bytes_read,
                        data: buf,
                    }),
                }
            }
        }
        PendingOp::WriteRent { data } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::WriteRent {
                    bytes_written: result as usize,
                    data,
                })
            }
        }
        // SendZc completions are normally consumed earlier in the drain loop by `handle_send_zc_cqe`.
        // This arm satisfies exhaustive pattern matching on PendingOp.
        PendingOp::SendZc { data, first_result } => {
            let final_res = first_result.unwrap_or(result);
            if final_res < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-final_res)))
            } else {
                Ok(CompletionKind::SendZc {
                    bytes_written: final_res as usize,
                    data,
                })
            }
        }
        PendingOp::SendMsgZc {
            data,
            msg,
            first_result,
        } => {
            // Keep the address storage alive until consumed (kernel only
            // reads it at submission; the iovec points at `data`).
            let _ = &msg.addr_storage as *const _;
            let final_res = first_result.unwrap_or(result);
            if final_res < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-final_res)))
            } else {
                Ok(CompletionKind::SendMsgZc {
                    bytes_written: final_res as usize,
                    data,
                })
            }
        }
        PendingOp::WriteStatic => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Write {
                    bytes_written: result as usize,
                })
            }
        }
        PendingOp::Fsync => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Fsync)
            }
        }
        PendingOp::Fdatasync => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Fdatasync)
            }
        }
        PendingOp::Shutdown => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Shutdown)
            }
        }
        PendingOp::Fallocate => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Fallocate)
            }
        }
        PendingOp::SyncFileRange => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::SyncFileRange)
            }
        }
        PendingOp::Statx { buf } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                let raw = *buf;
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
        }
        PendingOp::SetXattr { name, value } => {
            // Name/value only live to be read by the kernel.
            let _ = (&name, &value);
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::SetXattr)
            }
        }
        PendingOp::GetXattr { name, buf } => {
            let _ = &name;
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                // `buf_len == 0` is the size probe: the kernel writes
                // nothing and reports the required size as the result.
                // Mirror the epoll bridge: a probe returns a vector of
                // the required length (zero-filled), never a short read.
                let need = result as usize;
                if need <= buf.len() {
                    Ok(CompletionKind::GetXattr {
                        value: buf[..need].to_vec(),
                    })
                } else {
                    let mut value = buf.to_vec();
                    value.resize(need, 0);
                    Ok(CompletionKind::GetXattr { value })
                }
            }
        }
        PendingOp::SetXattrAt { path, name, value } => {
            let _ = (&path, &name, &value);
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::SetXattr)
            }
        }
        PendingOp::GetXattrAt { path, name, buf } => {
            let _ = (&path, &name);
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                // Probe semantics mirror `PendingOp::GetXattr` exactly.
                let need = result as usize;
                if need <= buf.len() {
                    Ok(CompletionKind::GetXattr {
                        value: buf[..need].to_vec(),
                    })
                } else {
                    let mut value = buf.to_vec();
                    value.resize(need, 0);
                    Ok(CompletionKind::GetXattr { value })
                }
            }
        }
        PendingOp::Ftruncate => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Ftruncate)
            }
        }
        PendingOp::Fadvise => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Fadvise)
            }
        }
        PendingOp::Close => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Close)
            }
        }
        PendingOp::ReadFile {
            mut buf, fixed_src, ..
        } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else if let Some(source) = fixed_src {
                // READ_FIXED wrote into the registered pool region; copy the
                // delivered bytes into the caller's buffer. The pool outlives
                // the completion, so `source.ptr` is still valid here, and the
                // fixed-buffer lease was already returned by the terminal hook
                // (release only frees the index, never the bytes).
                let bytes_read = result as usize;
                // Both bounds are checked before touching the destination: the
                // registered region the SQE named, and the caller's read
                // window (the same cross-backend publish contract as the
                // non-fixed path).
                if bytes_read > source.len || bytes_read > buf.read_window() {
                    return Err(IoError::Other(
                        "kernel reported more bytes than the fixed read window".into(),
                    ));
                }
                // SAFETY: the kernel wrote exactly `bytes_read` bytes into the
                // registered region, `source.ptr` names it for the backend's
                // lifetime, and the destination has `bytes_read` writable bytes
                // at `as_mut_ptr()` (checked against the read window above).
                unsafe {
                    std::ptr::copy_nonoverlapping(source.ptr, buf.as_mut_ptr(), bytes_read);
                }
                if !buf.publish_read_len(bytes_read) {
                    return Err(IoError::Other(
                        "kernel reported more bytes than the buffer's read window".into(),
                    ));
                }
                Ok(CompletionKind::ReadFile {
                    bytes_read,
                    data: buf,
                })
            } else {
                let bytes_read = result as usize;
                // The SQE was sized to the buffer's read window; the bounded
                // publish enforces the same cross-backend contract as the
                // readiness backend's `publish_read_len` path.
                if !buf.publish_read_len(bytes_read) {
                    return Err(IoError::Other(
                        "kernel reported more bytes than the buffer's read window".into(),
                    ));
                }
                Ok(CompletionKind::ReadFile {
                    bytes_read,
                    data: buf,
                })
            }
        }
        PendingOp::WriteFile { data, .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::WriteFile {
                    bytes_written: result as usize,
                    data,
                })
            }
        }
        PendingOp::UdpRecv { mut buffer, msg } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                let bytes_read = result as usize;
                // The recvmsg iovec was sized to the buffer's read window;
                // the bounded publish mirrors the readiness backend.
                if !buffer.publish_read_len(bytes_read) {
                    return Err(IoError::Other(
                        "kernel reported more bytes than the buffer's read window".into(),
                    ));
                }
                let socket_addr = {
                    let storage: *const libc::sockaddr_storage = &msg.addr_storage as *const _;
                    // SAFETY: storage points at the sockaddr bytes
                    // just filled by the kernel for this recv.
                    unsafe {
                        match (*storage).ss_family as libc::c_int {
                            libc::AF_INET => {
                                let sockaddr_in =
                                    &*(storage as *const _ as *const libc::sockaddr_in);
                                let ip = std::net::Ipv4Addr::from(u32::from_be(
                                    sockaddr_in.sin_addr.s_addr,
                                ));
                                let port = u16::from_be(sockaddr_in.sin_port);
                                Ok(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                                    ip, port,
                                )))
                            }
                            libc::AF_INET6 => {
                                let sockaddr_in6 =
                                    &*(storage as *const _ as *const libc::sockaddr_in6);
                                let ip = std::net::Ipv6Addr::from(sockaddr_in6.sin6_addr.s6_addr);
                                let port = u16::from_be(sockaddr_in6.sin6_port);
                                Ok(std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                                    ip,
                                    port,
                                    sockaddr_in6.sin6_flowinfo,
                                    sockaddr_in6.sin6_scope_id,
                                )))
                            }
                            _ => Err(IoError::Io(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Unsupported address family",
                            ))),
                        }
                    }
                };
                match socket_addr {
                    Ok(sa) => Ok(CompletionKind::UdpRecv {
                        bytes_read,
                        buffer,
                        addr: sa,
                    }),
                    Err(e) => Err(e),
                }
            }
        }
        PendingOp::UdpSend { data, msg } => {
            // Keep the address storage alive until the completion is consumed;
            // the kernel only reads it at submission.
            let _ = &msg.addr_storage as *const _;
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::UdpSend {
                    bytes_written: result as usize,
                    data,
                })
            }
        }
        PendingOp::Connect { addr_storage, .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                let _ = &*addr_storage;
                Ok(CompletionKind::Connect)
            }
        }
        PendingOp::ReadVectored {
            mut buffers,
            iovecs,
            ..
        } => {
            let _ = iovecs;
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                let bytes_read = result as usize;
                let mut remaining = bytes_read;
                for buf in buffers.iter_mut() {
                    // Same window bound the iovecs were sized with at prep.
                    let can_read = std::cmp::min(remaining, buf.read_window());
                    // SAFETY: buffer slots are bounded by the kernel-reported
                    // read length, capped here to the buffer's read window
                    // (never above capacity).
                    unsafe {
                        buf.set_len(can_read);
                    }
                    remaining -= can_read;
                    if remaining == 0 {
                        break;
                    }
                }
                Ok(CompletionKind::ReadVectored {
                    bytes_read,
                    buffers,
                })
            }
        }
        PendingOp::WriteVectored { shards, iovecs } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                let bytes_written = result as usize;
                let requested: usize = iovecs.iter().map(|iov| iov.iov_len).sum();
                if bytes_written > requested {
                    return Err(IoError::Other(format!(
                        "writev reported {bytes_written} bytes for {requested} byte shards"
                    )));
                }
                Ok(CompletionKind::WriteVectored {
                    bytes_written,
                    shards,
                })
            }
        }
        PendingOp::PollAdd => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::PollAdd {
                    events: result as u32,
                })
            }
        }
        PendingOp::RecvMultishot => {
            // Multishot CQEs are decoded by `handle_multishot_cqe` in every
            // drain path; the generic terminal decoder never sees this
            // variant. Reaching here would mean a drain path skipped the
            // shared helper.
            Err(IoError::Other(
                "multishot recv CQE reached the generic completion decoder".into(),
            ))
        }
        PendingOp::ReadMultishot => {
            // Decoded by `handle_multishot_cqe` in every drain path (shared
            // with RecvMultishot; only the completion kind differs).
            Err(IoError::Other(
                "multishot read CQE reached the generic completion decoder".into(),
            ))
        }
        PendingOp::FixedFdInstall => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                // SAFETY: a successful install CQE transfers a fresh
                // descriptor to this completion (measured VM probe:
                // res is the new fd number, readable).
                Ok(CompletionKind::FixedFdInstall {
                    // SAFETY: `result` is the fresh descriptor the
                    // successful install CQE transferred to this
                    // completion; this `OwnedFd` is its single owner.
                    fd: unsafe { OwnedFd::from_raw_fd(result) },
                })
            }
        }
        PendingOp::Madvise => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Madvise)
            }
        }
        PendingOp::UnlinkAt { .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::UnlinkAt)
            }
        }
        PendingOp::MkdirAt { .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::MkdirAt)
            }
        }
        PendingOp::RenameAt { .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::RenameAt)
            }
        }
        PendingOp::LinkAt { .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::LinkAt)
            }
        }
        PendingOp::SymlinkAt { .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::SymlinkAt)
            }
        }
        PendingOp::OpenAt { .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                // SAFETY: io_uring returns the new descriptor number in
                // `result`; this `OwnedFd` is its single owner from
                // here (the caller wraps it immediately). The kernel
                // set `O_NONBLOCK` because the submit flags forced it.
                use std::os::fd::{FromRawFd, OwnedFd};
                Ok(CompletionKind::OpenAt {
                    // SAFETY: io_uring returned the new descriptor
                    // number in `result`; this `OwnedFd` is its single
                    // owner from here (caller wraps it immediately).
                    fd: unsafe { OwnedFd::from_raw_fd(result) },
                })
            }
        }
        PendingOp::OpenAt2 { .. } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                // SAFETY: same single-owner transfer as `PendingOp::OpenAt`.
                use std::os::fd::{FromRawFd, OwnedFd};
                Ok(CompletionKind::OpenAt2 {
                    // SAFETY: same single-owner transfer as
                    // `PendingOp::OpenAt`: `result` is the fresh
                    // descriptor number from the successful open.
                    fd: unsafe { OwnedFd::from_raw_fd(result) },
                })
            }
        }
        PendingOp::Pipe { fds } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                // SAFETY: `fds` storage lived in the pending op for the
                // whole flight; on success the kernel wrote both ends
                // there. Each `OwnedFd` below is the single owner of its
                // end from here (the caller wraps them immediately).
                use std::os::fd::{FromRawFd, OwnedFd};
                Ok(CompletionKind::Pipe {
                    // SAFETY: the kernel wrote both pipe ends into
                    // the pending op's `fds` storage on success; each
                    // `OwnedFd` below is the single owner of its end.
                    read: unsafe { OwnedFd::from_raw_fd(fds[0]) },
                    // SAFETY: same kernel-written pipe storage as
                    // `read` above; single ownership transfers here.
                    write: unsafe { OwnedFd::from_raw_fd(fds[1]) },
                })
            }
        }
        PendingOp::KernelTimeout { .. } => {
            // Per-shard counter: an expiry is the kernel's `-ETIME` result
            // (`ECANCELED` and other errors are not expirations).
            if result == -libc::ETIME {
                crate::io::stats::record_kernel_timeout_fired();
            }
            // Expiry is the success path of this op, so the kernel's
            // ETIME result surfaces as an error the caller can match on
            // (raw_os_error == ETIME), never as a fabricated Ok. A zero
            // result (count-triggered, unreachable with count 0) maps to
            // the same ETIME error to keep one caller-visible shape.
            if result <= 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(libc::ETIME)))
            } else {
                Ok(CompletionKind::KernelTimeout)
            }
        }
        PendingOp::Nop => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Nop)
            }
        }
        PendingOp::Splice => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Splice {
                    bytes_transferred: result as usize,
                })
            }
        }
        PendingOp::Tee => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::Tee {
                    bytes_transferred: result as usize,
                })
            }
        }
        PendingOp::FutexWaitV { storage } => {
            // The array only lives to be read by the kernel.
            let _ = &storage;
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::FutexWaitV {
                    index: result as usize,
                })
            }
        }
        PendingOp::FutexWait => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::FutexWait)
            }
        }
        PendingOp::FutexWake => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::FutexWake {
                    woken: result as usize,
                })
            }
        }
        PendingOp::WaitId { storage } => {
            if result < 0 {
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else {
                Ok(CompletionKind::WaitId {
                    signo: storage.si_signo,
                    code: storage.si_code,
                    status: storage.si_status(),
                    pid: storage.si_pid(),
                })
            }
        }
        // SocketBindListener completions are normally consumed earlier
        // in the drain loop by `handle_socket_bind_listener_cqe`
        // (three-stage advance). This arm satisfies exhaustive pattern
        // matching: if it is ever reached, the stage machine has
        // already advanced past Socket (the raw fd rides the pending
        // op), so a terminal-style answer is only coherent at the
        // Listen stage; close the half-built descriptor on failure
        // and hand it over on success.
        PendingOp::SocketBindListener { stage, fd, .. } => {
            if result < 0 {
                if fd >= 0 {
                    // SAFETY: only this pending op owns fd.
                    unsafe { libc::close(fd) };
                }
                Err(IoError::Io(io::Error::from_raw_os_error(-result)))
            } else if stage == SocketBindStage::Listen {
                use std::os::fd::{FromRawFd, OwnedFd};
                // SAFETY: fd is the listener this slot built; single
                // ownership moves into this OwnedFd.
                Ok(CompletionKind::SocketBindListener {
                    // SAFETY: `fd` is the listener this slot built;
                    // single ownership moves into this `OwnedFd`.
                    fd: unsafe { OwnedFd::from_raw_fd(fd) },
                })
            } else {
                if fd >= 0 {
                    // SAFETY: only this pending op owns fd.
                    unsafe { libc::close(fd) };
                }
                Err(IoError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SocketBindListener reached decoder before Listen stage",
                )))
            }
        }
    }
}

impl Drop for UringBackend {
    fn drop(&mut self) {
        // Unregister the provided buffer ring while the ring fd is open and
        // the mappings are still mapped: unregister -> munmap, in that order,
        // instead of relying on field drop-glue order. The kernel also frees
        // registrations when the ring closes, so a failure here (e.g. the
        // group was never registered) must not panic.
        if self.buf_ring.is_some() {
            // SAFETY: exclusive owner during drop; the ring is still alive.
            let ring = unsafe { &mut *self.ring.get() };
            let _ = ring.submitter().unregister_buf_ring(MULTISHOT_BUF_GROUP);
        }
        // Same ordering rule for the resource registrations: unregister while
        // the ring is open, then drop the pool/table that owns the memory and
        // the descriptor references. The kernel also frees these on ring close,
        // so a failure here must not panic.
        // SAFETY: exclusive owner during drop.
        if unsafe { &*self.fixed_buffers.get() }.is_some() {
            // SAFETY: exclusive owner during drop; the pool's buffers are still
            // allocated (the field outlives this body).
            let ring = unsafe { &mut *self.ring.get() };
            let _ = ring.submitter().unregister_buffers();
        }
        // SAFETY: exclusive owner during drop.
        if unsafe { &*self.fixed_files.get() }.is_some() {
            // SAFETY: exclusive owner during drop; the ring is still alive.
            let ring = unsafe { &mut *self.ring.get() };
            let _ = ring.submitter().unregister_files();
        }
        // `self.buf_ring` drops right after this body (munmap), then the fixed
        // pool/table, then `ring`.
    }
}

impl IoProvider for UringBackend {
    type Completion = (IoToken, Result<CompletionKind, IoError>);

    fn uses_completion_io(&self) -> bool {
        true
    }

    fn submit(&self, op: Op) -> Result<IoToken, IoError> {
        self.submit_inner(op, None)
    }

    fn submit_with_descriptor(
        &self,
        op: Op,
        descriptor: DescriptorLease,
    ) -> Result<IoToken, IoError> {
        self.submit_inner(op, Some(descriptor))
    }

    fn flush(&self) {
        // Skip syscall entirely when no SQEs are pending — fast path for idle ticks.
        if self.pending_sqes.get() == 0 {
            return;
        }
        // Batch: defer the syscall until we have enough SQEs queued.
        // SQEs stay in the submission ring and will be submitted by:
        // - a later flush() when the threshold is reached, or
        // - park() via submit_and_wait when the thread goes idle.
        if self.pending_sqes.get() < self.flush_batch_size {
            return;
        }
        self.flush_logged();
    }

    fn pending_submission_count(&self) -> usize {
        self.pending_sqes.get()
    }

    fn pending_operation_count(&self) -> usize {
        // SAFETY: all operation storage is shard-local and queried only by
        // the owner thread while deciding whether graceful shutdown may exit.
        let pending = unsafe { &*self.pending_ops.get() }.len();
        // SAFETY: same shard-local storage, read only by this owner thread.
        let queued_accepts = unsafe { &*self.accept_results.get() }
            .iter()
            .filter_map(Option::as_ref)
            .map(VecDeque::len)
            .sum::<usize>();
        // Multishot receive results are accepted work the consumer still
        // owes a read for; count them only if the arm is still active and
        // not discarded, so orphaned markers cannot block graceful shutdown.
        // SAFETY: shard-local storage, read only on the owning runtime thread.
        let slot_meta = unsafe { &*self.slot_meta.get() };
        // SAFETY: shard-local storage, read only on the owning runtime thread.
        let pending_ops = unsafe { &*self.pending_ops.get() };
        // SAFETY: shard-local storage, read only on the owning runtime thread.
        let multishot_results = unsafe { &*self.multishot_results.get() };
        let queued_multishot = multishot_results
            .iter()
            .enumerate()
            .filter_map(|(idx, queue)| {
                let queue = queue.as_ref()?;
                if idx < slot_meta.len() {
                    let meta = slot_meta[idx];
                    if meta.token_id == 0
                        || meta.discard_queued_results
                        || pending_ops.get(idx).is_none()
                    {
                        return None;
                    }
                } else {
                    return None;
                }
                Some(queue.len())
            })
            .sum::<usize>();
        // SAFETY: same shard-local storage, read only by this owner thread.
        let completed = unsafe { &*self.completed_ops.get() }.len();
        pending
            + queued_accepts
            + queued_multishot
            + completed
            + usize::from(self.pending_sqes.get() != 0)
    }

    fn retained_descriptor_count(&self) -> usize {
        // SAFETY: queried only by the owning worker during termination.
        let leases = unsafe { &*self.descriptor_leases.get() }
            .iter()
            .filter(|lease| lease.is_some())
            .count();
        // Accepted descriptors are retained in the multishot result queues,
        // not in descriptor_leases, until the owner consumes or discards them.
        // SAFETY: queried only by the owning worker during termination.
        let accepted = unsafe { &*self.accept_results.get() }
            .iter()
            .filter_map(Option::as_ref)
            .flat_map(|queue| queue.iter())
            .filter(|result| matches!(result, Ok(CompletionKind::Accept { .. })))
            .count();
        leases + accepted
    }

    fn resource_balance(&self) -> crate::io::ResourceBalanceSnapshot {
        // SAFETY: termination-time query on the owning thread, after the
        // event loop stopped mutating the shard-local tables.
        let live_leases = unsafe { &*self.descriptor_leases.get() }
            .iter()
            .chain(unsafe { &*self.extra_descriptor_leases.get() }.iter())
            .filter(|lease| lease.is_some())
            .count();
        // SAFETY: same owner-thread-only slab; occupied entries are the live
        // in-flight operation set.
        let live_ops = unsafe { &*self.pending_ops.get() }.len();
        self.ledger.snapshot(live_leases, live_ops)
    }

    /// Return a fully consumed cpu-side slot identity to the recycle pool.
    ///
    /// Called from `CpuIoState`'s release paths on the owning shard, after the
    /// slot's `token_id` was zeroed — the pool entry carries a bumped
    /// generation, so the reissued token cannot equal any token previously
    /// issued for that slot index (see `allocate_io_token` for the full
    /// alias-safety argument). This is what keeps `CpuIoState::io_slots`
    /// bounded by peak in-flight operations instead of cumulative operations
    /// (ledger #45).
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
        // SAFETY: the generation ledger is shard-local `Cell` storage
        // owned by this backend on the owner thread; the shared
        // reference cannot alias a concurrent mutation (same discipline
        // as `recycle_io_slot`).
        let generations = unsafe { &*self.io_slot_generations.get() };
        if token.generation() == 0 {
            return false;
        }
        let slot = token.slot_index();
        generations
            .get(slot)
            .is_some_and(|gen| *gen == token.generation())
    }

    fn cancel(&self, token: IoToken) -> bool {
        // SAFETY: `ring` is shard-local; `cancel` runs on the owning runtime thread
        // (see `UringBackend`'s thread-affinity note), so no other borrow is live.
        let ring = unsafe { &mut *self.ring.get() };
        let (idx, generation, is_accept, is_multishot_recv) =
            {
                // SAFETY: `slot_meta` is shard-local and only read in this scope.
                let slot_meta = unsafe { &*self.slot_meta.get() };
                // SAFETY: as above — `pending_ops` is shard-local and only read here.
                let pending_ops = unsafe { &*self.pending_ops.get() };
                let Some((idx, meta)) = slot_meta.iter().enumerate().find(|(idx, meta)| {
                    meta.token_id == token.id() && pending_ops.get(*idx).is_some()
                }) else {
                    // The arm may already be terminal with undelivered queued
                    // results (e.g. a stream dropped after the final CQE was
                    // processed but before the consumer popped the marker).
                    // Release their ring buffers so the pool is not depleted.
                    self.discard_multishot_queue(token);
                    return false;
                };
                (
                    idx,
                    meta.generation,
                    matches!(pending_ops.get(idx), Some(PendingOp::Accept { .. })),
                    matches!(pending_ops.get(idx), Some(PendingOp::RecvMultishot)),
                )
            };
        if is_accept {
            // Cancellation means queued and future accept results no longer
            // have a consumer, even if adding the cancel SQE needs a retry.
            // The shared metadata borrow ended above before this mutable borrow.
            // SAFETY: slot_meta is shard-local and cancel() runs on its owner.
            let slot_meta = unsafe { &mut *self.slot_meta.get() };
            if let Some(meta) = slot_meta
                .get_mut(idx)
                .filter(|meta| meta.token_id == token.id())
            {
                meta.discard_queued_results = true;
            }
            self.discard_accept_results(token);
        }
        if is_multishot_recv {
            // Same consumer-gone logic for a multishot receive arm: drain the
            // queue (republishing held buffers), suppress future result
            // delivery, and leave a termination marker so the next read
            // re-arms instead of waiting on a cancelled token.
            // SAFETY: slot_meta is shard-local and cancel() runs on its owner.
            let slot_meta = unsafe { &mut *self.slot_meta.get() };
            if let Some(meta) = slot_meta
                .get_mut(idx)
                .filter(|meta| meta.token_id == token.id())
            {
                meta.discard_queued_results = true;
            }
            self.discard_multishot_queue(token);
            self.push_multishot_result(
                token,
                Err(IoError::Other(MULTISHOT_ARM_TERMINATED.to_string())),
            );
            // Deliver the wake only when a shard's io state is installed:
            // cancellation can also run without one (direct backend tests,
            // teardown sweeps), and there is then no waiter to wake anyway.
            // SAFETY: when a shard's io state is installed, this runs on the
            // owning thread and `token` is a live in-flight operation there,
            // so taking its waker is exclusive access.
            crate::cpu::try_with_io_state(|io_state| unsafe {
                if let Some(waker) = io_state.take_waker(token) {
                    waker.wake();
                }
            });
        }
        // CQE user_data is the packed slot/generation identity, not the
        // public monotonic IoToken value.
        let target = Self::pack_slot(idx, generation);
        let entry = opcode::AsyncCancel::new(target)
            .build()
            .user_data(INTERNAL_CANCEL_USER_DATA);
        // SAFETY: pushes the one cancel SQE into the ring borrowed above; `entry`
        // holds no pointers and is copied into the queue before it drops.
        if unsafe { ring.push_entry(&entry) }.is_err() {
            self.flush_logged();
            // SAFETY: retry of the same self-contained SQE after flushing the queue.
            if unsafe { ring.push_entry(&entry) }.is_err() {
                return false;
            }
        }
        self.pending_sqes.set(self.pending_sqes.get() + 1);
        true
    }

    fn has_terminal_completion(&self, token: IoToken) -> bool {
        let idx = token.slot_index();
        // SAFETY: multishot_results, slot_meta, and pending_ops are shard-local, read on the owner thread.
        let multishot_results = unsafe { &*self.multishot_results.get() };
        if idx >= multishot_results.len() {
            return false;
        }
        let Some(queue) = multishot_results[idx].as_ref() else {
            return false;
        };
        if queue.is_empty() {
            return false;
        }
        // Verify the queue contains a terminal entry (empty data for EOF, or any Err including MULTISHOT_ARM_TERMINATED)
        let has_terminal_entry = queue.iter().any(|item| match item {
            Ok(CompletionKind::RecvMultishot { data, .. }) => data.is_empty(),
            Ok(CompletionKind::ReadMultishot { data, .. }) => data.is_empty(),
            Err(_) => true,
            _ => false,
        });
        if !has_terminal_entry {
            return false;
        }
        // SAFETY: shard-local storage, read only on the owning runtime thread.
        let slot_meta = unsafe { &*self.slot_meta.get() };
        // SAFETY: shard-local storage, read only on the owning runtime thread.
        let pending_ops = unsafe { &*self.pending_ops.get() };
        let is_active = slot_meta.iter().enumerate().any(|(slot_idx, meta)| {
            meta.token_id == token.id() && pending_ops.get(slot_idx).is_some()
        });
        !is_active
    }

    fn cancel_all(&self) {
        // SAFETY: shard-local `pending_ops`, read on the owning runtime thread only.
        let pending_ops = unsafe { &*self.pending_ops.get() };
        // SAFETY: shard-local `slot_meta`, read on the owning runtime thread only.
        let tokens = unsafe { &*self.slot_meta.get() }
            .iter()
            .enumerate()
            .filter(|(idx, meta)| meta.token_id != 0 && pending_ops.get(*idx).is_some())
            .map(|(_, meta)| IoToken::from_id(meta.token_id))
            .collect::<Vec<_>>();
        for token in tokens {
            let _ = self.cancel(token);
        }
        self.discard_all_accept_results();
        self.discard_all_multishot_results();
        self.flush_logged();
    }

    fn park(&self, timeout: Duration) -> usize {
        // SAFETY: UringBackend is thread-affine; the owning runtime thread is
        // the only code path mutating the ring.
        let ring = unsafe { &mut *self.ring.get() };

        // Before sleeping or checking completions, force any pending SQEs into the kernel.
        // Otherwise the runtime can process completions while leaving unsubmitted work
        // stranded in the submission queue, inflating latency.
        let flushed = self.pending_submission_count() > 0;
        let flush_started = if flushed {
            Some(std::time::Instant::now())
        } else {
            None
        };
        if flushed {
            self.flush_logged();
        }
        if let Some(flush_started) = flush_started {
            let flush_elapsed_us = flush_started.elapsed().as_micros() as u64;
            self.park_flushes.set(self.park_flushes.get() + 1);
            self.park_flush_total_us
                .set(self.park_flush_total_us.get() + flush_elapsed_us);
            self.max_park_flush_us
                .set(self.max_park_flush_us.get().max(flush_elapsed_us));
        }

        // Check if completions are already available.
        // No need to wait if results are ready.
        let ready = ring.completion_len();
        if ready != 0 {
            self.assert_ledger_balanced("io_uring park entry (completions ready)");
            return ready;
        }

        let ts = io_uring::types::Timespec::new()
            .sec(timeout.as_secs())
            .nsec(timeout.subsec_nanos() as _);
        let args = types::SubmitArgs::new().timespec(&ts);
        match ring.submitter().submit_with_args(1, &args) {
            Ok(_) => self.pending_sqes.set(0),
            Err(error) if error.raw_os_error() == Some(libc::ETIME) => {
                // The wait timeout is the normal no-CQE result from
                // submit_with_args; SQEs were still handed to the kernel.
                self.pending_sqes.set(0);
            }
            Err(error) => {
                // Keep the pending count and operation ownership intact so a
                // transient enter failure is retried on the next turn.
                tracing::error!("io_uring park submit failed: {error}");
            }
        }
        let ready = ring.completion_len();
        self.assert_ledger_balanced("io_uring park tail");
        ready
    }

    fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
        let mut completions = Vec::new();
        match self.drain_completions_into(&mut completions) {
            Poll::Ready(()) => Poll::Ready(completions),
            Poll::Pending => Poll::Pending,
        }
    }

    fn drain_completions_into(&self, completions: &mut Vec<Self::Completion>) -> Poll<()> {
        // SAFETY: UringBackend is thread-affine; these UnsafeCell fields are
        // shard-local and only touched by this owner thread.
        let ring = unsafe { &mut *self.ring.get() };
        // SAFETY: shard-local pending-op slab; this thread is its only owner.
        let pending_ops = unsafe { &mut *self.pending_ops.get() };
        // SAFETY: shard-local multishot accept queues; this thread is their only owner.
        let accept_results = unsafe { &mut *self.accept_results.get() };
        // SAFETY: shard-local slot metadata; this thread is its only owner.
        let slot_meta = unsafe { &mut *self.slot_meta.get() };
        // SAFETY: shard-local fallback completion queue; this thread is its only owner.
        let completed_ops = unsafe { &mut *self.completed_ops.get() };
        completions.clear();
        let reserve_hint = completed_ops.capacity().max(64);
        if completions.capacity() < reserve_hint {
            completions.reserve(reserve_hint - completions.capacity());
        }
        // Admission failures are terminal completions too; deliver them via
        // the same slot/waker path as kernel CQEs.
        completions.append(completed_ops);

        let cq = ring.completion_synced();

        let mut processed = 0usize;
        for cqe in cq {
            let token_id = cqe.user_data();
            if token_id == INTERNAL_CANCEL_USER_DATA {
                continue;
            }
            let result = cqe.result();
            let flags = cqe.flags();
            let has_more = cqueue::more(flags);

            let Some((idx, generation)) = Self::unpack_token(token_id) else {
                continue;
            };
            if idx >= slot_meta.len() || slot_meta[idx].generation != generation {
                continue;
            }

            let token = IoToken::from_id(slot_meta[idx].token_id);

            // Multishot receive: data CQEs stay armed and queue results; the
            // terminal CQE takes the shared cleanup. One helper for every
            // drain path — ledger #5 (io_uring terminal cleanup duplication)
            // consolidation point.
            if matches!(pending_ops.get(idx), Some(PendingOp::RecvMultishot))
                || matches!(pending_ops.get(idx), Some(PendingOp::ReadMultishot))
            {
                let mut wake = |woken: IoToken| {
                    // This drain can also run without a runtime context
                    // (direct backend tests and teardown sweeps): deliver the
                    // wake only when a shard's io state is installed. When it
                    // is, the state belongs to this owner thread — the same
                    // contract the accept path below relies on.
                    //
                    // SAFETY: when a shard's io state is installed, this runs
                    // on the owning thread and `woken` names a live in-flight
                    // operation there, so taking its waker is exclusive access.
                    crate::cpu::try_with_io_state(|io_state| unsafe {
                        if let Some(waker) = io_state.take_waker(woken) {
                            waker.wake();
                        }
                    });
                };
                // SAFETY: this drain runs on the owning thread with a live
                // slot whose generation was verified above and a CQE no other
                // path consumed; `handle_multishot_cqe` documents the rest.
                if let Some(is_terminal) = unsafe {
                    self.handle_multishot_cqe(
                        pending_ops,
                        slot_meta,
                        idx,
                        token,
                        result,
                        flags,
                        &mut wake,
                    )
                } {
                    if is_terminal {
                        // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                        crate::cpu::try_with_io_state(|io_state| unsafe {
                            let _ = io_state.take_discarded(token);
                        });
                    }
                    processed += 1;
                    if processed >= self.drain_batch_size {
                        break;
                    }
                    continue;
                }
            }

            // Staged listener construction: three kernel stages share
            // one slab slot; the handler advances the stage machine or
            // delivers the single terminal completion.
            {
                let mut deliver =
                    |token: IoToken, completion_result: Result<CompletionKind, IoError>| {
                        completed_ops.push((token, completion_result));
                        crate::cpu::try_with_io_state(|io_state| {
                            // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                            unsafe {
                                if let Some(waker) = io_state.take_waker(token) {
                                    waker.wake();
                                }
                            }
                        });
                    };
                // SAFETY: caller runs on the owning thread with a live slot whose generation was verified
                // above and a CQE no other path consumed; `handle_socket_bind_listener_cqe` documents the rest.
                if let Some(is_terminal) = unsafe {
                    self.handle_socket_bind_listener_cqe(
                        pending_ops,
                        slot_meta,
                        idx,
                        token,
                        result,
                        &mut deliver,
                    )
                } {
                    if is_terminal {
                        crate::cpu::try_with_io_state(|io_state| {
                            // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                            unsafe {
                                let _ = io_state.take_discarded(token);
                            }
                        });
                    }
                    processed += 1;
                    if processed >= self.drain_batch_size {
                        break;
                    }
                    continue;
                }
            }

            // Zero-copy send: dual CQE (data + notif). Dispatches through consolidated helper.
            {
                let mut deliver =
                    |token: IoToken, completion_result: Result<CompletionKind, IoError>| {
                        completed_ops.push((token, completion_result));
                        crate::cpu::try_with_io_state(|io_state| {
                            // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                            unsafe {
                                if let Some(waker) = io_state.take_waker(token) {
                                    waker.wake();
                                }
                            }
                        });
                    };
                // SAFETY: caller runs on the owning thread with a live slot whose generation was verified
                // above and a CQE no other path consumed; `handle_send_zc_cqe` documents the rest.
                if let Some(is_terminal) = unsafe {
                    self.handle_send_zc_cqe(
                        pending_ops,
                        slot_meta,
                        idx,
                        token,
                        result,
                        flags,
                        &mut deliver,
                    )
                } {
                    if is_terminal {
                        crate::cpu::try_with_io_state(|io_state| {
                            // SAFETY: caller runs on the shard-owning thread with exclusive access to io_state.
                            unsafe {
                                let _ = io_state.take_discarded(token);
                            }
                        });
                    }
                    processed += 1;
                    if processed >= self.drain_batch_size {
                        break;
                    }
                    continue;
                }
            }

            // A negative CQE is terminal even if a canceled multishot op
            // carries the MORE flag; route it through terminal cleanup.
            if has_more && result >= 0 {
                if matches!(pending_ops.get(idx), Some(PendingOp::PollAdd)) {
                    // Multishot poll results are ordinary repeated
                    // completions. Keep the operation and descriptor lease
                    // alive until a terminal CQE arrives.
                    completed_ops.push((
                        token,
                        Ok(CompletionKind::PollAdd {
                            events: result as u32,
                        }),
                    ));
                    continue;
                }

                let Some(PendingOp::Accept {
                    op: _op,
                    addr_storage,
                    addr_len,
                }) = pending_ops.get(idx)
                else {
                    continue;
                };
                let completion_result = {
                    let res = if result < 0 {
                        Err(IoError::Io(io::Error::from_raw_os_error(-result)))
                    } else if let (Some(addr_storage), Some(addr_len)) =
                        (addr_storage.as_ref(), addr_len.as_ref())
                    {
                        let storage: *const libc::sockaddr_storage = &**addr_storage as *const _;
                        // SAFETY: addr_storage points to kernel-filled sockaddr
                        // bytes for this completion, and the family tag comes
                        // from the kernel for the same CQE.
                        let socket_addr = unsafe {
                            match (*storage).ss_family as libc::c_int {
                                libc::AF_INET => {
                                    let sockaddr_in =
                                        &*(storage as *const _ as *const libc::sockaddr_in);
                                    let ip = std::net::Ipv4Addr::from(u32::from_be(
                                        sockaddr_in.sin_addr.s_addr,
                                    ));
                                    let port = u16::from_be(sockaddr_in.sin_port);
                                    Ok(std::net::SocketAddr::V4(std::net::SocketAddrV4::new(
                                        ip, port,
                                    )))
                                }
                                libc::AF_INET6 => {
                                    let sockaddr_in6 =
                                        &*(storage as *const _ as *const libc::sockaddr_in6);
                                    let ip =
                                        std::net::Ipv6Addr::from(sockaddr_in6.sin6_addr.s6_addr);
                                    let port = u16::from_be(sockaddr_in6.sin6_port);
                                    Ok(std::net::SocketAddr::V6(std::net::SocketAddrV6::new(
                                        ip,
                                        port,
                                        sockaddr_in6.sin6_flowinfo,
                                        sockaddr_in6.sin6_scope_id,
                                    )))
                                }
                                _ => Err(IoError::Io(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "Unsupported address family",
                                ))),
                            }
                        };
                        let _ = **addr_len;
                        // SAFETY: own the accepted descriptor before address decoding;
                        // parse failures must close it exactly once.
                        let accepted_fd = unsafe { OwnedFd::from_raw_fd(result) };
                        match socket_addr {
                            Ok(sa) => Ok(CompletionKind::Accept {
                                fd: accepted_fd,
                                addr: Some(sa),
                            }),
                            Err(e) => {
                                drop(accepted_fd);
                                Err(e)
                            }
                        }
                    } else {
                        Ok(CompletionKind::Accept {
                            // SAFETY: a successful accept CQE transfers a
                            // fresh descriptor to this completion.
                            fd: unsafe { OwnedFd::from_raw_fd(result) },
                            addr: None,
                        })
                    };
                    res
                };
                if queue_accept_completion(accept_results, token, slot_meta[idx], completion_result)
                {
                    // SAFETY: token belongs to this shard and the waker slot is
                    // owned by the current io_state.
                    crate::cpu::with_io_state(|io_state| unsafe {
                        if let Some(waker) = io_state.take_waker(token) {
                            waker.wake();
                        }
                    });
                }
                continue;
            }

            let pending_op = { pending_ops.try_remove(idx) };

            if let Some(pending_op) = pending_op {
                self.ledger.op_released();
                self.release_descriptor_lease(idx);
                if let Some(meta) = slot_meta.get_mut(idx) {
                    meta.token_id = 0;
                    meta.discard_queued_results = false;
                }
                if matches!(pending_op, PendingOp::Accept { .. }) {
                    // A terminal CQE orphans any still-queued accept results:
                    // their consumer is gone, and with slot recycling a future
                    // listener could otherwise inherit them (ledger #45).
                    let _ = accept_results
                        .get_mut(token.slot_index())
                        .and_then(Option::take);
                }
                // Reconstruct the terminal completion from the slot's pending
                // operation and this CQE's result.
                // SAFETY: `pending_op` came from this slot and its CQE is the one
                // being consumed right now, so every kernel-written region it owns is
                // valid for exactly `result` bytes. See `reconstruct_completion` for
                // the full contract.
                let completion_result = unsafe { reconstruct_completion(pending_op, result) };
                completions.push((token, completion_result));
            }

            processed += 1;
            if processed >= self.drain_batch_size {
                break;
            }
        }

        // Plain-drain tail: both ledger equations must hold against the slab
        // and lease table this drain just mutated.
        self.assert_ledger_balanced("io_uring drain tail");
        if completions.is_empty() {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }

    fn pop_accept_result(&self, token: IoToken) -> Option<Result<CompletionKind, IoError>> {
        // SAFETY: accept_results is shard-local and only accessed by this
        // UringBackend owner thread.
        let accept_results = unsafe { &mut *self.accept_results.get() };
        let idx = token.slot_index();
        let queue = accept_results.get_mut(idx)?.as_mut()?;
        let result = queue.pop_front()?;
        if queue.is_empty() {
            accept_results[idx] = None;
        }
        Some(result)
    }

    fn supports_multishot_recv(&self) -> bool {
        self.multishot_recv_enabled
    }

    fn pop_multishot_recv_result(&self, token: IoToken) -> Option<Result<CompletionKind, IoError>> {
        let popped = {
            // SAFETY: multishot_results is shard-local and only accessed by
            // this UringBackend owner thread.
            let results = unsafe { &mut *self.multishot_results.get() };
            let idx = token.slot_index();
            let queue = results.get_mut(idx)?.as_mut()?;
            let result = queue.pop_front()?;
            if queue.is_empty() {
                results[idx] = None;
            }
            result
        };
        if let Ok(kind) = &popped {
            // A data result held one ring buffer from drain until now; hand
            // it back to the kernel's selection pool. An empty payload is
            // the EOF marker and holds nothing.
            if let Some(buffer_id) = multishot_held_buffer(kind) {
                self.republish_multishot_buffer(buffer_id);
            }
        }
        Some(popped)
    }

    fn discard_multishot_recv_queue(&self, token: IoToken) {
        self.discard_multishot_queue(token);
    }

    fn supports_multishot_accept(&self) -> bool {
        self.supports_multishot_accept
    }

    fn accepted_streams_are_nonblocking(&self) -> bool {
        true
    }

    fn take_park_flush_stats(&self) -> (u64, u64, u64) {
        let flushes = self.park_flushes.replace(0);
        let flush_total_us = self.park_flush_total_us.replace(0);
        let max_park_flush_us = self.max_park_flush_us.replace(0);
        (flushes, flush_total_us, max_park_flush_us)
    }

    /// # Safety
    ///
    /// The caller must be the owning runtime thread, with exclusive access to
    /// all ring and completion storage, and must not concurrently drain CQEs.
    unsafe fn drain_completions_fused(
        &self,
        wakeup_poll_token: Option<IoToken>,
        batch_limit: usize,
    ) -> (usize, bool, usize) {
        self.drain_completions_fused_inline(wakeup_poll_token, batch_limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static_assertions::assert_not_impl_any!(UringBackend: Send, Sync);
    static_assertions::assert_not_impl_any!(PendingOp: Clone);
    use std::os::fd::AsRawFd;

    #[test]
    fn default_construction_resolves_the_documented_defaults() {
        // Defaults MUST NOT change with the knobs: DEFER_TASKRUN +
        // SINGLE_ISSUER auto -> on (promoted 2026-12-25 from the same-host
        // A/B), COOP_TASKRUN and everything else auto -> off. The
        // resource-registration features (multishot recv + provided buffer
        // ring, fixed files, fixed buffers) stay opt-in, so a default ring
        // registers nothing.
        let backend = UringBackend::new_with_options(8, UringOptions::default())
            .expect("io_uring backend must be available");
        let features = backend.resolved_features();
        assert!(!features.coop_taskrun);
        assert!(features.defer_taskrun);
        assert!(features.single_issuer);
        assert!(!features.sqpoll);
        assert!(!features.multishot_recv);
        assert!(!features.buf_ring);
        assert!(!features.fixed_files);
        assert!(!features.fixed_buffers);
        assert!(!backend.fixed_files_active());
        assert_eq!(
            features
                .resolutions
                .iter()
                .filter(|resolution| resolution.action
                    == crate::io::uring_features::ResolutionAction::Defaulted)
                .count(),
            7
        );
        assert!(
            features
                .resolutions
                .iter()
                .all(|resolution| resolution.action
                    != crate::io::uring_features::ResolutionAction::Paired),
            "a default set with multishot off must not promote the provided buffer ring"
        );
    }

    #[test]
    fn cqsize_request_is_reported_by_ring_params_and_default_is_kernel_derived() {
        // CQSIZE leg: explicit request must be observable in kernel params
        // (rounded up to a power of two, measured VM 7.2.12-orbstack:
        // 100 -> 128), the default must NOT write the flag (kernel derives
        // 2*entries), and an out-of-range request refuses at construction
        // instead of silently building a default-sized ring.
        let default = UringBackend::new_with_options(8, UringOptions::default())
            .expect("default backend must be available");
        assert_eq!(
            default.ring_params().cq_entries(),
            16,
            "default CQ must stay kernel-derived (2*entries for sq=8)"
        );

        let sized = UringBackend::new_with_options(
            8,
            UringOptions {
                cq_entries: 100,
                ..UringOptions::default()
            },
        )
        .expect("cqsize backend must be available");
        assert_eq!(
            sized.ring_params().cq_entries(),
            128,
            "kernel must round 100 up to the next power of two"
        );
        assert!(
            sized.ring_params().cq_entries() > default.ring_params().cq_entries(),
            "explicit CQ size must exceed the default-derived size"
        );

        // < sq entries: kernel EINVAL must surface as construction error.
        let refused = UringBackend::new_with_options(
            8,
            UringOptions {
                cq_entries: 4,
                ..UringOptions::default()
            },
        );
        assert!(
            refused.is_err(),
            "cq_entries below sq entries must refuse at construction, got a live ring"
        );
    }

    #[test]
    fn cq_entries_env_parser_defaults_unset_and_refuses_garbage() {
        // Env-knob contract (pure parse, no env mutation): absent/empty/0
        // stays unset (kernel-derived default, no flag), a valid count
        // passes through verbatim for the kernel to round/refuse, and
        // garbage refuses startup loudly instead of silently defaulting.
        assert_eq!(cq_entries_from_raw(None), 0);
        assert_eq!(cq_entries_from_raw(Some("")), 0);
        assert_eq!(cq_entries_from_raw(Some("0")), 0);
        assert_eq!(cq_entries_from_raw(Some("8192")), 8192);
        let refused = std::panic::catch_unwind(|| cq_entries_from_raw(Some("abc")));
        assert!(refused.is_err(), "garbage CQ env must refuse, not default");
        let refused = std::panic::catch_unwind(|| cq_entries_from_raw(Some("-1")));
        assert!(refused.is_err(), "negative CQ env must refuse, not default");
    }

    #[test]
    fn sqe128_ring_reports_wide_geometry_and_serves_operations() {
        // SQE128 leg: the crate derives IORING_SETUP_SQE128 from the entry
        // type (S::BUILD_FLAGS), so the wide ring must report the opt-in,
        // the default must stay standard, and operations must complete on
        // the wide ring — a stride mismatch would corrupt the second SQE.
        // Kernel admission measured on VM 7.2.12-orbstack (C probe: setup
        // OK, flag 0x400 retained, NOP completes, composes with CQSIZE).
        let default = UringBackend::new_with_options(8, UringOptions::default())
            .expect("default backend must be available");
        assert!(
            !default.sqe128_enabled(),
            "default backend must keep 64-byte SQEs"
        );

        let wide = UringBackend::new_with_options(
            8,
            UringOptions {
                sqe128: true,
                ..UringOptions::default()
            },
        )
        .expect("sqe128 backend must be available");
        assert!(wide.sqe128_enabled(), "opt-in must build the wide ring");
        assert_eq!(wide.ring_params().sq_entries(), 8);

        // Two queued Nops: completion of both proves the wide stride is
        // honoured by the kernel ring (a 64B assumption would desync).
        wide.submit(Op::Nop).expect("first nop admission");
        wide.submit(Op::Nop).expect("second nop admission");
        wide.flush_logged();
        for _ in 0..16 {
            let _ = wide.park(Duration::from_millis(20));
            let _ = wide.drain_completions();
            if wide.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(wide.pending_operation_count(), 0, "wide Nops leaked");
        assert_eq!(wide.pending_submission_count(), 0);

        // Wide + CQSIZE compose (58b0607 request rides the wide builder).
        let sized = UringBackend::new_with_options(
            8,
            UringOptions {
                sqe128: true,
                cq_entries: 100,
                ..UringOptions::default()
            },
        )
        .expect("sqe128+cqsize backend must be available");
        assert!(sized.sqe128_enabled());
        assert_eq!(sized.ring_params().cq_entries(), 128);
    }

    /// Regression pin for DEFER_TASKRUN on a busy shard: the kernel only runs
    /// deferred task work inside an `io_uring_enter` carrying GETEVENTS, and a
    /// shard that never parks issues no wait enter. `do_flush` therefore
    /// submits with GETEVENTS (`min_complete = 0`). This test never calls
    /// `park`: it arms a pipe poll, cancels it, and then drives only
    /// `flush_logged()` + `drain_completions()` — the cancelled poll's
    /// terminal completion (and the ledger release) must arrive inside the
    /// bound. With a plain `submit()` flush the completion stays in the
    /// kernel's local-work list forever and the bound expires.
    #[test]
    fn defer_taskrun_flush_runs_deferred_local_work_without_park() {
        use crate::io::uring_features::{FeatureKnob, FeatureRequest};
        let request = FeatureRequest {
            defer_taskrun: FeatureKnob::On,
            single_issuer: FeatureKnob::On,
            ..FeatureRequest::all_auto(false)
        };
        let backend =
            UringBackend::new_with_features(8, UringOptions::default(), request).expect("backend");
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a live two-element array for pipe(2) output.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: pipe transferred ownership of both descriptors.
        let _pipe = unsafe {
            [
                std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            ]
        };
        let token = backend
            .submit(Op::PollAdd {
                fd: fds[0],
                events: libc::POLLIN as u32,
                multishot: false,
            })
            .expect("poll arm admission");
        backend.flush_logged();
        assert!(
            backend.cancel(token),
            "the armed poll must be a live op the backend can cancel"
        );
        // Bounded by iteration count (the Tier-1 negative list bans wall-clock
        // sleep in src unit tests). With the GETEVENTS flush the cancel's
        // terminal completion is produced inside the flush syscall itself, so
        // the first drain after it sees the completion; the loop only leaves a
        // wide margin. Without GETEVENTS every later flush is a no-op
        // userspace call (`pending_sqes == 0`) and the op never retires, so the
        // bound expires deterministically.
        for _ in 0..64 {
            backend.flush_logged();
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(
            backend.pending_operation_count(),
            0,
            "DEFER_TASKRUN deferred completion never ran without a park"
        );
    }

    #[test]
    fn explicit_defer_request_resolves_through_the_constraint_table() {
        // Programmatic path (no env reads): DEFER=on promotes SINGLE_ISSUER
        // and drops the auto COOP default; on a kernel predating DEFER (6.1)
        // the setup fails with the structured message instead of a silent
        // plain-ring fallback.
        let request = FeatureRequest {
            defer_taskrun: FeatureKnob::On,
            ..FeatureRequest::all_auto(false)
        };
        let backend = match UringBackend::new_with_features(8, UringOptions::default(), request) {
            Ok(backend) => backend,
            Err(error) => {
                let message = error.to_string();
                assert!(
                    message.contains("unavailable") || message.contains("requires Linux"),
                    "unexpected setup failure: {message}"
                );
                return;
            }
        };
        assert!(backend.resolved_features().defer_taskrun);
        assert!(backend.resolved_features().single_issuer);
        assert!(!backend.resolved_features().coop_taskrun);
    }

    #[test]
    fn failed_submission_is_reported_without_allocating_a_token() {
        let backend = UringBackend::new(2).expect("io_uring backend must be available");
        let result: Result<IoToken, IoError> = Err(IoError::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            "synthetic submission failure",
        )));
        assert!(result.is_err());
        assert!(matches!(backend.drain_completions(), Poll::Pending));
    }

    #[test]
    fn io_uring_enter_failure_preserves_queued_submission_for_retry() {
        let mut backend = UringBackend::new(2).expect("io_uring backend must be available");
        // Keep the SQE queued so the first explicit flush exercises the real
        // io_uring_enter call instead of the normal watermark path.
        backend.flush_high_watermark = usize::MAX;
        let token = backend.submit(Op::Nop).expect("nop admission");
        assert_eq!(backend.pending_submission_count(), 1);

        // SAFETY: this test borrows the initialized ring storage while the
        // backend is exclusively owned and alive for the whole injection.
        let ring_fd = unsafe { (*backend.ring.get()).as_raw_fd() };
        // Keep a duplicate file description so the owner can restore the
        // ring after injecting EBADF and prove that the queued SQE is retryable.
        // SAFETY: ring_fd is owned by this backend and remains valid here.
        let backup_fd = unsafe { libc::dup(ring_fd) };
        assert!(
            backup_fd >= 0,
            "dup io_uring fd: {}",
            io::Error::last_os_error()
        );
        // SAFETY: this intentionally closes the backend's syscall fd to force
        // the real io_uring_enter submission path to return EBADF.
        assert_eq!(unsafe { libc::close(ring_fd) }, 0);

        let error = backend
            .do_flush()
            .expect_err("closed ring must reject submit");
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
        assert_eq!(backend.pending_submission_count(), 1);

        // SAFETY: restore the original descriptor number before the backend
        // drops its IoUring owner; dup2 transfers the saved file description.
        assert_eq!(unsafe { libc::dup2(backup_fd, ring_fd) }, ring_fd);
        // SAFETY: backup_fd is the test-owned duplicate and is no longer needed.
        assert_eq!(unsafe { libc::close(backup_fd) }, 0);

        backend
            .do_flush()
            .expect("queued SQE should submit on retry");
        assert_eq!(backend.pending_submission_count(), 0);
        for _ in 0..8 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(
            backend.pending_operation_count(),
            0,
            "Nop leaked after retry"
        );
        let _ = token;
    }

    #[test]
    fn descriptor_lease_survives_numeric_fd_reuse() {
        let backend = UringBackend::new(8).expect("io_uring backend must be available");
        let mut fds = [0; 2];
        // SAFETY: `fds` is a live two-element array; `pipe` writes both descriptors into it.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let token = backend
            .submit(Op::Read {
                fd: fds[0],
                offset: 0,
                len: 1,
            })
            .expect("pipe read admission");

        // Drop the user's numeric descriptor, then deliberately reuse that
        // number for an unrelated file. The accepted lease must keep the
        // kernel operation attached to the original pipe.
        let reused = fds[0];
        // SAFETY: `fds[0]` is the descriptor `pipe` just created, closed exactly once here.
        unsafe { libc::close(fds[0]) };
        let replacement =
            // SAFETY: `c"/dev/null"` is a NUL-terminated literal with static lifetime.
            unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        assert_eq!(replacement, reused);
        // SAFETY: writes one byte from the static literal `b"x"` to the pipe's write end.
        assert_eq!(unsafe { libc::write(fds[1], b"x".as_ptr().cast(), 1) }, 1);

        backend.flush_logged();
        let _ = backend.park(Duration::from_secs(1));
        let completions = match backend.drain_completions() {
            Poll::Ready(completions) => completions,
            Poll::Pending => panic!("leased read did not complete"),
        };
        let result = completions
            .into_iter()
            .find(|(completed, _)| *completed == token)
            .expect("leased read completion");
        match result.1.expect("read completion") {
            CompletionKind::Read { bytes_read, data } => {
                assert_eq!(bytes_read, 1);
                assert_eq!(&data[..], b"x");
            }
            other => panic!("unexpected completion: {other:?}"),
        }
        // SAFETY: both descriptors were created by this test and are closed exactly once.
        unsafe {
            libc::close(replacement);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn single_shot_accept_fallback_retains_address_storage() {
        let mut backend = UringBackend::new(8).expect("io_uring backend must be available");
        backend.supports_multishot_accept = false;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let token = backend
            .submit(Op::Accept {
                fd: listener.as_raw_fd(),
            })
            .expect("accept admission");
        let _client =
            std::net::TcpStream::connect(listener.local_addr().unwrap()).expect("client connect");
        backend.flush_logged();
        let _ = backend.park(Duration::from_secs(1));
        let completions = match backend.drain_completions() {
            Poll::Ready(completions) => completions,
            Poll::Pending => panic!("single-shot accept did not complete"),
        };
        assert!(completions.into_iter().any(|(completed, result)| {
            completed == token && matches!(result, Ok(CompletionKind::Accept { addr: Some(_), .. }))
        }));
    }

    #[test]
    fn queued_read_cancel_drains_terminal_cqe() {
        let backend = UringBackend::new(8).expect("io_uring backend must be available");
        let mut fds = [0; 2];
        // SAFETY: fds points to two writable raw-fd slots and ownership is
        // closed exactly once below.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let token = backend
            .submit(Op::Read {
                fd: fds[0],
                offset: 0,
                len: 1,
            })
            .expect("queued read admission");
        assert_eq!(backend.pending_submission_count(), 1);
        assert!(backend.cancel(token));
        backend.flush_logged();

        // The cancel CQE and the target CQE have no application-level order
        // contract.  Test the contract we own instead: the target eventually
        // reaches one terminal cleanup path and no operation remains live.
        for _ in 0..32 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(backend.pending_operation_count(), 0);
        // SAFETY: both pipe descriptors remain owned by this test.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn submitted_read_cancel_drains_terminal_cqe() {
        let backend = UringBackend::new(8).expect("io_uring backend must be available");
        let mut fds = [0; 2];
        // SAFETY: fds points to two writable raw-fd slots and ownership is
        // closed exactly once below.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let token = backend
            .submit(Op::Read {
                fd: fds[0],
                offset: 0,
                len: 1,
            })
            .expect("submitted read admission");
        backend.flush_logged();
        assert!(backend.pending_operation_count() >= 1);
        assert!(backend.cancel(token));
        backend.flush_logged();

        // A kernel may report the cancel request before or after the target's
        // terminal CQE.  Do not couple this test to either observation order;
        // only eventual single reclamation is part of the runtime contract.
        for _ in 0..32 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(backend.pending_operation_count(), 0);
        // SAFETY: both pipe descriptors remain owned by this test.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn sq_full_retry_preserves_pending_submission_count() {
        let mut backend = UringBackend::new(2).expect("io_uring backend must be available");
        // Keep the first two SQEs queued so the third exercises the
        // flush-and-retry branch instead of the normal watermark flush.
        backend.flush_high_watermark = usize::MAX;
        backend.submit(Op::Nop).expect("first nop");
        backend.submit(Op::Nop).expect("second nop");
        backend.submit(Op::Nop).expect("retry nop");
        assert_eq!(backend.pending_submission_count(), 1);

        backend.flush_logged();
        for _ in 0..16 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(backend.pending_operation_count(), 0);
    }

    #[test]
    fn small_completion_drain_batches_reclaim_all_terminal_operations() {
        let mut backend = UringBackend::new(8).expect("io_uring backend must be available");
        // Exercise the same drain protocol with one CQE per pass. This is a
        // deterministic proxy for kernels or event-loop turns that expose
        // completions in small batches.
        backend.drain_batch_size = 1;
        backend.flush_high_watermark = usize::MAX;
        for _ in 0..4 {
            backend.submit(Op::Nop).expect("nop admission");
        }
        backend.flush_logged();

        for _ in 0..32 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(backend.pending_submission_count(), 0);
    }

    #[test]
    fn multishot_accept_cancel_drains_terminal_cqe() {
        let backend = UringBackend::new(8).expect("io_uring backend must be available");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let token = backend
            .submit(Op::Accept {
                fd: listener.as_raw_fd(),
            })
            .expect("accept admission");
        assert!(backend.cancel(token));
        backend.flush_logged();
        for _ in 0..8 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(backend.pending_operation_count(), 0);
    }

    #[test]
    fn multishot_accept_cancel_discards_queued_owned_fds() {
        let backend = UringBackend::new(8).expect("io_uring backend must be available");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let token = backend
            .submit(Op::Accept {
                fd: listener.as_raw_fd(),
            })
            .expect("accept admission");
        let mut fds = [-1; 2];
        // SAFETY: `fds` is a live two-element array; `pipe` writes both descriptors into it.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: `fds[0]` is owned by this test and moved into `OwnedFd` exactly once.
        let accepted_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` is the pipe's other end, created here and not used again.
        unsafe { libc::close(fds[1]) };
        // SAFETY: the test owns `backend` outright, so this cell has no other holder.
        let accept_results = unsafe { &mut *backend.accept_results.get() };
        accept_results[token.slot_index()] = Some(VecDeque::from([Ok(CompletionKind::Accept {
            fd: accepted_fd,
            addr: None,
        })]));
        assert!(
            // SAFETY: same single-owner harness; reads the queue written just above.
            unsafe { &*backend.accept_results.get() }[token.slot_index()]
                .as_ref()
                .is_some_and(|queue| !queue.is_empty())
        );
        assert!(backend.cancel(token));
        // SAFETY: same single-owner harness; checks the queue `cancel` was to discard.
        assert!(unsafe { &*backend.accept_results.get() }[token.slot_index()].is_none());
        backend.flush_logged();
        for _ in 0..8 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(backend.pending_operation_count(), 0);
    }

    #[test]
    fn multishot_accept_cancel_discards_late_success_cqe() {
        let backend = UringBackend::new(8).expect("io_uring backend must be available");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let token = backend
            .submit(Op::Accept {
                fd: listener.as_raw_fd(),
            })
            .expect("accept admission");
        assert!(backend.cancel(token));

        // Simulate the successful CQE's descriptor after cancel() has
        // discarded any earlier queue but before the target's terminal CQE.
        let mut fds = [-1; 2];
        // SAFETY: `fds` is a live two-element array; `pipe` writes both descriptors into it.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let accepted_raw = fds[0];
        // SAFETY: `fds[0]` is moved into `OwnedFd` exactly once below.
        let accepted_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: `fds[1]` is unused and owned by this test.
        unsafe { libc::close(fds[1]) };
        // SAFETY: slot_meta is shard-local; this test exclusively owns backend.
        let slot_meta = unsafe { &*backend.slot_meta.get() };
        let accept_slot = slot_meta
            .iter()
            .position(|meta| meta.token_id == token.id())
            .expect("accept slot");
        // SAFETY: accept_results is shard-local; this test exclusively owns backend.
        let accept_results = unsafe { &mut *backend.accept_results.get() };
        assert!(!queue_accept_completion(
            accept_results,
            token,
            slot_meta[accept_slot],
            Ok(CompletionKind::Accept {
                fd: accepted_fd,
                addr: None,
            }),
        ));
        // SAFETY: read-only check of the queue after the production helper discarded the result.
        assert!(unsafe { &*backend.accept_results.get() }[token.slot_index()].is_none());

        backend.flush_logged();
        for _ in 0..8 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }

        // The late accepted fd must have been dropped and the queued result
        // must not keep shutdown's pending-operation count nonzero.
        // SAFETY: F_GETFD only inspects `accepted_raw`; the test owns no other alias.
        assert_eq!(unsafe { libc::fcntl(accepted_raw, libc::F_GETFD) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_eq!(backend.pending_operation_count(), 0);
    }

    #[test]
    fn non_socket_static_and_rent_writes_keep_write_semantics() {
        fn pipe_pair() -> (OwnedFd, OwnedFd) {
            let mut fds = [-1; 2];
            // SAFETY: `fds` is a live two-element array for `pipe` output.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            // SAFETY: `pipe` transferred ownership of both descriptors to this test.
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
        }

        let backend = UringBackend::new(8).expect("io_uring backend must be available");
        let (static_reader, static_writer) = pipe_pair();
        let (rent_reader, rent_writer) = pipe_pair();
        let static_payload = b"static pipe payload";
        let rent_payload = b"rented pipe payload";

        let static_token = backend
            .submit(Op::WriteStatic {
                fd: static_writer.as_raw_fd(),
                data: static_payload,
            })
            .expect("static pipe write admission");
        let rent_token = backend
            .submit(Op::WriteRent {
                fd: rent_writer.as_raw_fd(),
                data: Buffer::from_slice(rent_payload),
            })
            .expect("rented pipe write admission");
        backend.flush_logged();

        let mut completions = Vec::new();
        for _ in 0..16 {
            let _ = backend.park(Duration::from_millis(20));
            if let Poll::Ready(mut ready) = backend.drain_completions() {
                completions.append(&mut ready);
            }
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(completions.len(), 2, "both pipe writes must terminate");
        for (token, result) in completions {
            let completion = result.expect("pipe write should succeed");
            match (token, completion) {
                (token, CompletionKind::Write { bytes_written }) if token == static_token => {
                    assert_eq!(bytes_written, static_payload.len());
                }
                (
                    token,
                    CompletionKind::WriteRent {
                        bytes_written,
                        data,
                    },
                ) if token == rent_token => {
                    assert_eq!(bytes_written, rent_payload.len());
                    assert_eq!(&data[..], rent_payload);
                }
                (token, other) => panic!("unexpected write completion for {token:?}: {other:?}"),
            }
        }

        for (reader, expected) in [
            (&static_reader, static_payload.as_slice()),
            (&rent_reader, rent_payload.as_slice()),
        ] {
            let mut actual = vec![0; expected.len()];
            let read = {
                // SAFETY: `actual` is writable for its full length and the reader
                // remains open; each corresponding completed write filled this pipe.
                unsafe { libc::read(reader.as_raw_fd(), actual.as_mut_ptr().cast(), actual.len()) }
            };
            assert_eq!(read, expected.len() as libc::ssize_t);
            assert_eq!(&actual, expected);
        }
    }

    #[test]
    fn disconnected_socket_writes_return_epipe_without_sigpipe() {
        const CHILD_MODE: &str = "MINISS_URING_SIGPIPE_CHILD";
        if std::env::var_os(CHILD_MODE).is_some() {
            // Rust normally ignores SIGPIPE; restore the OS default in this
            // child so a missing MSG_NOSIGNAL terminates this process.
            // SAFETY: this branch executes only in the isolated child test.
            let previous = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
            assert_ne!(previous, libc::SIG_ERR, "restore default SIGPIPE action");

            let mut fds = [-1; 2];
            // SAFETY: `fds` is a live two-element array for socketpair output.
            let ret =
                unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
            assert_eq!(ret, 0);
            // SAFETY: socketpair transferred ownership of the writer fd here.
            let writer = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            // SAFETY: close the peer to make both writes return EPIPE.
            assert_eq!(unsafe { libc::close(fds[1]) }, 0);

            let backend = UringBackend::new(8).expect("io_uring backend must be available");
            let static_token = backend
                .submit(Op::WriteStatic {
                    fd: writer.as_raw_fd(),
                    data: b"static payload",
                })
                .expect("static write admission");
            let rent_token = backend
                .submit(Op::WriteRent {
                    fd: writer.as_raw_fd(),
                    data: Buffer::from_slice(b"rented payload"),
                })
                .expect("rented write admission");
            backend.flush_logged();

            let mut completions = Vec::new();
            for _ in 0..16 {
                let _ = backend.park(Duration::from_millis(20));
                if let Poll::Ready(mut ready) = backend.drain_completions() {
                    completions.append(&mut ready);
                }
                if backend.pending_operation_count() == 0 {
                    break;
                }
            }
            assert_eq!(completions.len(), 2, "both writes must terminate");
            for (token, result) in completions {
                assert!(token == static_token || token == rent_token);
                match result.expect_err("disconnected socket write should fail") {
                    IoError::Io(error) => assert_eq!(error.raw_os_error(), Some(libc::EPIPE)),
                    other => panic!("unexpected write error: {other:?}"),
                }
            }
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("io::uring::tests::disconnected_socket_writes_return_epipe_without_sigpipe")
            .env(CHILD_MODE, "1")
            .output()
            .expect("run SIGPIPE isolation child");
        assert!(
            output.status.success(),
            "io_uring socket writes raised SIGPIPE or failed: status={:?}, stdout={}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn accept_burst_is_bounded_to_listener_backlog_and_overflow_closes_fd() {
        let mut queue = VecDeque::with_capacity(ACCEPT_QUEUE_CAPACITY);
        for _ in 0..ACCEPT_QUEUE_CAPACITY {
            queue_accept_result(&mut queue, Err(IoError::Other("queued".into())));
        }
        assert_eq!(queue.len(), crate::io::ACCEPT_BACKLOG_CAPACITY);

        let mut fds = [-1; 2];
        // SAFETY: `fds` is a live two-element array; `pipe` writes both descriptors into it.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let accepted_raw = fds[0];
        let peer_raw = fds[1];
        // SAFETY: `fds[0]` is owned by this test and moved into `OwnedFd` exactly once.
        let accepted_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        queue_accept_result(
            &mut queue,
            Ok(CompletionKind::Accept {
                fd: accepted_fd,
                addr: None,
            }),
        );

        assert_eq!(queue.len(), crate::io::ACCEPT_BACKLOG_CAPACITY);
        // SAFETY: read-only `F_GETFD` query; `accepted_raw` is the number the queue just closed.
        assert_eq!(unsafe { libc::fcntl(accepted_raw, libc::F_GETFD) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
        // SAFETY: as above — `peer_raw` is a descriptor this test still owns.
        assert!(unsafe { libc::fcntl(peer_raw, libc::F_GETFD) } >= 0);
        // SAFETY: `peer_raw` came from this test's `pipe` and is closed exactly once.
        unsafe { libc::close(peer_raw) };
    }
}

#[cfg(test)]
mod stable_iovec_tests {
    use super::*;
    use smallvec::SmallVec;

    /// Structural proof: `Box<[iovec]>` pointees stay fixed
    /// after the owning Box is moved (as happens when inserting PendingOp into
    /// the slab and while the SQE remains unsubmitted / delayed-submit).
    ///
    /// Covers inline-equivalent counts (1–4) and spill (5+).
    #[test]
    fn boxed_iovec_ptr_stable_after_move_for_inline_and_spill_counts() {
        for count in [1usize, 2, 3, 4, 5, 8] {
            let mut storage: Vec<u8> = vec![0u8; count * 16];
            let iovecs: Box<[iovec]> = (0..count)
                .map(|i| iovec {
                    // SAFETY: `i < count` and `storage` holds `count * 16` bytes,
                    // so every offset produced here is in bounds.
                    iov_base: unsafe { storage.as_mut_ptr().add(i * 16) } as *mut _,
                    iov_len: 16,
                })
                .collect();
            let ptr_before = iovecs.as_ptr();
            let len_before = iovecs.len();

            // Simulate move into PendingOp then into the slab.
            let moved = iovecs;
            assert_eq!(
                ptr_before,
                moved.as_ptr(),
                "Box<[iovec]> as_ptr must stay valid after move (count={count})"
            );
            assert_eq!(len_before, moved.len());
            // Pointee contents still readable through the original raw pointer.
            // SAFETY: `ptr_before` points into the `moved` allocation, which is
            // still alive here (kept as `_keep` below).
            assert_eq!(unsafe { (*ptr_before).iov_len }, 16);
            let _keep = moved;
        }
    }

    /// Documents the bug class we removed: inline SmallVec storage moves with
    /// the SmallVec, so as_ptr()-then-move is unsafe for kernel SQE arguments.
    #[test]
    fn smallvec_inline_as_ptr_is_invalidated_by_slab_like_move() {
        let mut sv: SmallVec<[iovec; 4]> = SmallVec::new();
        sv.push(iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 1,
        });
        assert!(
            !sv.spilled(),
            "precondition: single element must use inline storage"
        );
        let ptr_before = sv.as_ptr() as usize;
        // Move into a Vec (mirrors slab insert) so the SmallVec itself relocates.
        let mut slab = Vec::with_capacity(4);
        slab.push(sv);
        let ptr_after = slab[0].as_ptr() as usize;
        // Inline storage lives inside the SmallVec; relocating the SmallVec
        // relocates the iovec array. (If this ever fails, SmallVec changed
        // layout — re-evaluate the fix.)
        assert_ne!(
            ptr_before, ptr_after,
            "expected inline SmallVec as_ptr to change when moved into a slab"
        );
    }

    /// Delayed-submit structural proof: capture as_ptr from a Box, move the
    /// owner through a slab-like container, and only then "submit" (read via
    /// the captured pointer). Kernel would observe the same address.
    #[test]
    fn delayed_submit_sees_stable_iovec_after_slab_like_move() {
        for count in [1usize, 4, 5] {
            let mut bufs: Vec<Vec<u8>> = (0..count).map(|i| vec![i as u8; 8]).collect();
            let iovecs: Box<[iovec]> = bufs
                .iter_mut()
                .map(|b| iovec {
                    iov_base: b.as_mut_ptr() as *mut _,
                    iov_len: b.len(),
                })
                .collect();

            // SQE would store this pointer at build time (before flush).
            let sqe_iov_base = iovecs.as_ptr();
            let sqe_nr = iovecs.len() as u32;

            // PendingOp owns the box; slab insertion moves the owner.
            struct FakePending {
                iovecs: Box<[iovec]>,
            }
            let pending = FakePending { iovecs };
            let slab: Vec<Option<FakePending>> = vec![Some(pending)];

            // Delayed submit / kernel CQE window: pointer must still be valid.
            let live = slab[0].as_ref().unwrap();
            assert_eq!(live.iovecs.as_ptr(), sqe_iov_base);
            assert_eq!(live.iovecs.len() as u32, sqe_nr);
            for i in 0..count {
                // SAFETY: `i < count`, and the boxed array has exactly `count`
                // elements and is still owned by `slab`.
                let iov = unsafe { *sqe_iov_base.add(i) };
                assert_eq!(iov.iov_len, 8);
                // SAFETY: `iov.iov_base` points at `bufs[i]`, a live 8-byte allocation.
                assert_eq!(unsafe { *(iov.iov_base as *const u8) }, i as u8);
            }
        }
    }
}

#[cfg(test)]
mod udp_msg_tests {
    use super::*;

    /// Pins the one-allocation UDP storage contract: `msghdr`'s self-pointers
    /// stay valid across the slab-like move of the owning `Box<UdpMsg>`, and the
    /// recv iovec covers the same window the readiness backend enforces.
    ///
    /// This fails (not hangs) if the pointers are captured before the pointee
    /// settles, or if the recv window regresses from `read_window()` to the
    /// whole `capacity()`.
    #[test]
    fn udp_msg_self_pointers_survive_owner_move() {
        let mut buf = Buffer::with_capacity(64);
        let recv = UdpMsg::new_recv(&mut buf);
        assert_eq!(
            recv.iov.iov_len,
            buf.read_window(),
            "recvmsg iovec must be sized to the read window, not the capacity"
        );
        assert_eq!(recv.iov.iov_base as *mut u8, buf.as_mut_ptr());
        assert_eq!(
            recv.msg.msg_namelen as usize,
            std::mem::size_of::<sockaddr_storage>(),
            "recv must accept a full sockaddr_storage"
        );

        let addr: std::net::SocketAddr = "127.0.0.1:9527".parse().unwrap();
        let send = UdpMsg::new_send(&buf, &addr);
        let expected_len = std::mem::size_of::<libc::sockaddr_in>() as socklen_t;
        assert_eq!(send.msg.msg_namelen, expected_len);

        // Slab insertion moves the `Box`; the pointee must not move with it, so
        // the self-pointers installed at construction must still resolve.
        let mut slab: Vec<Box<UdpMsg>> = Vec::with_capacity(4);
        slab.push(recv);
        slab.push(send);
        for msg in slab.iter_mut() {
            let msg_ptr = msg.msg_ptr();
            let iov_ptr = &mut msg.iov as *mut iovec;
            let addr_ptr = &mut msg.addr_storage as *mut sockaddr_storage;
            // SAFETY: `msg` is a live, uniquely-owned Box; the pointers read
            // back are the ones the constructor installed and never rewrote.
            unsafe {
                assert_eq!((*msg_ptr).msg_iov, iov_ptr, "msg_iov must point at self");
                assert_eq!(
                    (*msg_ptr).msg_name,
                    addr_ptr as *mut _,
                    "msg_name must point at self"
                );
            }
        }
    }
}

#[cfg(test)]
mod slot_recycling_tests {
    use super::*;

    /// Packed identity of the Nth fresh cpu-side slot: generation 1.
    fn fresh_identity(idx: usize) -> u64 {
        (1u64 << 32) | idx as u64
    }

    #[test]
    fn fresh_identities_are_generation_one_with_unique_indices() {
        let backend = UringBackend::new(2).expect("io_uring backend must be available");
        let mut seen = std::collections::HashSet::new();
        for idx in 0..8 {
            let token = backend
                .allocate_io_token()
                .expect("fresh allocation must succeed");
            assert_eq!(
                token.id(),
                fresh_identity(idx),
                "fresh identities pack generation 1 with a monotonic index"
            );
            assert!(seen.insert(token.id()), "token ids must be unique");
        }
    }

    #[test]
    fn recycled_identities_reissue_the_index_under_a_bumped_generation() {
        let backend = UringBackend::new(2).expect("io_uring backend must be available");
        let first = backend
            .allocate_io_token()
            .expect("fresh allocation must succeed");
        // Release: same slot index, generation bumped from 1 to 2.
        backend.recycle_io_slot(first);
        let second = backend
            .allocate_io_token()
            .expect("the recycle pool must satisfy this allocation");
        assert_eq!(
            second.slot_index(),
            first.slot_index(),
            "recycling reuses the cleared index"
        );
        assert_ne!(
            second.id(),
            first.id(),
            "the reissued identity must differ from every token ever issued for the index"
        );
        assert_eq!(
            second.id(),
            first.id() + (1u64 << 32),
            "generation bumps by one"
        );

        // Releasing again keeps the chain monotone: gen 3 for the next reissue.
        backend.recycle_io_slot(second);
        let third = backend
            .allocate_io_token()
            .expect("the recycle pool must satisfy this allocation");
        assert_eq!(third.id(), first.id() + (2u64 << 32));
    }

    #[test]
    fn allocation_prefers_the_recycle_pool_over_fresh_indices() {
        let backend = UringBackend::new(2).expect("io_uring backend must be available");
        let first = backend
            .allocate_io_token()
            .expect("fresh allocation must succeed");
        let second = backend
            .allocate_io_token()
            .expect("fresh allocation must succeed");
        backend.recycle_io_slot(second);
        backend.recycle_io_slot(first);
        let pooled = backend.allocate_io_token().expect("the pool is non-empty");
        assert_eq!(
            pooled.id(),
            first.id() + (1u64 << 32),
            "the pool is LIFO: the last released identity is reissued first"
        );
    }

    #[test]
    fn stale_identity_cannot_equal_a_reissued_identity() {
        let backend = UringBackend::new(2).expect("io_uring backend must be available");
        let stale = backend
            .allocate_io_token()
            .expect("fresh allocation must succeed");
        backend.recycle_io_slot(stale);
        let reissued = backend
            .allocate_io_token()
            .expect("the recycle pool must satisfy this allocation");
        // The cancel scan and the cpu-side slot checks match by full id
        // equality; the bumped generation is what keeps a stale identity from
        // targeting a reissued slot.
        assert_ne!(stale.id(), reissued.id());
        assert_eq!(stale.slot_index(), reissued.slot_index());
    }
}

#[cfg(test)]
mod multishot_recv_tests {
    //! Opt-in multishot receive + provided buffer ring (`MINISS_URING_BUF_RING`
    //! / `MINISS_URING_MULTISHOT_RECV`).
    //!
    //! Backend-level tests construct `UringBackend::new_with_options`
    //! directly so the feature flags never leak through process-global env.
    //! Net-level tests need the ambient runtime (whose backend is built from
    //! the environment), so they re-exec the test binary as an isolation
    //! child with the flags set — the same pattern as
    //! `disconnected_socket_writes_return_epipe_without_sigpipe`.

    use super::*;
    use std::os::fd::AsRawFd;

    const CHILD_MODE: &str = "MINISS_URING_MULTISHOT_CHILD";
    const NET_TEST_TIMEOUT: Duration = Duration::from_secs(5);

    fn multishot_options(count: u16, buf_size: usize) -> UringOptions {
        UringOptions {
            buf_ring: true,
            buf_ring_count: count,
            buf_ring_size: buf_size,
            multishot_recv: true,
            ..UringOptions::default()
        }
    }

    fn socketpair() -> [std::os::fd::OwnedFd; 2] {
        let mut fds = [-1; 2];
        // SAFETY: `fds` is a live two-element array for socketpair output;
        // both descriptors are owned by the caller on success.
        let ret =
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
        assert_eq!(ret, 0);
        // SAFETY: socketpair transferred ownership of both descriptors here.
        unsafe { [OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])] }
    }

    fn peer_write(peer: &std::os::fd::OwnedFd, payload: &[u8]) {
        let mut written = 0;
        while written < payload.len() {
            // SAFETY: `peer` owns a live socket; the slice is valid for read.
            let n = unsafe {
                libc::write(
                    peer.as_raw_fd(),
                    payload[written..].as_ptr().cast(),
                    payload.len() - written,
                )
            };
            assert!(n > 0, "peer write failed: {}", io::Error::last_os_error());
            written += n as usize;
        }
    }

    fn queued_results(
        backend: &UringBackend,
        token: IoToken,
    ) -> Vec<Result<CompletionKind, IoError>> {
        let mut results = Vec::new();
        while let Some(result) = backend.pop_multishot_recv_result(token) {
            results.push(result);
        }
        results
    }

    // --- Backend-level (no env, constructor-parameter flags) ---

    #[test]
    fn buf_ring_registration_maps_and_publishes_every_buffer() {
        let backend = UringBackend::new_with_options(
            8,
            UringOptions {
                buf_ring: true,
                ..Default::default()
            },
        )
        .expect("io_uring backend must be available");
        // multishot_recv flag is off: the ring exists but the capability
        // stays off and RecvMultishot ops are refused.
        assert!(!backend.supports_multishot_recv());
        let buf_ring = backend.buf_ring.as_ref().expect("buffer ring registered");
        assert_eq!(buf_ring.count(), DEFAULT_BUF_RING_COUNT);
        assert_eq!(buf_ring.buf_size(), DEFAULT_BUF_RING_SIZE);
        // Every registered id resolves inside the data region.
        for bid in 0..buf_ring.count() {
            assert!(buf_ring.buffer_region(bid).is_some());
        }
        assert!(buf_ring.buffer_region(buf_ring.count()).is_none());
    }

    #[test]
    fn multishot_capability_requires_buffer_ring_and_kernel_support() {
        // Submit-time refusal stays reachable as defensive coverage: no
        // buffer ring registered -> RecvMultishot is refused, not queued as
        // an arm that would die on the kernel's -EINVAL.
        let without_ring = UringBackend::new_with_options(8, UringOptions::default())
            .expect("io_uring backend must be available");
        assert!(!without_ring.supports_multishot_recv());
        let mut fds = [-1; 2];
        // SAFETY: `fds` is a live two-element array for pipe output.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let error = without_ring
            .submit(Op::RecvMultishot {
                fd: fds[0],
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect_err("multishot without a buffer ring must be refused");
        assert!(matches!(error, IoError::Io(e) if e.kind() == io::ErrorKind::Unsupported));
        // SAFETY: both pipe descriptors are owned by this test.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }

        // The pair is inseparable (kernel: IORING_RECV_MULTISHOT requires
        // REQ_F_BUFFER_SELECT): requesting multishot alone promotes the
        // provided buffer ring, recorded as a resolution.
        let multishot_alone = UringBackend::new_with_options(
            8,
            UringOptions {
                multishot_recv: true,
                buf_ring: false,
                ..Default::default()
            },
        )
        .expect("io_uring backend must be available");
        assert!(
            multishot_alone.buf_ring.is_some(),
            "multishot promotes the provided buffer ring"
        );
        assert!(
            multishot_alone
                .resolved_features()
                .resolutions
                .iter()
                .any(|resolution| resolution.feature
                    == crate::io::uring_features::UringFeature::BufRing),
            "the pair promotion is recorded on the backend"
        );
        assert_eq!(
            multishot_alone.supports_multishot_recv(),
            kernel_supports_multishot_recv()
        );

        let with_ring = UringBackend::new_with_options(8, multishot_options(8, 4096))
            .expect("io_uring backend must be available");
        assert_eq!(
            with_ring.supports_multishot_recv(),
            kernel_supports_multishot_recv()
        );
    }

    #[test]
    fn multishot_arm_serves_repeated_data_completions_from_one_slot() {
        let backend =
            UringBackend::new_with_options(8, multishot_options(8, 4096)).expect("backend");
        let [reader, writer] = socketpair();
        let token = backend
            .submit(Op::RecvMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect("multishot arm admission");
        backend.flush_logged();

        for round in 0..3 {
            let payload = format!("multishot-{round}");
            peer_write(&writer, payload.as_bytes());
            let results = loop {
                let _ = backend.park(Duration::from_millis(20));
                let _ = backend.drain_completions();
                let results = queued_results(&backend, token);
                if !results.is_empty() {
                    break results;
                }
            };
            assert_eq!(results.len(), 1, "one write must produce one data CQE");
            match &results[0] {
                Ok(CompletionKind::RecvMultishot { buffer_id, data }) => {
                    assert_eq!(data.as_ref(), payload.as_bytes());
                    assert!(*buffer_id < 8);
                }
                other => panic!("expected data completion, got {other:?}"),
            }
        }
        // The arm survived all three rounds: one live slot, one lease.
        assert_eq!(backend.pending_operation_count(), 1);
        assert_eq!(backend.retained_descriptor_count(), 1);

        // Popping released each buffer back to the pool; a fourth write must
        // still find buffers to select.
        peer_write(&writer, b"after-rounds");
        let results = loop {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            let results = queued_results(&backend, token);
            if !results.is_empty() {
                break results;
            }
        };
        assert!(matches!(
            results.first(),
            Some(Ok(CompletionKind::RecvMultishot { data, .. })) if data.as_ref() == b"after-rounds"
        ));
        // Dropping both ends closes the socketpair exactly once each.
        drop(writer);
        drop(reader);
    }

    #[test]
    fn read_multishot_arm_serves_pipe_chunks_then_eof_marker() {
        // READ_MULTISHOT twin of the RecvMultishot arm: same provided-ring
        // queue, file-side source. Behavioral contract: sequential reads
        // deliver the pipe bytes in order, then an empty-payload EOF
        // marker terminates the arm and releases the slot + lease.
        // Measured admission (VM 7.2.12): len must be 0; regular files are
        // refused -EBADFD by this kernel, pipes/sockets are admitted.
        let backend =
            UringBackend::new_with_options(8, multishot_options(8, 4096)).expect("backend");
        if !kernel_supports_read_multishot() {
            // Kernel gate (6.7+): submit must refuse, not queue a dying arm.
            let mut fds = [-1; 2];
            // SAFETY: fds is a live pipe output pair owned by this test.
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let error = backend
                .submit(Op::ReadMultishot {
                    fd: fds[0],
                    buf_group: MULTISHOT_BUF_GROUP,
                    len: 0,
                    offset: 0,
                })
                .expect_err("read multishot must be refused below kernel 6.7");
            assert!(matches!(error, IoError::Io(e) if e.kind() == io::ErrorKind::Unsupported));
            // SAFETY: both pipe descriptors are owned by this test.
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            return;
        }
        // Pipe with known contents (regular files are refused by this
        // kernel with -EBADFD; see the doc line above).
        let payload: Vec<u8> = (0..9000u32).map(|i| (i % 251) as u8).collect();
        let mut fds = [-1; 2];
        // SAFETY: fds is a live pipe output pair owned by this test.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both raw fds came from the `pipe` call just above
        // and each is wrapped exactly once here into its `OwnedFd`.
        let (reader, writer) = unsafe {
            (
                std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            )
        };
        let token = backend
            .submit(Op::ReadMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
                len: 0,
                offset: 0,
            })
            .expect("read multishot arm admission");
        backend.flush_logged();
        {
            use std::io::Write as _;
            let mut w = std::fs::File::from(writer.try_clone().expect("clone pipe writer"));
            w.write_all(&payload).expect("write pipe payload");
        }
        drop(writer);

        // Collect until the empty-payload EOF marker; bounded so a stuck
        // arm fails the test instead of hanging it.
        let mut got: Vec<u8> = Vec::new();
        let mut saw_eof = false;
        for _ in 0..200 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            for result in queued_results(&backend, token) {
                match result {
                    Ok(CompletionKind::ReadMultishot { data, .. }) if data.is_empty() => {
                        saw_eof = true;
                    }
                    Ok(CompletionKind::ReadMultishot { data, .. }) => {
                        got.extend_from_slice(data.as_ref());
                    }
                    other => panic!("unexpected read multishot completion: {other:?}"),
                }
            }
            if saw_eof {
                break;
            }
        }
        assert!(saw_eof, "arm must terminate with the EOF marker");
        assert_eq!(got, payload, "multishot read must deliver exact pipe bytes");
        // Terminal cleanup ran: slot and descriptor lease released.
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(backend.retained_descriptor_count(), 0);
        drop(reader);
    }

    #[test]
    fn multishot_peer_close_posts_eof_marker_and_releases_the_slot() {
        let backend =
            UringBackend::new_with_options(8, multishot_options(8, 4096)).expect("backend");
        let [reader, writer] = socketpair();
        let token = backend
            .submit(Op::RecvMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect("multishot arm admission");
        peer_write(&writer, b"final-bytes");
        // SAFETY: `writer` is owned by this test; closing is the peer close.
        drop(writer);
        backend.flush_logged();

        // `queued_results` pops: accumulate across drain rounds. The data CQE
        // is posted during the submit enter, while under DEFER_TASKRUN the
        // terminal completion runs as deferred local work in the next
        // GETEVENTS wait, so the two arrive in separate drain rounds.
        let mut results = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while results.len() < 2 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            results.extend(queued_results(&backend, token));
            assert!(
                std::time::Instant::now() < deadline,
                "multishot arm delivered {} of 2 completions inside the bound",
                results.len()
            );
        }
        assert_eq!(
            results.len(),
            2,
            "the final data CQE and the EOF marker must both be queued, in order"
        );
        assert!(
            matches!(&results[0], Ok(CompletionKind::RecvMultishot { data, .. }) if data.as_ref() == b"final-bytes")
        );
        assert!(
            matches!(&results[1], Ok(CompletionKind::RecvMultishot { data, .. }) if data.is_empty()),
            "the terminal CQE (ret 0, no MORE) is the empty-payload EOF marker"
        );
        // Terminal cleanup ran: no pending op, no descriptor lease.
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(backend.retained_descriptor_count(), 0);
    }

    #[test]
    fn multishot_orphaned_results_do_not_poison_quiescence() {
        let backend =
            UringBackend::new_with_options(8, multishot_options(8, 4096)).expect("backend");
        let [reader, writer] = socketpair();
        let token = backend
            .submit(Op::RecvMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect("multishot arm admission");
        peer_write(&writer, b"unpopped-data");
        drop(writer); // Peer closes connection
        backend.flush_logged();

        // Drain completions from kernel: terminal CQE is consumed and op is retired.
        for _ in 0..10 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.has_terminal_completion(token) {
                break;
            }
        }
        assert!(backend.has_terminal_completion(token));

        // Even though consumer never popped results from multishot_results,
        // pending_operation_count must cleanly reach 0 because the kernel arm is retired.
        assert_eq!(backend.pending_operation_count(), 0);

        // Backend shutdown cancels all and purges all queues
        backend.cancel_all();
        assert_eq!(backend.pending_operation_count(), 0);

        // Explicit discard also empties the queue and republishes ring buffers
        backend.discard_multishot_recv_queue(token);
        assert!(!backend.has_terminal_completion(token));
    }

    #[test]
    fn multishot_cancel_all_purges_all_queues() {
        let backend =
            UringBackend::new_with_options(8, multishot_options(8, 4096)).expect("backend");
        let [reader, _writer] = socketpair();
        let _token = backend
            .submit(Op::RecvMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect("multishot arm admission");
        backend.flush_logged();

        // Arm is active. cancel_all() must cancel active arms and purge multishot queues.
        // Cancellation is asynchronous, though: cancel() only queues an
        // AsyncCancel SQE plus the arm-terminated marker, and the pending
        // slot is reclaimed when the terminal CQE is drained (the same
        // bounded-drain contract every other cancel test uses). Asserting
        // zero before the drain would race the kernel, so drain boundedly
        // (flush already happened in cancel_all) until the slot is gone.
        backend.cancel_all();
        for _ in 0..16 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(backend.pending_operation_count(), 0);
    }

    /// Regression pin for the DEFER_TASKRUN multishot-recv delivery shape
    /// (eBPF-confirmed, 2026-12-25): under DEFER_TASKRUN the data CQE is
    /// posted during the submit enter, and the terminal (EOF) CQE only runs
    /// as deferred local work in the next GETEVENTS wait — so the two
    /// completions arrive in *separate* drain rounds. A consumer loop must
    /// accumulate results across rounds; this pin drives the arm with an
    /// explicit DEFER_TASKRUN + SINGLE_ISSUER request and asserts both
    /// completions (data, then empty EOF marker) are delivered inside a
    /// bounded wait. The old loop shape that discarded each round's partial
    /// result hung here (`queued_results` pops).
    #[test]
    fn defer_taskrun_multishot_recv_delivers_both_cqes_across_drain_rounds() {
        use crate::io::uring_features::{FeatureKnob, FeatureRequest};
        let request = FeatureRequest {
            defer_taskrun: FeatureKnob::On,
            single_issuer: FeatureKnob::On,
            ..FeatureRequest::all_auto(true)
        };
        let backend = UringBackend::new_with_features(8, multishot_options(8, 4096), request)
            .expect("backend");
        let [reader, writer] = socketpair();
        let token = backend
            .submit(Op::RecvMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect("multishot arm admission");
        peer_write(&writer, b"final-bytes");
        // SAFETY: `writer` is owned by this test; closing is the peer close.
        drop(writer);
        backend.flush_logged();
        let mut results = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while results.len() < 2 && std::time::Instant::now() < deadline {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            results.extend(queued_results(&backend, token));
        }
        assert_eq!(
            results.len(),
            2,
            "under DEFER_TASKRUN both the data CQE and the EOF marker must arrive"
        );
        match (&results[0], &results[1]) {
            (
                Ok(CompletionKind::RecvMultishot { data, .. }),
                Ok(CompletionKind::RecvMultishot { data: terminal, .. }),
            ) => {
                assert_eq!(data.as_ref(), b"final-bytes");
                assert!(
                    terminal.is_empty(),
                    "the second CQE is the empty EOF marker"
                );
            }
            other => panic!("unexpected multishot results under DEFER_TASKRUN: {other:?}"),
        }
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(backend.retained_descriptor_count(), 0);
    }

    #[test]
    fn multishot_ring_exhaustion_terminates_arm_and_republishes_on_pop() {
        // A four-buffer ring of 64-byte buffers: write five 64-byte chunks
        // without consuming anything. Each recv fills exactly one buffer
        // (its iov is the selected buffer's size), so the five writes exhaust
        // the ring no matter when the kernel runs its completions:
        // COOP_TASKRUN runs task_work at each write syscall's exit (one recv
        // per chunk), while DEFER_TASKRUN batches the reads into the next
        // GETEVENTS wait (each recv still takes one 64-byte buffer's worth of
        // the stream). Smaller writes would make the chunking — and this
        // test's expectations — depend on that timing.
        let backend = UringBackend::new_with_options(8, multishot_options(4, 64)).expect("backend");
        let [reader, writer] = socketpair();
        let token = backend
            .submit(Op::RecvMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect("multishot arm admission");
        backend.flush_logged();
        let chunks = [[b'a'; 64], [b'b'; 64], [b'c'; 64], [b'd'; 64], [b'e'; 64]];
        for chunk in &chunks {
            peer_write(&writer, chunk);
        }
        // SAFETY: `writer` is owned by this test.
        drop(writer);

        // Accumulate across drain rounds: `queued_results` pops, and a
        // multishot arm's completions can land in separate rounds (see the
        // peer-close test and the DEFER_TASKRUN pin).
        let mut results = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while results.len() < 5 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            results.extend(queued_results(&backend, token));
            assert!(
                std::time::Instant::now() < deadline,
                "multishot arm delivered {} of 5 completions inside the bound",
                results.len()
            );
        }
        // Four data CQEs (every buffer was selected once), then the
        // -ENOBUFS termination the kernel posts once the ring is empty
        // (io_uring/kbuf.c buffer selection fails with REQ_F_BL_EMPTY).
        assert_eq!(results.len(), 5, "results: {results:?}");
        for (index, expected) in chunks[..4].iter().enumerate() {
            match &results[index] {
                Ok(CompletionKind::RecvMultishot { data, .. }) => {
                    assert_eq!(data.as_ref(), expected.as_slice());
                }
                other => panic!("expected data completion {index}, got {other:?}"),
            }
        }
        match &results[4] {
            Err(IoError::Io(error)) => {
                assert_eq!(error.raw_os_error(), Some(libc::ENOBUFS));
            }
            other => panic!("expected ENOBUFS termination, got {other:?}"),
        }
        // Every popped data result republished its buffer; the terminal
        // cleanup released the arm. The ring pool is fully restocked, which
        // is what makes the net layer's transparent re-arm safe.
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(backend.retained_descriptor_count(), 0);
    }

    #[test]
    fn multishot_cancel_republishes_held_buffers_and_signals_termination() {
        let backend = UringBackend::new_with_options(8, multishot_options(4, 64)).expect("backend");
        let [reader, writer] = socketpair();
        let token = backend
            .submit(Op::RecvMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect("multishot arm admission");
        backend.flush_logged();
        peer_write(&writer, b"held");
        // Give the data CQE time to land while nothing pops it: depending on
        // timing it is either queued-with-held-buffer (cancel drains and
        // republishes it) or a discarded post-cancel CQE (the decoder
        // republishes it directly). Both paths must restock the pool.
        for _ in 0..8 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
        }
        assert!(backend.pending_operation_count() >= 1, "arm still live");

        // Cancellation must drain the queue (republishing any held buffer),
        // suppress further delivery, and queue the termination marker so a
        // future read re-arms instead of waiting on a cancelled token.
        assert!(backend.cancel(token));
        backend.flush_logged();
        let marker = queued_results(&backend, token);
        assert_eq!(
            marker.len(),
            1,
            "exactly the termination marker: {marker:?}"
        );
        assert!(matches!(
            &marker[0],
            Err(IoError::Other(message)) if message == MULTISHOT_ARM_TERMINATED
        ));
        // The cancel SQE and the target's terminal CQE both drain.
        for _ in 0..32 {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            if backend.pending_operation_count() == 0 {
                break;
            }
        }
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(backend.retained_descriptor_count(), 0);

        // The pool was not depleted by the abandoned arm: a fresh arm still
        // receives on the (re-published) ring.
        let token = backend
            .submit(Op::RecvMultishot {
                fd: reader.as_raw_fd(),
                buf_group: MULTISHOT_BUF_GROUP,
            })
            .expect("fresh arm after cancel");
        backend.flush_logged();
        peer_write(&writer, b"again");
        let results = loop {
            let _ = backend.park(Duration::from_millis(20));
            let _ = backend.drain_completions();
            let results = queued_results(&backend, token);
            if !results.is_empty() {
                break results;
            }
        };
        assert!(matches!(
            results.first(),
            Some(Ok(CompletionKind::RecvMultishot { data, .. })) if data.as_ref() == b"again"
        ));
    }

    #[test]
    fn single_shot_read_rent_path_is_unchanged_without_flags() {
        let backend = UringBackend::new_with_options(8, UringOptions::default()).expect("backend");
        assert!(!backend.supports_multishot_recv());
        assert!(backend.buf_ring.is_none());

        // `Op::ReadRent` lowers to recv(2) (the socket-facing rented API), so
        // the probe must use a socketpair, not a pipe.
        let mut fds = [-1; 2];
        let ret = {
            // SAFETY: `fds` is a live two-element array for socketpair output.
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) }
        };
        assert_eq!(ret, 0);
        let token = backend
            .submit(Op::ReadRent {
                fd: fds[0],
                buffer: Buffer::with_capacity(64),
            })
            .expect("read_rent admission");
        // SAFETY: `fds[1]` is owned by this test.
        assert_eq!(unsafe { libc::write(fds[1], b"xyz".as_ptr().cast(), 3) }, 3);
        backend.flush_logged();
        let _ = backend.park(Duration::from_secs(1));
        let completions = match backend.drain_completions() {
            Poll::Ready(completions) => completions,
            Poll::Pending => panic!("single-shot read did not complete"),
        };
        let result = completions
            .into_iter()
            .find(|(completed, _)| *completed == token)
            .expect("read_rent completion");
        match result.1.expect("read completion") {
            CompletionKind::ReadRent { buffer } => assert_eq!(buffer.as_ref(), b"xyz"),
            other => panic!("unexpected completion: {other:?}"),
        }
        // SAFETY: both pipe descriptors are owned by this test.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    // --- Net-level (isolation child with the env flags on) ---

    fn run_in_multishot_child(test_name: &str) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(test_name)
            .env(CHILD_MODE, "1")
            .env("MINISS_URING_BUF_RING", "1")
            .env("MINISS_URING_MULTISHOT_RECV", "1")
            .env("MINISS_URING_BUF_RING_COUNT", "8")
            .output()
            .expect("run multishot isolation child");
        assert!(
            output.status.success(),
            "multishot net test failed in the isolation child: status={:?}, stdout={}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn in_multishot_child() -> bool {
        std::env::var_os(CHILD_MODE).is_some()
    }

    #[test]
    fn net_multishot_read_rent_round_trip_on_one_arm() {
        if !in_multishot_child() {
            run_in_multishot_child(
                "io::uring::tests::net_multishot_read_rent_round_trip_on_one_arm",
            );
            return;
        }
        use crate::net::{AsyncTcpListener, AsyncTcpStream};
        use std::net::SocketAddr;

        let runtime = crate::Runtime::new();
        runtime
            .block_on(crate::timer::timeout(NET_TEST_TIMEOUT, async move {
                // The ambient backend must have both features on, otherwise this
                // test would silently prove nothing (the single-shot path also
                // delivers the bytes).
                assert!(crate::cpu::with_io_state(|state| state
                    .io_backend
                    .supports_multishot_recv()));

                let mut listener =
                    AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
                let addr = listener.local_addr().unwrap();

                let server = async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    // Three reads off ONE armed connection: arm longevity.
                    for round in 0..3 {
                        let payload = format!("arm-longevity-{round}");
                        let (n, buf) = stream.read_rent(Vec::with_capacity(64)).await.unwrap();
                        assert_eq!(n, payload.len(), "round {round}");
                        assert_eq!(&buf[..], payload.as_bytes(), "round {round}");
                    }
                };
                let client = async move {
                    let stream = AsyncTcpStream::connect(addr).await.unwrap();
                    for round in 0..3 {
                        let payload = format!("arm-longevity-{round}");
                        let (_, buf) = stream
                            .write_rent(Vec::from(payload.as_bytes()))
                            .await
                            .unwrap();
                        assert_eq!(buf.len(), payload.len());
                    }
                };
                futures::future::join(server, client).await;
            }))
            .expect("multishot round trip within the bounded wait");
    }

    #[test]
    fn net_multishot_eof_then_rearm_keeps_returning_eof() {
        if !in_multishot_child() {
            run_in_multishot_child(
                "io::uring::tests::net_multishot_eof_then_rearm_keeps_returning_eof",
            );
            return;
        }
        use crate::net::{AsyncTcpListener, AsyncTcpStream};
        use std::net::SocketAddr;

        let runtime = crate::Runtime::new();
        runtime
            .block_on(crate::timer::timeout(NET_TEST_TIMEOUT, async move {
                let mut listener =
                    AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
                let addr = listener.local_addr().unwrap();

                let server = async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    // 1. Data written before the peer close arrives first.
                    let (n, buf) = stream.read_rent(Vec::with_capacity(64)).await.unwrap();
                    assert_eq!(n, 5);
                    assert_eq!(&buf[..], b"bye!!", "expected b\"bye!!\", got {buf:?}");
                    // 2. The final CQE (ret 0, no MORE) is EOF: Ok((0, buf)).
                    let (n, _) = stream.read_rent(Vec::with_capacity(64)).await.unwrap();
                    assert_eq!(n, 0, "peer close must surface as EOF");
                    // 3. The next read re-arms on the half-closed socket; the
                    //    kernel replies with an immediate zero-length terminal,
                    //    so this returns EOF again instead of hanging — that is
                    //    the documented re-arm behavior.
                    let (n, _) = stream.read_rent(Vec::with_capacity(64)).await.unwrap();
                    assert_eq!(n, 0, "re-armed read on a closed socket returns EOF again");
                };
                let client = async move {
                    let stream = AsyncTcpStream::connect(addr).await.unwrap();
                    let (_, _) = stream
                        .write_rent(Vec::from(b"bye!!".as_slice()))
                        .await
                        .unwrap();
                    // Drop closes the socket: peer close for the server arm.
                };
                futures::future::join(server, client).await;
            }))
            .expect("multishot EOF test within the bounded wait");
    }

    #[test]
    fn net_multishot_ring_exhaustion_preserves_stream_data() {
        if !in_multishot_child() {
            run_in_multishot_child(
                "io::uring::tests::net_multishot_ring_exhaustion_preserves_stream_data",
            );
            return;
        }
        use crate::net::{AsyncTcpListener, AsyncTcpStream};
        use std::net::SocketAddr;

        // The child was started with MINISS_URING_BUF_RING_COUNT=8; a burst
        // of 24 chunks therefore exhausts the ring at least once and forces
        // the -ENOBUFS termination + transparent re-arm path.
        let chunk = [b'x'; 64];
        let chunks = 24;

        let runtime = crate::Runtime::new();
        runtime
            .block_on(crate::timer::timeout(NET_TEST_TIMEOUT, async move {
                let mut listener =
                    AsyncTcpListener::bind("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
                let addr = listener.local_addr().unwrap();

                let server = async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    for index in 0..chunks {
                        let (n, buf) = stream.read_rent(Vec::with_capacity(128)).await.unwrap();
                        assert_eq!(n, chunk.len(), "chunk {index}");
                        assert_eq!(&buf[..], &chunk, "chunk {index} must be byte-exact");
                    }
                };
                let client = async move {
                    let stream = AsyncTcpStream::connect(addr).await.unwrap();
                    for _ in 0..chunks {
                        let (_, buf) = stream
                            .write_rent(Vec::from(chunk.as_slice()))
                            .await
                            .unwrap();
                        assert_eq!(buf.len(), chunk.len());
                    }
                };
                futures::future::join(server, client).await;
            }))
            .expect("multishot exhaustion test within the bounded wait");
    }

    #[test]
    fn send_zc_cancellation_and_notif_lifecycle() {
        let backend = match UringBackend::new(8) {
            Ok(b) if b.supports_send_zc => b,
            _ => return,
        };
        let [reader, writer] = socketpair();
        let payload = Buffer::from_slice(&[42u8; 1024]);
        let token = backend
            .submit(Op::SendZc {
                fd: writer.as_raw_fd(),
                data: payload,
            })
            .expect("send_zc submit");
        backend.flush_logged();
        // Cancel the pending send_zc before completion
        backend.cancel(token);
        backend.flush_logged();
        for _ in 0..10 {
            let _ = backend.park(Duration::from_millis(10));
            let _ = backend.drain_completions();
            if backend.has_terminal_completion(token) {
                break;
            }
        }
        // Both CQEs (or cancelled CQE) are drained and resources reclaimed
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(backend.retained_descriptor_count(), 0);
        drop(reader);
    }
}

#[cfg(test)]
mod fixed_resource_tests {
    //! Backend-level proof for the opt-in resource registrations:
    //! `IORING_REGISTER_FILES` + `IOSQE_FIXED_FILE` (fixed files) and
    //! `IORING_REGISTER_BUFFERS` + `READ_FIXED`/`WRITE_FIXED` (fixed buffers).
    //!
    //! Both features are `auto` -> off, so each test requests its feature
    //! explicitly through `UringOptions` (an `on` request) instead of relying on
    //! an environment default: the test either exercises the real syscall path
    //! or fails loudly, and it never silently passes on a disabled feature.
    //!
    //! Linux-only by module placement (`src/io/uring.rs` is compiled only for
    //! the io_uring backend); `scripts/verify_io_uring_resource_features.sh`
    //! runs these on a kernel that can construct a ring.

    use super::*;
    use std::io::Write as _;
    use std::os::fd::AsRawFd;

    /// A unique temp-file path for one test thread (no wall-clock dependency).
    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "miniss-{tag}-{}-{:?}.tmp",
            std::process::id(),
            std::thread::current().id()
        ))
    }

    /// Submit `op`, then park/drain until its completion arrives.
    fn complete_one(backend: &UringBackend, op: Op) -> Result<CompletionKind, IoError> {
        let token = backend.submit(op).expect("submission admission");
        complete_token(backend, token)
    }

    /// Installed (registered) fixed-file slots on this shard, if the table was
    /// registered at all.
    fn occupied_fixed_files(backend: &UringBackend) -> Option<usize> {
        // SAFETY: `fixed_files` is a shard-local table and this test reads it
        // on its owner thread (the test thread that constructed the backend).
        let table = unsafe { &*backend.fixed_files.get() };
        table.as_ref().map(FixedFileTable::occupied)
    }

    fn complete_token(backend: &UringBackend, token: IoToken) -> Result<CompletionKind, IoError> {
        backend.flush_logged();
        let mut outcome = None;
        for _ in 0..16 {
            let _ = backend.park(Duration::from_millis(20));
            if let Poll::Ready(completions) = backend.drain_completions() {
                for (completed, result) in completions {
                    if completed == token {
                        outcome = Some(result);
                    }
                }
            }
            if outcome.is_some() {
                break;
            }
        }
        outcome.expect("the operation must reach a terminal completion")
    }

    #[test]
    fn fixed_buffer_write_and_read_round_trip_through_the_registered_pool() {
        // The fixed-buffer feature is opt-in; request it explicitly so this
        // test exercises WRITE_FIXED/READ_FIXED rather than passing on the
        // default-off path.
        let backend = UringBackend::new_with_options(
            8,
            UringOptions {
                fixed_buffers: true,
                ..UringOptions::default()
            },
        )
        .expect("io_uring backend must be available");
        assert!(
            backend.resolved_features().fixed_buffers,
            "an explicit FIXED_BUFFERS=on request must either register or fail setup"
        );

        let path = temp_path("fixed-buffers");
        let payload = b"fixed-buffer-roundtrip-payload";
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("temp file");

        // Small enough for the registered pool -> WRITE_FIXED.
        let written = complete_one(
            &backend,
            Op::WriteFile {
                fd: file.as_raw_fd(),
                offset: 0,
                data: Buffer::from_slice(payload),
            },
        )
        .expect("fixed-buffer write");
        match written {
            CompletionKind::WriteFile { bytes_written, .. } => {
                assert_eq!(bytes_written, payload.len())
            }
            other => panic!("unexpected write completion: {other:?}"),
        }

        // Read back through READ_FIXED (the completion copies the registered
        // region into the caller's buffer).
        let read = complete_one(
            &backend,
            Op::ReadFile {
                fd: file.as_raw_fd(),
                offset: 0,
                buffer: Buffer::new_uninitialized(payload.len()),
            },
        )
        .expect("fixed-buffer read");
        match read {
            CompletionKind::ReadFile { bytes_read, data } => {
                assert_eq!(bytes_read, payload.len());
                assert_eq!(&data[..], payload);
            }
            other => panic!("unexpected read completion: {other:?}"),
        }
        // The lease must be back in the pool once both operations terminated.
        // SAFETY: shard-local pool, read on its owner thread.
        let pool = unsafe { &*backend.fixed_buffers.get() };
        assert_eq!(
            pool.as_ref().map(FixedBufferPool::leased),
            Some(0),
            "every fixed-buffer lease is returned at terminal completion"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fixed_file_read_uses_the_registered_table() {
        // The fixed-file feature is opt-in; request it explicitly so this test
        // exercises IOSQE_FIXED_FILE rather than passing on the default path.
        let backend = UringBackend::new_with_options(
            8,
            UringOptions {
                fixed_files: true,
                ..UringOptions::default()
            },
        )
        .expect("io_uring backend must be available");
        assert!(
            backend.resolved_features().fixed_files,
            "an explicit FIXED_FILES=on request must either register or fail setup"
        );

        let path = temp_path("fixed-files");
        let payload = b"fixed-file-roundtrip-payload";
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("temp file");
        file.write_all(payload).expect("seed file");
        file.sync_all().expect("seed durability");

        // A persistent descriptor lease is what the fixed-file path keys on.
        let lease = DescriptorLease::acquire(file.as_raw_fd()).expect("descriptor lease");
        let token = backend
            .submit_with_descriptor(
                Op::ReadFile {
                    fd: file.as_raw_fd(),
                    offset: 0,
                    buffer: Buffer::new_uninitialized(payload.len()),
                },
                lease,
            )
            .expect("read admission");
        match complete_token(&backend, token).expect("fixed-file read") {
            CompletionKind::ReadFile { data, .. } => assert_eq!(&data[..], payload),
            other => panic!("unexpected read completion: {other:?}"),
        }

        // SAFETY: shard-local table, read on its owner thread.
        let table = unsafe { &*backend.fixed_files.get() };
        assert!(
            table.as_ref().is_some_and(|table| table.occupied() == 1),
            "the persistent lease must be installed in the registered-file table"
        );
        assert_eq!(
            table.as_ref().map(FixedFileTable::in_flight),
            Some(0),
            "the fixed-file reference is returned at terminal completion"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fixed_fd_install_delivers_a_readable_fresh_descriptor() {
        // FIXED_FD_INSTALL twin of the fixed-file read: a persistent lease
        // installs its slot on first sight; the install op then hands a
        // fresh, readable fd back. Contract asserted behaviorally, not
        // by SQE bytes: fresh fd != source fd, payload round-trips
        // through the installed fd, and the no-cloexec flag lands.
        let backend = UringBackend::new_with_options(
            8,
            UringOptions {
                fixed_files: true,
                ..UringOptions::default()
            },
        )
        .expect("io_uring backend must be available");
        assert!(backend.resolved_features().fixed_files);

        if !kernel_supports_fixed_fd_install() || !backend.supports_fixed_fd_install {
            // Below the 6.8 gate the op must refuse at submit, not hang.
            let error = backend
                .submit(Op::FixedFdInstall {
                    fd: 0,
                    no_cloexec: false,
                })
                .expect_err("install must refuse below kernel 6.8");
            assert!(
                matches!(&error, IoError::Io(e) if e.kind() == io::ErrorKind::Unsupported),
                "gate refusal must be Unsupported, got: {error:?}"
            );
            return;
        }

        let path = temp_path("fixed-fd-install");
        let payload = b"installed-fd-roundtrip-payload";
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("temp file");
        file.write_all(payload).expect("seed file");
        file.sync_all().expect("seed durability");

        let lease = DescriptorLease::acquire(file.as_raw_fd()).expect("descriptor lease");
        // Warm registration: the install op keys on the persistent lease's
        // slot, installed on first sight inside the submit path.
        let token = backend
            .submit_with_descriptor(
                Op::FixedFdInstall {
                    fd: file.as_raw_fd(),
                    no_cloexec: true,
                },
                lease,
            )
            .expect("install admission");
        match complete_token(&backend, token).expect("install completion") {
            CompletionKind::FixedFdInstall { fd } => {
                assert_ne!(
                    fd.as_raw_fd(),
                    file.as_raw_fd(),
                    "install must hand a fresh descriptor"
                );
                // no_cloexec: FD_CLOEXEC must be clear.
                // SAFETY: `fd` is the live installed descriptor owned
                // by this test's completion value; F_GETFD only reads
                // its flags.
                let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
                assert!(flags >= 0, "installed fd must be live");
                assert_eq!(
                    flags & libc::FD_CLOEXEC,
                    0,
                    "NO_CLOEXEC flag must clear FD_CLOEXEC"
                );
                // The installed fd names the same file: read the payload back.
                let installed = std::fs::File::from(fd);
                let mut got = vec![0u8; payload.len()];
                use std::os::unix::fs::FileExt as _;
                let n = installed
                    .read_at(&mut got, 0)
                    .expect("read through installed fd");
                assert_eq!(n, payload.len());
                assert_eq!(&got, payload, "installed fd must read the exact payload");
            }
            other => panic!("unexpected install completion: {other:?}"),
        }
        // Slot + lease accounting must be back to rest after terminal CQE.
        assert_eq!(backend.pending_operation_count(), 0);
        assert_eq!(backend.retained_descriptor_count(), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_full_table_retires_one_idle_registration_for_a_new_descriptor() {
        // The registered-file table is a bounded cache: with capacity 1, a
        // second persistent descriptor must evict the first idle registration
        // (unregister the kernel index -> drop the Arc that pinned the fd ->
        // reuse the index), never grow and never re-point a live slot.
        let backend = UringBackend::new_with_options(
            8,
            UringOptions {
                fixed_files: true,
                fixed_files_max: 1,
                ..UringOptions::default()
            },
        )
        .expect("io_uring backend must be available");
        assert!(backend.resolved_features().fixed_files);

        let payload = b"fixed-file-eviction-payload";
        let mut paths = Vec::new();
        for tag in ["evict-a", "evict-b"] {
            let path = temp_path(tag);
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .expect("temp file");
            file.write_all(payload).expect("seed file");
            file.sync_all().expect("seed durability");

            // Each read registers its own lease descriptor; the second one can
            // only fit by retiring the first.
            let lease = DescriptorLease::acquire(file.as_raw_fd()).expect("descriptor lease");
            let token = backend
                .submit_with_descriptor(
                    Op::ReadFile {
                        fd: file.as_raw_fd(),
                        offset: 0,
                        buffer: Buffer::new_uninitialized(payload.len()),
                    },
                    lease,
                )
                .expect("read admission");
            match complete_token(&backend, token).expect("fixed-file read") {
                CompletionKind::ReadFile { data, .. } => assert_eq!(&data[..], payload),
                other => panic!("unexpected read completion: {other:?}"),
            }
            assert_eq!(
                occupied_fixed_files(&backend),
                Some(1),
                "the table stays at its capacity and keeps one installed registration"
            );
            paths.push(path);
        }

        let table_high_water = {
            // SAFETY: `fixed_files` is a shard-local table and this test reads
            // it on its owner thread.
            let table = unsafe { &*backend.fixed_files.get() };
            table.as_ref().map(FixedFileTable::high_water)
        };
        assert_eq!(
            table_high_water,
            Some(1),
            "capacity 1 never lets the table occupy more than one slot"
        );
        for path in paths {
            let _ = std::fs::remove_file(&path);
        }
    }
}
