//! Deterministic kernel model for the simulator.
//!
//! This module is the simulated machine under the production runtime:
//! [`SimIoProvider`] implements [`crate::io::IoProvider`] and [`SimDriver`]
//! implements [`crate::io::EventLoopDriver`], both backed by one [`SimKernel`]
//! on a virtual timeline. There are no OS descriptors, no threads, no
//! wall-clock reads and no syscalls: everything is driven from the simulator's
//! seeded decision stream.
//!
//! # What is modelled
//!
//! * **Pipes** (synthetic fd pairs): bounded byte queues with FIFO waiters,
//!   partial reads/writes, EOF on writer close and `EPIPE` on reader close.
//! * **Operations**, a subset of [`Op`]: `Nop`, `Close`, `KernelTimeout`,
//!   `ReadRent`, `WriteRent`, `WriteStatic`, `PollAdd` (one-shot). Any other
//!   op is rejected with `EOPNOTSUPP` before a token is allocated.
//! * **Two backend protocols** ([`IoProtocol`]): a completion backend
//!   (`io_uring`-like: `cancel()` publishes an `ECANCELED` terminal completion)
//!   and a readiness backend (`epoll`/`kqueue`-like: `cancel()` retires the op
//!   synchronously and no completion is published). Production
//!   `CpuIoState::cancel_and_discard`, `IoFuture`, `ReadinessArm`, the event
//!   loop and the ledger all run unmodified against both.
//! * **Faults** ([`SimFaults`]): per-op completion latency, submit rejection,
//!   injected I/O errors, short transfers, chunk caps, and shuffling of
//!   completions due at the same instant. Each fault draw is a journal entry.
//!
//! # Accounting
//!
//! Every submitted op is entered in the production [`crate::io::ResourceLedger`]
//! and removed when its terminal completion is drained (or when a readiness
//! cancel retires it), so the production quiescence equation
//! (`resource_balance().is_balanced_and_empty()` inside
//! `CoreTerminationSnapshot`) checks the simulator the same way it checks the
//! real backends.

use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use crate::buffer::Buffer;
use crate::io::{
    CompletionKind, DescriptorLease, IoError, IoProvider, IoToken, Op, ResourceBalanceSnapshot,
    ResourceLedger,
};
use crate::sim::fs::{AccessMode, NodeKind, SimFs, SIM_CWD};
use crate::sim::rng::DecisionSource;
use crate::sim::SimShared;

/// Capacity of a pipe created through `Op::Pipe` (matches Linux's default
/// 64 KiB pipe capacity; synthetic pipes created with `Simulator::open_pipe`
/// take an explicit capacity).
const SIM_PIPE_CAPACITY: usize = 64 * 1024;
const KNOWN_RESOLVE: u64 = crate::fs::RESOLVE_NO_XDEV
    | crate::fs::RESOLVE_NO_MAGICLINKS
    | crate::fs::RESOLVE_NO_SYMLINKS
    | crate::fs::RESOLVE_BENEATH
    | crate::fs::RESOLVE_IN_ROOT
    | crate::fs::RESOLVE_CACHED;

/// Completion backend protocol (`io_uring`-like): cancellation publishes a
/// terminal `ECANCELED` completion and [`IoProvider::uses_completion_io`] is
/// true. A `cancel()` returning false means the op is already terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoProtocol {
    /// Completion-based backend.
    Completion,
    /// Readiness backend (`epoll`/`kqueue`-like): `cancel()` retires the op
    /// synchronously and publishes no completion.
    Readiness,
}

/// Fault-injection knobs for one simulated run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimFaults {
    /// Inclusive latency range in microseconds drawn for every op that
    /// completes via a latency draw (`KernelTimeout` fires exactly at its
    /// deadline).
    pub latency_us: (u64, u64),
    /// Maximum bytes one read or write completion may transfer (`0` = no cap).
    pub max_io_chunk: usize,
    /// Percent chance a submission is rejected before admission (`ENOMEM`, no
    /// token allocated).
    pub reject_submit_pct: u8,
    /// Percent chance a read or write completes with an injected `EIO` instead
    /// of moving bytes.
    pub io_error_pct: u8,
    /// Percent chance a transfer that could move more than one byte moves a
    /// randomly chosen shorter prefix.
    pub short_io_pct: u8,
    /// Shuffle completions that are due at the same simulated instant.
    pub shuffle_ready: bool,
}

impl Default for SimFaults {
    fn default() -> Self {
        Self {
            latency_us: (1, 200),
            max_io_chunk: 0,
            reject_submit_pct: 0,
            io_error_pct: 0,
            short_io_pct: 0,
            shuffle_ready: true,
        }
    }
}

/// Observable outcome counters for one simulated run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimCounters {
    /// Tokens allocated (accepted submissions).
    pub submitted: u64,
    /// Submissions rejected by an injected fault (no token).
    pub rejected_submits: u64,
    /// Terminal completions delivered to the runtime (including `ECANCELED`
    /// cancel completions and `ETIME` timeouts, and readiness retirements).
    pub terminal_delivered: u64,
    /// Delivered completions with an `Ok` result.
    pub completed_ok: u64,
    /// Delivered completions with an `Err` result.
    pub completed_err: u64,
    /// Reads/writes that completed with an injected error.
    pub injected_io_errors: u64,
    /// Accepted cancellation requests (both protocols).
    pub cancel_requests: u64,
    /// Readiness-protocol cancellations retired synchronously (no completion).
    pub readiness_retirements: u64,
    /// `ECANCELED` completions delivered (completion protocol only).
    pub cancel_completions: u64,
    /// `KernelTimeout` ops that delivered `ETIME`.
    pub kernel_timeouts_delivered: u64,
    /// Reads/writes whose transfer was shorter than the max the pipe allowed.
    pub short_transfers: u64,
    /// Bytes moved into pipes.
    pub bytes_written: u64,
    /// Bytes moved out of pipes.
    pub bytes_read: u64,
    /// `park` calls on the simulated backend.
    pub parks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimResult {
    Ok { label: &'static str, detail: u64 },
    Err(i32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SimEvent {
    PipeOpened {
        at_us: u64,
        read_fd: i32,
        write_fd: i32,
        capacity: usize,
    },
    Submitted {
        at_us: u64,
        token: u64,
        op: &'static str,
    },
    SubmitRejected {
        at_us: u64,
        op: &'static str,
        errno: i32,
    },
    Completed {
        at_us: u64,
        token: u64,
        op: &'static str,
        result: SimResult,
    },
    Cancelled {
        at_us: u64,
        token: u64,
        delivered: bool,
    },
    Closed {
        at_us: u64,
        fd: i32,
    },
    Parked {
        at_us: u64,
        timeout_us: u64,
        ready: usize,
    },
}

fn digest_bytes(mut digest: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        digest ^= u64::from(*byte);
        digest = digest.wrapping_mul(0x0000_0100_0000_01B3);
    }
    digest
}

fn digest_u64(digest: u64, value: u64) -> u64 {
    digest_bytes(digest, &value.to_le_bytes())
}

fn digest_event(mut digest: u64, event: &SimEvent) -> u64 {
    match event {
        SimEvent::PipeOpened {
            at_us,
            read_fd,
            write_fd,
            capacity,
        } => {
            digest = digest_u64(digest, 1);
            digest = digest_u64(digest, *at_us);
            digest = digest_u64(digest, *read_fd as u64);
            digest = digest_u64(digest, *write_fd as u64);
            digest = digest_u64(digest, *capacity as u64);
        }
        SimEvent::Submitted { at_us, token, op } => {
            digest = digest_u64(digest, 2);
            digest = digest_u64(digest, *at_us);
            digest = digest_u64(digest, *token);
            digest = digest_bytes(digest, op.as_bytes());
        }
        SimEvent::SubmitRejected { at_us, op, errno } => {
            digest = digest_u64(digest, 3);
            digest = digest_u64(digest, *at_us);
            digest = digest_bytes(digest, op.as_bytes());
            digest = digest_u64(digest, *errno as u64);
        }
        SimEvent::Completed {
            at_us,
            token,
            op,
            result,
        } => {
            digest = digest_u64(digest, 4);
            digest = digest_u64(digest, *at_us);
            digest = digest_u64(digest, *token);
            digest = digest_bytes(digest, op.as_bytes());
            match result {
                SimResult::Ok { label, detail } => {
                    digest = digest_u64(digest, 1);
                    digest = digest_bytes(digest, label.as_bytes());
                    digest = digest_u64(digest, *detail);
                }
                SimResult::Err(errno) => {
                    digest = digest_u64(digest, 2);
                    digest = digest_u64(digest, *errno as u64);
                }
            }
        }
        SimEvent::Cancelled {
            at_us,
            token,
            delivered,
        } => {
            digest = digest_u64(digest, 5);
            digest = digest_u64(digest, *at_us);
            digest = digest_u64(digest, *token);
            digest = digest_u64(digest, u64::from(*delivered));
        }
        SimEvent::Closed { at_us, fd } => {
            digest = digest_u64(digest, 6);
            digest = digest_u64(digest, *at_us);
            digest = digest_u64(digest, *fd as u64);
        }
        SimEvent::Parked {
            at_us,
            timeout_us,
            ready,
        } => {
            digest = digest_u64(digest, 7);
            digest = digest_u64(digest, *at_us);
            digest = digest_u64(digest, *timeout_us);
            digest = digest_u64(digest, *ready as u64);
        }
    }
    digest
}

const DIGEST_SEED: u64 = 0xCBF2_9CE4_8422_2325;

fn io_error(errno: i32) -> IoError {
    IoError::Io(io::Error::from_raw_os_error(errno))
}

fn completion_label(kind: &CompletionKind) -> &'static str {
    match kind {
        CompletionKind::Nop => "nop",
        CompletionKind::Close => "close",
        CompletionKind::PollAdd { .. } => "poll_add",
        CompletionKind::ReadRent { .. } => "read_rent",
        CompletionKind::WriteRent { .. } => "write_rent",
        CompletionKind::Write { .. } => "write",
        CompletionKind::KernelTimeout => "kernel_timeout",
        CompletionKind::Read { .. } => "read",
        CompletionKind::ReadFile { .. } => "read_file",
        CompletionKind::WriteFile { .. } => "write_file",
        CompletionKind::WriteVectored { .. } => "write_vectored",
        CompletionKind::Fsync => "fsync",
        CompletionKind::Fdatasync => "fdatasync",
        CompletionKind::Fallocate => "fallocate",
        CompletionKind::SyncFileRange => "sync_file_range",
        CompletionKind::Statx(_) => "statx",
        CompletionKind::Ftruncate => "ftruncate",
        CompletionKind::Fadvise => "fadvise",
        CompletionKind::Madvise => "madvise",
        CompletionKind::UnlinkAt => "unlink_at",
        CompletionKind::MkdirAt => "mkdir_at",
        CompletionKind::RenameAt => "rename_at",
        CompletionKind::LinkAt => "link_at",
        CompletionKind::SymlinkAt => "symlink_at",
        CompletionKind::OpenAt { .. } => "open_at",
        CompletionKind::OpenAt2 { .. } => "open_at2",
        CompletionKind::Pipe { .. } => "pipe",
        CompletionKind::SetXattr => "set_xattr",
        CompletionKind::GetXattr { .. } => "get_xattr",
        CompletionKind::RemoveXattr => "remove_xattr",
        CompletionKind::ListXattr { .. } => "list_xattr",
        CompletionKind::FixedFdInstall { .. } => "fixed_fd_install",
        _ => "other",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndRole {
    Reader,
    Writer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimFdKind {
    Pipe {
        pipe: u32,
        role: EndRole,
    },
    File {
        inode: u64,
        access: AccessMode,
        append: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct SimFd {
    kind: SimFdKind,
    open: bool,
    /// Stable id used in the trace digest. Synthetic pipe fds keep their raw
    /// number (preserving the pipe-workload goldens); OS-backed placeholder
    /// fds get a simulator-assigned id so the digest never depends on the
    /// host process's fd numbering.
    canonical: u64,
}

#[derive(Debug)]
struct SimPipe {
    buf: VecDeque<u8>,
    capacity: usize,
    writer_open: bool,
    reader_open: bool,
    /// Pending op tokens waiting for this pipe, in submission order.
    waiters: Vec<u64>,
    /// Bytes ever written into the pipe (oracle: `written - read == buf.len()`).
    written: u64,
    /// Bytes ever read out of the pipe.
    read: u64,
}

#[derive(Debug)]
enum KernOp {
    Nop,
    Close {
        fd: i32,
    },
    KernelTimeout {
        duration_us: u64,
    },
    ReadRent {
        fd: i32,
        buffer: Buffer,
    },
    WriteRent {
        fd: i32,
        data: Buffer,
    },
    WriteStatic {
        fd: i32,
        data: &'static [u8],
    },
    PollAdd {
        fd: i32,
        events: u32,
    },
    OpenAt {
        dirfd: i32,
        path: std::ffi::CString,
        flags: i32,
        mode: u32,
    },
    OpenAt2 {
        dirfd: i32,
        path: std::ffi::CString,
        how: crate::io::BackendOpenHow,
    },
    Read {
        fd: i32,
        offset: u64,
        len: usize,
    },
    ReadFile {
        fd: i32,
        offset: u64,
        buffer: Buffer,
    },
    WriteFile {
        fd: i32,
        offset: u64,
        data: Buffer,
    },
    WriteVectored {
        fd: i32,
        offset: u64,
        shards: Vec<Buffer>,
    },
    Fsync {
        fd: i32,
    },
    Fdatasync {
        fd: i32,
    },
    Fallocate {
        fd: i32,
        offset: u64,
        len: u64,
        mode: i32,
    },
    Ftruncate {
        fd: i32,
        len: u64,
    },
    Statx {
        fd: i32,
        mask: u32,
    },
    Fadvise {
        fd: i32,
        offset: u64,
        len: u64,
        advice: i32,
    },
    SyncFileRange {
        fd: i32,
        offset: u64,
        nbytes: u32,
        flags: u32,
    },
    Madvise {
        addr: usize,
        len: usize,
        advice: i32,
    },
    UnlinkAt {
        dirfd: i32,
        path: std::ffi::CString,
        flags: i32,
    },
    MkdirAt {
        dirfd: i32,
        path: std::ffi::CString,
        mode: u32,
    },
    RenameAt {
        olddirfd: i32,
        oldpath: std::ffi::CString,
        newdirfd: i32,
        newpath: std::ffi::CString,
    },
    LinkAt {
        olddirfd: i32,
        oldpath: std::ffi::CString,
        newdirfd: i32,
        newpath: std::ffi::CString,
    },
    SymlinkAt {
        target: std::ffi::CString,
        newdirfd: i32,
        linkpath: std::ffi::CString,
    },
    Pipe {
        flags: u32,
    },
    SetXattr {
        fd: i32,
        name: std::ffi::CString,
        value: Vec<u8>,
        flags: i32,
    },
    GetXattr {
        fd: i32,
        name: std::ffi::CString,
        buf_len: usize,
    },
    RemoveXattr {
        fd: i32,
        name: std::ffi::CString,
    },
    ListXattr {
        fd: i32,
        buf_len: usize,
    },
    SetXattrAt {
        path: std::ffi::CString,
        name: std::ffi::CString,
        value: Vec<u8>,
        flags: i32,
    },
    GetXattrAt {
        path: std::ffi::CString,
        name: std::ffi::CString,
        buf_len: usize,
    },
    FixedFdInstall {
        fd: i32,
        no_cloexec: bool,
    },
}

impl KernOp {
    fn label(&self) -> &'static str {
        match self {
            Self::Nop => "nop",
            Self::Close { .. } => "close",
            Self::KernelTimeout { .. } => "kernel_timeout",
            Self::ReadRent { .. } => "read_rent",
            Self::WriteRent { .. } => "write_rent",
            Self::WriteStatic { .. } => "write_static",
            Self::PollAdd { .. } => "poll_add",
            Self::OpenAt { .. } => "open_at",
            Self::OpenAt2 { .. } => "open_at2",
            Self::Read { .. } => "read",
            Self::ReadFile { .. } => "read_file",
            Self::WriteFile { .. } => "write_file",
            Self::WriteVectored { .. } => "write_vectored",
            Self::Fsync { .. } => "fsync",
            Self::Fdatasync { .. } => "fdatasync",
            Self::Fallocate { .. } => "fallocate",
            Self::Ftruncate { .. } => "ftruncate",
            Self::Statx { .. } => "statx",
            Self::Fadvise { .. } => "fadvise",
            Self::SyncFileRange { .. } => "sync_file_range",
            Self::Madvise { .. } => "madvise",
            Self::UnlinkAt { .. } => "unlink_at",
            Self::MkdirAt { .. } => "mkdir_at",
            Self::RenameAt { .. } => "rename_at",
            Self::LinkAt { .. } => "link_at",
            Self::SymlinkAt { .. } => "symlink_at",
            Self::Pipe { .. } => "pipe",
            Self::SetXattr { .. } => "set_xattr",
            Self::GetXattr { .. } => "get_xattr",
            Self::RemoveXattr { .. } => "remove_xattr",
            Self::ListXattr { .. } => "list_xattr",
            Self::SetXattrAt { .. } => "set_xattr_at",
            Self::GetXattrAt { .. } => "get_xattr_at",
            Self::FixedFdInstall { .. } => "fixed_fd_install",
        }
    }
}

#[derive(Debug)]
struct OpEntry {
    token: IoToken,
    op: KernOp,
    /// The kernel has not seen this op yet (submitted, not flushed).
    queued: bool,
    /// Deadline of a waiting `KernelTimeout` (microseconds since origin).
    deadline_us: Option<u64>,
    /// Terminal result is ready at this instant (microseconds since origin).
    ready_at_us: Option<u64>,
    /// Terminal result waiting for the runtime to drain it.
    result: Option<Result<CompletionKind, IoError>>,
    /// Submission order (tie-breaker for deterministic completion order).
    seq: u64,
    /// In-flight descriptor lease handed in through `submit_with_descriptor`.
    /// Retained until the terminal completion drains (or a readiness cancel
    /// retires the op), so the descriptor stays alive across the flight and
    /// the production descriptor-lease ledger is exercised.
    lease: Option<DescriptorLease>,
}

#[derive(Debug)]
enum PipeAction {
    Read { available: usize, cap: usize },
    ReadEof,
    Write { space: usize },
    WriteEpipe,
    Poll { events: u32 },
    Err(i32),
}

#[derive(Debug)]
pub(crate) struct SimKernel {
    origin: Instant,
    now_us: u64,
    protocol: IoProtocol,
    faults: SimFaults,
    decisions: DecisionSource,
    next_token: u64,
    next_fd: i32,
    next_pipe: u32,
    next_seq: u64,
    fds: BTreeMap<i32, SimFd>,
    pipes: BTreeMap<u32, SimPipe>,
    ops: BTreeMap<u64, OpEntry>,
    ledger: ResourceLedger,
    counters: SimCounters,
    digest: u64,
    events: usize,
    /// Simulated persistent filesystem ("disk") shared by every descriptor and
    /// op of this shard's world.
    fs: SimFs,
    /// Next canonical fd id for OS-backed placeholder descriptors (trace only).
    next_canonical_fd: u64,
}

impl SimKernel {
    pub(crate) fn new(
        origin: Instant,
        protocol: IoProtocol,
        faults: SimFaults,
        decisions: DecisionSource,
    ) -> Self {
        Self {
            origin,
            now_us: 0,
            protocol,
            faults,
            decisions,
            next_token: 1,
            next_fd: 1000,
            next_pipe: 1,
            next_seq: 0,
            fds: BTreeMap::new(),
            pipes: BTreeMap::new(),
            ops: BTreeMap::new(),
            ledger: ResourceLedger::default(),
            counters: SimCounters::default(),
            digest: DIGEST_SEED,
            events: 0,
            fs: SimFs::new(),
            next_canonical_fd: 1_000_000,
        }
    }

    pub(crate) fn now_us(&self) -> u64 {
        self.now_us
    }

    pub(crate) fn now_instant(&self) -> Instant {
        self.origin + Duration::from_micros(self.now_us)
    }

    pub(crate) fn trace_digest(&self) -> u64 {
        self.digest
    }

    pub(crate) fn event_count(&self) -> usize {
        self.events
    }

    pub(crate) fn counters(&self) -> SimCounters {
        self.counters
    }

    pub(crate) fn decisions(&self) -> &[u64] {
        self.decisions.recorded()
    }

    pub(crate) fn next_decision(&mut self) -> u64 {
        self.decisions.next()
    }

    pub(crate) fn random_below(&mut self, upper: u64) -> u64 {
        self.decisions.below(upper)
    }

    pub(crate) fn has_timed_events(&self) -> bool {
        self.next_event_us().is_some()
    }

    fn record(&mut self, event: SimEvent) {
        self.digest = digest_event(self.digest, &event);
        self.events += 1;
    }

    fn draw_latency_us(&mut self) -> u64 {
        let (lo, hi) = self.faults.latency_us;
        self.decisions.range_inclusive(lo, hi)
    }

    fn next_event_us(&self) -> Option<u64> {
        self.ops
            .values()
            .filter_map(|entry| entry.ready_at_us.or(entry.deadline_us))
            .min()
    }

    fn ready_count(&self) -> usize {
        self.ops
            .values()
            .filter(|entry| {
                entry.result.is_some() && entry.ready_at_us.is_some_and(|at| at <= self.now_us)
            })
            .count()
    }

    pub(crate) fn open_pipe(&mut self, capacity: usize) -> (i32, i32) {
        let capacity = capacity.max(1);
        let pipe_id = self.next_pipe;
        self.next_pipe += 1;
        let read_fd = self.next_fd;
        let write_fd = self.next_fd + 1;
        self.next_fd += 2;
        self.pipes.insert(
            pipe_id,
            SimPipe {
                buf: VecDeque::new(),
                capacity,
                writer_open: true,
                reader_open: true,
                waiters: Vec::new(),
                written: 0,
                read: 0,
            },
        );
        self.fds.insert(
            read_fd,
            SimFd {
                kind: SimFdKind::Pipe {
                    pipe: pipe_id,
                    role: EndRole::Reader,
                },
                open: true,
                canonical: read_fd as u64,
            },
        );
        self.fds.insert(
            write_fd,
            SimFd {
                kind: SimFdKind::Pipe {
                    pipe: pipe_id,
                    role: EndRole::Writer,
                },
                open: true,
                canonical: write_fd as u64,
            },
        );
        self.record(SimEvent::PipeOpened {
            at_us: self.now_us,
            read_fd,
            write_fd,
            capacity,
        });
        (read_fd, write_fd)
    }

    fn submit(&mut self, op: Op) -> Result<IoToken, IoError> {
        self.submit_with_lease(op, None)
    }

    fn submit_with_lease(
        &mut self,
        op: Op,
        lease: Option<DescriptorLease>,
    ) -> Result<IoToken, IoError> {
        let kern_op = match op {
            Op::Nop => KernOp::Nop,
            Op::Close { fd } => KernOp::Close { fd },
            Op::KernelTimeout { duration } => KernOp::KernelTimeout {
                duration_us: duration.as_micros().min(u128::from(u64::MAX)) as u64,
            },
            Op::ReadRent { fd, buffer } => KernOp::ReadRent { fd, buffer },
            Op::WriteRent { fd, data } => KernOp::WriteRent { fd, data },
            Op::WriteStatic { fd, data } => KernOp::WriteStatic { fd, data },
            Op::PollAdd { fd, events, .. } => KernOp::PollAdd { fd, events },
            Op::OpenAt {
                dirfd,
                path,
                flags,
                mode,
            } => KernOp::OpenAt {
                dirfd,
                path,
                flags,
                mode,
            },
            Op::OpenAt2 { dirfd, path, how } => KernOp::OpenAt2 { dirfd, path, how },
            Op::Read { fd, offset, len } => KernOp::Read { fd, offset, len },
            Op::ReadFile { fd, offset, buffer } => KernOp::ReadFile { fd, offset, buffer },
            Op::WriteFile { fd, offset, data } => KernOp::WriteFile { fd, offset, data },
            Op::WriteVectored { fd, offset, shards } => KernOp::WriteVectored {
                fd,
                offset,
                shards: shards.into_iter().collect(),
            },
            Op::Fsync { fd } => KernOp::Fsync { fd },
            Op::Fdatasync { fd } => KernOp::Fdatasync { fd },
            Op::Fallocate {
                fd,
                offset,
                len,
                mode,
            } => KernOp::Fallocate {
                fd,
                offset,
                len,
                mode,
            },
            Op::Ftruncate { fd, len } => KernOp::Ftruncate { fd, len },
            Op::Statx { fd, mask } => KernOp::Statx { fd, mask },
            Op::Fadvise {
                fd,
                offset,
                len,
                advice,
            } => KernOp::Fadvise {
                fd,
                offset,
                len,
                advice,
            },
            Op::SyncFileRange {
                fd,
                offset,
                nbytes,
                flags,
            } => KernOp::SyncFileRange {
                fd,
                offset,
                nbytes,
                flags,
            },
            Op::Madvise { addr, len, advice } => KernOp::Madvise { addr, len, advice },
            Op::UnlinkAt { dirfd, path, flags } => KernOp::UnlinkAt { dirfd, path, flags },
            Op::MkdirAt { dirfd, path, mode } => KernOp::MkdirAt { dirfd, path, mode },
            Op::RenameAt {
                olddirfd,
                oldpath,
                newdirfd,
                newpath,
            } => KernOp::RenameAt {
                olddirfd,
                oldpath,
                newdirfd,
                newpath,
            },
            Op::LinkAt {
                olddirfd,
                oldpath,
                newdirfd,
                newpath,
            } => KernOp::LinkAt {
                olddirfd,
                oldpath,
                newdirfd,
                newpath,
            },
            Op::SymlinkAt {
                target,
                newdirfd,
                linkpath,
            } => KernOp::SymlinkAt {
                target,
                newdirfd,
                linkpath,
            },
            Op::Pipe { flags } => KernOp::Pipe { flags },
            Op::SetXattr {
                fd,
                name,
                value,
                flags,
            } => KernOp::SetXattr {
                fd,
                name,
                value,
                flags,
            },
            Op::GetXattr { fd, name, buf_len } => KernOp::GetXattr { fd, name, buf_len },
            Op::RemoveXattr { fd, name } => KernOp::RemoveXattr { fd, name },
            Op::ListXattr { fd, buf_len } => KernOp::ListXattr { fd, buf_len },
            Op::SetXattrAt {
                path,
                name,
                value,
                flags,
            } => KernOp::SetXattrAt {
                path,
                name,
                value,
                flags,
            },
            Op::GetXattrAt {
                path,
                name,
                buf_len,
            } => KernOp::GetXattrAt {
                path,
                name,
                buf_len,
            },
            Op::FixedFdInstall { fd, no_cloexec } => KernOp::FixedFdInstall { fd, no_cloexec },
            _ => return Err(io_error(libc::EOPNOTSUPP)),
        };

        let reject_pct = self.faults.reject_submit_pct;
        if self.decisions.chance_pct(reject_pct) {
            let label = kern_op.label();
            self.counters.rejected_submits += 1;
            self.record(SimEvent::SubmitRejected {
                at_us: self.now_us,
                op: label,
                errno: libc::ENOMEM,
            });
            return Err(io_error(libc::ENOMEM));
        }

        let id = self.next_token;
        self.next_token += 1;
        let token = IoToken::from_id(id);
        let seq = self.next_seq;
        self.next_seq += 1;
        let label = kern_op.label();
        let has_lease = lease.is_some();
        self.ops.insert(
            id,
            OpEntry {
                token,
                op: kern_op,
                queued: true,
                deadline_us: None,
                ready_at_us: None,
                result: None,
                seq,
                lease,
            },
        );
        self.ledger.op_acquired();
        if has_lease {
            self.ledger.lease_acquired();
        }
        self.counters.submitted += 1;
        self.record(SimEvent::Submitted {
            at_us: self.now_us,
            token: id,
            op: label,
        });
        Ok(token)
    }

    fn flush(&mut self) {
        let mut queued: Vec<(u64, u64)> = self
            .ops
            .iter()
            .filter_map(|(&id, entry)| entry.queued.then_some((entry.seq, id)))
            .collect();
        queued.sort_unstable();
        for (_, id) in queued {
            if let Some(entry) = self.ops.remove(&id) {
                self.start_op(entry);
            }
        }
    }

    fn start_op(&mut self, mut entry: OpEntry) {
        entry.queued = false;
        let op = std::mem::replace(&mut entry.op, KernOp::Nop);
        match op {
            KernOp::Nop => {
                entry.op = KernOp::Nop;
                self.schedule_completion(entry, Ok(CompletionKind::Nop));
            }
            KernOp::KernelTimeout { duration_us } => {
                entry.op = KernOp::KernelTimeout { duration_us };
                if duration_us == 0 {
                    let now = self.now_us;
                    Self::set_ready(&mut entry, now, Err(io_error(libc::ETIME)));
                    self.finish(entry);
                } else {
                    entry.deadline_us = Some(self.now_us.saturating_add(duration_us));
                    self.finish(entry);
                }
            }
            KernOp::ReadRent { fd, buffer } => {
                self.start_pipe_wait(entry, KernOp::ReadRent { fd, buffer }, fd);
            }
            KernOp::WriteRent { fd, data } => {
                self.start_pipe_wait(entry, KernOp::WriteRent { fd, data }, fd);
            }
            KernOp::WriteStatic { fd, data } => {
                self.start_pipe_wait(entry, KernOp::WriteStatic { fd, data }, fd);
            }
            KernOp::PollAdd { fd, events } => {
                self.start_pipe_wait(entry, KernOp::PollAdd { fd, events }, fd);
            }
            KernOp::ReadFile { fd, offset, buffer } => {
                self.start_read_file(entry, fd, offset, buffer);
            }
            KernOp::WriteFile { fd, offset, data } => {
                self.start_write_file(entry, fd, offset, data);
            }
            KernOp::WriteVectored { fd, offset, shards } => {
                let result = self.execute_write_vectored(fd, offset, shards);
                entry.op = KernOp::WriteVectored {
                    fd,
                    offset,
                    shards: Vec::new(),
                };
                self.schedule_completion(entry, result);
            }
            KernOp::Read { fd, offset, len } => {
                let result = self.execute_read_legacy(fd, offset, len);
                entry.op = KernOp::Read { fd, offset, len };
                self.schedule_completion(entry, result);
            }
            other => {
                let result = self.execute_control_op(&other);
                entry.op = other;
                self.schedule_completion(entry, result);
            }
        }
    }

    fn start_pipe_wait(&mut self, mut entry: OpEntry, op: KernOp, fd: i32) {
        entry.op = op;
        let Some(sim_fd) = self.fds.get(&fd).copied() else {
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        };
        if !sim_fd.open {
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        }
        let SimFdKind::Pipe { pipe, .. } = sim_fd.kind else {
            self.schedule_completion(entry, Err(io_error(libc::EOPNOTSUPP)));
            return;
        };
        let id = entry.token.id();
        self.ops.insert(id, entry);
        let Some(pipe_state) = self.pipes.get_mut(&pipe) else {
            if let Some(entry) = self.ops.remove(&id) {
                self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            }
            return;
        };
        pipe_state.waiters.push(id);
        self.pump_pipe(pipe);
    }

    fn start_read_file(&mut self, mut entry: OpEntry, fd: i32, offset: u64, buffer: Buffer) {
        let Some(sim_fd) = self.fds.get(&fd).copied() else {
            entry.op = KernOp::ReadFile { fd, offset, buffer };
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        };
        if !sim_fd.open {
            entry.op = KernOp::ReadFile { fd, offset, buffer };
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        }
        match sim_fd.kind {
            SimFdKind::Pipe { pipe, .. } => {
                entry.op = KernOp::ReadFile { fd, offset, buffer };
                let id = entry.token.id();
                self.ops.insert(id, entry);
                let Some(pipe_state) = self.pipes.get_mut(&pipe) else {
                    if let Some(entry) = self.ops.remove(&id) {
                        self.schedule_completion(entry, Err(io_error(libc::EBADF)));
                    }
                    return;
                };
                pipe_state.waiters.push(id);
                self.pump_pipe(pipe);
            }
            SimFdKind::File { inode, access, .. } => {
                let result = self.execute_read_file(inode, access, offset, buffer);
                entry.op = KernOp::ReadFile {
                    fd,
                    offset,
                    buffer: Buffer::empty(),
                };
                self.schedule_completion(entry, result);
            }
        }
    }

    fn start_write_file(&mut self, mut entry: OpEntry, fd: i32, offset: u64, data: Buffer) {
        let Some(sim_fd) = self.fds.get(&fd).copied() else {
            entry.op = KernOp::WriteFile { fd, offset, data };
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        };
        if !sim_fd.open {
            entry.op = KernOp::WriteFile { fd, offset, data };
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        }
        match sim_fd.kind {
            SimFdKind::Pipe { pipe, .. } => {
                entry.op = KernOp::WriteFile { fd, offset, data };
                let id = entry.token.id();
                self.ops.insert(id, entry);
                let Some(pipe_state) = self.pipes.get_mut(&pipe) else {
                    if let Some(entry) = self.ops.remove(&id) {
                        self.schedule_completion(entry, Err(io_error(libc::EBADF)));
                    }
                    return;
                };
                pipe_state.waiters.push(id);
                self.pump_pipe(pipe);
            }
            SimFdKind::File {
                inode,
                access,
                append,
            } => {
                let result = self.execute_write_file(inode, access, append, offset, data);
                entry.op = KernOp::WriteFile {
                    fd,
                    offset,
                    data: Buffer::empty(),
                };
                self.schedule_completion(entry, result);
            }
        }
    }

    fn execute_read_file(
        &mut self,
        inode: u64,
        access: AccessMode,
        offset: u64,
        buffer: Buffer,
    ) -> Result<CompletionKind, IoError> {
        if !access.can_read() {
            return Err(io_error(libc::EBADF));
        }
        if self.inject_io_error() {
            return Err(io_error(libc::EIO));
        }
        let cap = buffer.read_window();
        let available = match self.fs.file_len(inode) {
            Ok(len) => len.saturating_sub(offset).min(cap as u64) as usize,
            Err(errno) => return Err(io_error(errno)),
        };
        let want = self.shape_transfer(available);
        let now = self.now_us;
        let bytes = self.fs.read(inode, offset, want, now).map_err(io_error)?;
        let bytes_read = bytes.len();
        self.counters.bytes_read += bytes_read as u64;
        let buffer = fill_read_buffer(buffer, &bytes)?;
        Ok(CompletionKind::ReadFile {
            bytes_read,
            data: buffer,
        })
    }

    fn execute_write_file(
        &mut self,
        inode: u64,
        access: AccessMode,
        append: bool,
        offset: u64,
        data: Buffer,
    ) -> Result<CompletionKind, IoError> {
        if !access.can_write() {
            return Err(io_error(libc::EBADF));
        }
        if self.inject_io_error() {
            return Err(io_error(libc::EIO));
        }
        let want = self.shape_transfer(data.len());
        let now = self.now_us;
        let written = {
            let slice = &data.as_ref()[..want];
            self.fs
                .write(inode, offset, slice, append, now)
                .map_err(io_error)?
        };
        self.counters.bytes_written += written as u64;
        Ok(CompletionKind::WriteFile {
            bytes_written: written,
            data,
        })
    }

    fn execute_write_vectored(
        &mut self,
        fd: i32,
        offset: u64,
        shards: Vec<Buffer>,
    ) -> Result<CompletionKind, IoError> {
        let (inode, access, append) = self.file_desc(fd).map_err(io_error)?;
        if !access.can_write() {
            return Err(io_error(libc::EBADF));
        }
        if self.inject_io_error() {
            return Err(io_error(libc::EIO));
        }
        let total: usize = shards.iter().map(Buffer::len).sum();
        let want = self.shape_transfer(total);
        let now = self.now_us;
        let mut remaining = want;
        let mut written = 0usize;
        for shard in &shards {
            if remaining == 0 {
                break;
            }
            let take = shard.len().min(remaining);
            let slice = &shard.as_ref()[..take];
            let n = self
                .fs
                .write(
                    inode,
                    offset.saturating_add(written as u64),
                    slice,
                    append,
                    now,
                )
                .map_err(io_error)?;
            written += n;
            remaining -= n;
        }
        self.counters.bytes_written += written as u64;
        Ok(CompletionKind::WriteVectored {
            bytes_written: written,
            shards: shards.into_iter().collect(),
        })
    }

    fn execute_read_legacy(
        &mut self,
        fd: i32,
        offset: u64,
        len: usize,
    ) -> Result<CompletionKind, IoError> {
        let (inode, access, _) = self.file_desc(fd).map_err(io_error)?;
        if !access.can_read() {
            return Err(io_error(libc::EBADF));
        }
        if self.inject_io_error() {
            return Err(io_error(libc::EIO));
        }
        let available = match self.fs.file_len(inode) {
            Ok(file_len) => file_len.saturating_sub(offset).min(len as u64) as usize,
            Err(errno) => return Err(io_error(errno)),
        };
        let want = self.shape_transfer(available);
        let now = self.now_us;
        let bytes = self.fs.read(inode, offset, want, now).map_err(io_error)?;
        let bytes_read = bytes.len();
        self.counters.bytes_read += bytes_read as u64;
        Ok(CompletionKind::Read {
            bytes_read,
            data: Buffer::from_slice(&bytes),
        })
    }

    fn execute_control_op(&mut self, op: &KernOp) -> Result<CompletionKind, IoError> {
        let now = self.now_us;
        match op {
            KernOp::Close { fd } => {
                let open = self.fds.get(fd).is_some_and(|sim_fd| sim_fd.open);
                if !open {
                    return Err(io_error(libc::EBADF));
                }
                self.close_fd(*fd);
                Ok(CompletionKind::Close)
            }
            KernOp::OpenAt {
                dirfd,
                path,
                flags,
                mode,
            } => {
                let base = self.dir_base(*dirfd).map_err(io_error)?;
                let path = path_str(path)?;
                let spec = self
                    .fs
                    .open(&base, path, *flags, *mode, 0, now)
                    .map_err(io_error)?;
                let (owned, _) = self.alloc_placeholder_fd(SimFdKind::File {
                    inode: spec.inode,
                    access: spec.access,
                    append: spec.append,
                })?;
                Ok(CompletionKind::OpenAt { fd: owned })
            }
            KernOp::OpenAt2 { dirfd, path, how } => {
                if how.resolve & !KNOWN_RESOLVE != 0 || how.flags > u64::from(u32::MAX) {
                    return Err(io_error(libc::EINVAL));
                }
                let base = self.dir_base(*dirfd).map_err(io_error)?;
                let path = path_str(path)?;
                let spec = self
                    .fs
                    .open(
                        &base,
                        path,
                        how.flags as i32,
                        how.mode as u32,
                        how.resolve,
                        now,
                    )
                    .map_err(io_error)?;
                let (owned, _) = self.alloc_placeholder_fd(SimFdKind::File {
                    inode: spec.inode,
                    access: spec.access,
                    append: spec.append,
                })?;
                Ok(CompletionKind::OpenAt2 { fd: owned })
            }
            KernOp::Pipe { flags } => {
                let _ = flags;
                self.create_sim_pipe()
            }
            KernOp::Fsync { fd } => {
                let _ = self.file_desc(*fd).map_err(io_error)?;
                Ok(CompletionKind::Fsync)
            }
            KernOp::Fdatasync { fd } => {
                let _ = self.file_desc(*fd).map_err(io_error)?;
                Ok(CompletionKind::Fdatasync)
            }
            KernOp::Fallocate {
                fd,
                offset,
                len,
                mode,
            } => {
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                self.fs
                    .fallocate(inode, *offset, *len, *mode, now)
                    .map_err(io_error)?;
                Ok(CompletionKind::Fallocate)
            }
            KernOp::Ftruncate { fd, len } => {
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                self.fs.truncate(inode, *len, now).map_err(io_error)?;
                Ok(CompletionKind::Ftruncate)
            }
            KernOp::Statx { fd, mask } => {
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                let metadata = self.fs.metadata(inode, *mask).map_err(io_error)?;
                Ok(CompletionKind::Statx(metadata))
            }
            KernOp::Fadvise {
                fd,
                offset,
                len,
                advice,
            } => {
                let _ = (offset, len);
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                self.fs.fadvise(inode, *advice).map_err(io_error)?;
                Ok(CompletionKind::Fadvise)
            }
            KernOp::SyncFileRange {
                fd,
                offset,
                nbytes,
                flags,
            } => {
                let _ = (offset, nbytes);
                let _ = self.file_desc(*fd).map_err(io_error)?;
                if flags & !0x7 != 0 {
                    return Err(io_error(libc::EINVAL));
                }
                Ok(CompletionKind::SyncFileRange)
            }
            KernOp::Madvise { addr, len, advice } => {
                let _ = (addr, len);
                match *advice {
                    0 | 1 | 2 | 3 | 4 | 8 | 14 | 15 => Ok(CompletionKind::Madvise),
                    _ => Err(io_error(libc::EINVAL)),
                }
            }
            KernOp::UnlinkAt { dirfd, path, flags } => {
                let base = self.dir_base(*dirfd).map_err(io_error)?;
                let path = path_str(path)?;
                self.fs.unlink(&base, path, *flags, now).map_err(io_error)?;
                Ok(CompletionKind::UnlinkAt)
            }
            KernOp::MkdirAt { dirfd, path, mode } => {
                let base = self.dir_base(*dirfd).map_err(io_error)?;
                let path = path_str(path)?;
                self.fs.mkdir(&base, path, *mode, now).map_err(io_error)?;
                Ok(CompletionKind::MkdirAt)
            }
            KernOp::RenameAt {
                olddirfd,
                oldpath,
                newdirfd,
                newpath,
            } => {
                let old_base = self.dir_base(*olddirfd).map_err(io_error)?;
                let new_base = self.dir_base(*newdirfd).map_err(io_error)?;
                let old_path = path_str(oldpath)?;
                let new_path = path_str(newpath)?;
                self.fs
                    .rename(&old_base, old_path, &new_base, new_path, now)
                    .map_err(io_error)?;
                Ok(CompletionKind::RenameAt)
            }
            KernOp::LinkAt {
                olddirfd,
                oldpath,
                newdirfd,
                newpath,
            } => {
                let old_base = self.dir_base(*olddirfd).map_err(io_error)?;
                let new_base = self.dir_base(*newdirfd).map_err(io_error)?;
                let old_path = path_str(oldpath)?;
                let new_path = path_str(newpath)?;
                self.fs
                    .link(&old_base, old_path, &new_base, new_path, now)
                    .map_err(io_error)?;
                Ok(CompletionKind::LinkAt)
            }
            KernOp::SymlinkAt {
                target,
                newdirfd,
                linkpath,
            } => {
                let base = self.dir_base(*newdirfd).map_err(io_error)?;
                let target = path_str(target)?;
                let linkpath = path_str(linkpath)?;
                self.fs
                    .symlink(target, &base, linkpath, now)
                    .map_err(io_error)?;
                Ok(CompletionKind::SymlinkAt)
            }
            KernOp::SetXattr {
                fd,
                name,
                value,
                flags,
            } => {
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                let name = name_str(name)?;
                self.fs
                    .set_xattr(inode, name, value, *flags, now)
                    .map_err(io_error)?;
                Ok(CompletionKind::SetXattr)
            }
            KernOp::GetXattr { fd, name, buf_len } => {
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                let name = name_str(name)?;
                let value = self.fs.get_xattr(inode, name, *buf_len).map_err(io_error)?;
                Ok(CompletionKind::GetXattr { value })
            }
            KernOp::RemoveXattr { fd, name } => {
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                let name = name_str(name)?;
                self.fs.remove_xattr(inode, name, now).map_err(io_error)?;
                Ok(CompletionKind::RemoveXattr)
            }
            KernOp::ListXattr { fd, buf_len } => {
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                let value = self.fs.list_xattr(inode, *buf_len).map_err(io_error)?;
                Ok(CompletionKind::ListXattr { value })
            }
            KernOp::SetXattrAt {
                path,
                name,
                value,
                flags,
            } => {
                let inode = self.path_inode(path)?;
                let name = name_str(name)?;
                self.fs
                    .set_xattr(inode, name, value, *flags, now)
                    .map_err(io_error)?;
                Ok(CompletionKind::SetXattr)
            }
            KernOp::GetXattrAt {
                path,
                name,
                buf_len,
            } => {
                let inode = self.path_inode(path)?;
                let name = name_str(name)?;
                let value = self.fs.get_xattr(inode, name, *buf_len).map_err(io_error)?;
                Ok(CompletionKind::GetXattr { value })
            }
            KernOp::FixedFdInstall { fd, no_cloexec } => {
                let _ = no_cloexec;
                let SimFdKind::File {
                    inode,
                    access,
                    append,
                } = self.fd_kind(*fd).map_err(io_error)?
                else {
                    return Err(io_error(libc::EOPNOTSUPP));
                };
                let (owned, _) = self.alloc_placeholder_fd(SimFdKind::File {
                    inode,
                    access,
                    append,
                })?;
                Ok(CompletionKind::FixedFdInstall { fd: owned })
            }
            _ => Err(io_error(libc::EOPNOTSUPP)),
        }
    }

    fn alloc_placeholder_fd(&mut self, kind: SimFdKind) -> Result<(OwnedFd, i32), IoError> {
        let file = std::fs::File::open("/dev/null").map_err(IoError::Io)?;
        let owned = OwnedFd::from(file);
        let raw = owned.as_raw_fd();
        let canonical = self.next_canonical_fd;
        self.next_canonical_fd += 1;
        self.fds.insert(
            raw,
            SimFd {
                kind,
                open: true,
                canonical,
            },
        );
        Ok((owned, raw))
    }

    fn create_sim_pipe(&mut self) -> Result<CompletionKind, IoError> {
        let pipe_id = self.next_pipe;
        self.next_pipe += 1;
        self.pipes.insert(
            pipe_id,
            SimPipe {
                buf: VecDeque::new(),
                capacity: SIM_PIPE_CAPACITY,
                writer_open: true,
                reader_open: true,
                waiters: Vec::new(),
                written: 0,
                read: 0,
            },
        );
        let (read, read_raw) = self.alloc_placeholder_fd(SimFdKind::Pipe {
            pipe: pipe_id,
            role: EndRole::Reader,
        })?;
        let (write, _) = match self.alloc_placeholder_fd(SimFdKind::Pipe {
            pipe: pipe_id,
            role: EndRole::Writer,
        }) {
            Ok(pair) => pair,
            Err(err) => {
                self.fds.remove(&read_raw);
                self.pipes.remove(&pipe_id);
                return Err(err);
            }
        };
        Ok(CompletionKind::Pipe { read, write })
    }

    fn file_desc(&self, fd: i32) -> Result<(u64, AccessMode, bool), i32> {
        let sim_fd = self.fds.get(&fd).ok_or(libc::EBADF)?;
        if !sim_fd.open {
            return Err(libc::EBADF);
        }
        match sim_fd.kind {
            SimFdKind::File {
                inode,
                access,
                append,
            } => Ok((inode, access, append)),
            SimFdKind::Pipe { .. } => Err(libc::EINVAL),
        }
    }

    fn fd_kind(&self, fd: i32) -> Result<SimFdKind, i32> {
        let sim_fd = self.fds.get(&fd).ok_or(libc::EBADF)?;
        if !sim_fd.open {
            return Err(libc::EBADF);
        }
        Ok(sim_fd.kind)
    }

    fn dir_base(&self, dirfd: i32) -> Result<String, i32> {
        if dirfd == libc::AT_FDCWD {
            return Ok(SIM_CWD.to_string());
        }
        let (inode, _, _) = self.file_desc(dirfd)?;
        match self.fs.kind_of(inode) {
            Some(NodeKind::Dir) => self.fs.directory_path(inode).ok_or(libc::ENOENT),
            Some(_) => Err(libc::ENOTDIR),
            None => Err(libc::EBADF),
        }
    }

    fn path_inode(&self, path: &std::ffi::CString) -> Result<u64, IoError> {
        let path = path_str(path)?;
        self.fs.resolve_existing(SIM_CWD, path, 0).map_err(io_error)
    }

    fn trace_fd(&self, raw: i32) -> u64 {
        self.fds
            .get(&raw)
            .map(|sim_fd| sim_fd.canonical)
            .unwrap_or(raw as u64)
    }

    fn inject_io_error(&mut self) -> bool {
        let pct = self.faults.io_error_pct;
        if self.decisions.chance_pct(pct) {
            self.counters.injected_io_errors += 1;
            true
        } else {
            false
        }
    }

    fn shape_transfer(&mut self, full: usize) -> usize {
        let mut want = full;
        if self.faults.max_io_chunk > 0 {
            want = want.min(self.faults.max_io_chunk);
        }
        if want > 1 {
            let pct = self.faults.short_io_pct;
            if self.decisions.chance_pct(pct) {
                want = 1 + self.decisions.below((want - 1) as u64) as usize;
            }
        }
        if want < full {
            self.counters.short_transfers += 1;
        }
        want
    }

    fn schedule_completion(&mut self, mut entry: OpEntry, result: Result<CompletionKind, IoError>) {
        let latency = self.draw_latency_us();
        let at = self.now_us.saturating_add(latency);
        Self::set_ready(&mut entry, at, result);
        self.finish(entry);
    }

    fn set_ready(entry: &mut OpEntry, ready_at_us: u64, result: Result<CompletionKind, IoError>) {
        entry.ready_at_us = Some(ready_at_us);
        entry.deadline_us = None;
        entry.result = Some(result);
    }

    fn finish(&mut self, entry: OpEntry) {
        self.ops.insert(entry.token.id(), entry);
    }

    fn close_fd(&mut self, fd: i32) {
        let Some(sim_fd) = self.fds.get(&fd).copied() else {
            return;
        };
        if !sim_fd.open {
            return;
        }
        if let Some(slot) = self.fds.get_mut(&fd) {
            slot.open = false;
        }
        self.record(SimEvent::Closed {
            at_us: self.now_us,
            fd: sim_fd.canonical as i32,
        });
        if let SimFdKind::Pipe { pipe, role } = sim_fd.kind {
            if let Some(pipe_state) = self.pipes.get_mut(&pipe) {
                match role {
                    EndRole::Reader => pipe_state.reader_open = false,
                    EndRole::Writer => pipe_state.writer_open = false,
                }
            }
            self.pump_pipe(pipe);
        }
    }

    fn next_pipe_action(&self, pipe_id: u32) -> Option<(u64, PipeAction)> {
        let pipe = self.pipes.get(&pipe_id)?;
        let readable = !pipe.buf.is_empty() || !pipe.writer_open;
        let writable = pipe.buf.len() < pipe.capacity || !pipe.reader_open;
        let space = pipe.capacity.saturating_sub(pipe.buf.len());
        for &token_id in &pipe.waiters {
            let Some(entry) = self.ops.get(&token_id) else {
                continue;
            };
            match &entry.op {
                KernOp::ReadRent { fd, buffer } | KernOp::ReadFile { fd, buffer, .. } => {
                    let Some(sim_fd) = self.fds.get(fd).copied() else {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    };
                    let SimFdKind::Pipe {
                        pipe: waiter_pipe, ..
                    } = sim_fd.kind
                    else {
                        continue;
                    };
                    if waiter_pipe != pipe_id {
                        continue;
                    }
                    if !sim_fd.open {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    }
                    if !pipe.buf.is_empty() {
                        return Some((
                            token_id,
                            PipeAction::Read {
                                available: pipe.buf.len(),
                                cap: buffer.read_window(),
                            },
                        ));
                    }
                    if !pipe.writer_open {
                        return Some((token_id, PipeAction::ReadEof));
                    }
                }
                KernOp::WriteRent { fd, .. }
                | KernOp::WriteFile { fd, .. }
                | KernOp::WriteStatic { fd, .. } => {
                    let Some(sim_fd) = self.fds.get(fd).copied() else {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    };
                    let SimFdKind::Pipe {
                        pipe: waiter_pipe, ..
                    } = sim_fd.kind
                    else {
                        continue;
                    };
                    if waiter_pipe != pipe_id {
                        continue;
                    }
                    if !sim_fd.open {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    }
                    if !pipe.reader_open {
                        return Some((token_id, PipeAction::WriteEpipe));
                    }
                    if space > 0 {
                        return Some((token_id, PipeAction::Write { space }));
                    }
                }
                KernOp::PollAdd { fd, events } => {
                    let Some(sim_fd) = self.fds.get(fd).copied() else {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    };
                    let SimFdKind::Pipe {
                        pipe: waiter_pipe,
                        role,
                    } = sim_fd.kind
                    else {
                        continue;
                    };
                    if waiter_pipe != pipe_id {
                        continue;
                    }
                    if !sim_fd.open {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    }
                    let mut ready = 0u32;
                    match role {
                        EndRole::Reader => {
                            if readable {
                                ready |= libc::POLLIN as u32;
                            }
                        }
                        EndRole::Writer => {
                            if writable || !pipe.reader_open {
                                ready |= libc::POLLOUT as u32;
                            }
                        }
                    }
                    let hit = ready & *events;
                    if hit != 0 {
                        return Some((token_id, PipeAction::Poll { events: hit }));
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn pump_pipe(&mut self, pipe_id: u32) {
        while let Some((token_id, action)) = self.next_pipe_action(pipe_id) {
            if let Some(pipe) = self.pipes.get_mut(&pipe_id) {
                pipe.waiters.retain(|&token| token != token_id);
            }
            let Some(mut entry) = self.ops.remove(&token_id) else {
                continue;
            };
            let op = std::mem::replace(&mut entry.op, KernOp::Nop);
            let result = self.apply_pipe_action(pipe_id, op, action);
            self.schedule_completion(entry, result);
        }
    }

    fn apply_pipe_action(
        &mut self,
        pipe_id: u32,
        op: KernOp,
        action: PipeAction,
    ) -> Result<CompletionKind, IoError> {
        match action {
            PipeAction::Err(errno) => Err(io_error(errno)),
            PipeAction::ReadEof => match op {
                KernOp::ReadRent { fd: _, buffer } => Ok(CompletionKind::ReadRent { buffer }),
                KernOp::ReadFile {
                    fd: _,
                    offset: _,
                    buffer,
                } => Ok(CompletionKind::ReadFile {
                    bytes_read: 0,
                    data: buffer,
                }),
                other => Err(io_error_for_op(other)),
            },
            PipeAction::Read { available, cap } => {
                let is_file = matches!(op, KernOp::ReadFile { .. });
                let buffer = match op {
                    KernOp::ReadRent { fd: _, buffer }
                    | KernOp::ReadFile {
                        fd: _,
                        offset: _,
                        buffer,
                    } => buffer,
                    other => return Err(io_error_for_op(other)),
                };
                if self.inject_io_error() {
                    return Err(io_error(libc::EIO));
                }
                let full = cap.min(available);
                let want = self.shape_transfer(full);
                let bytes: Vec<u8> = match self.pipes.get_mut(&pipe_id) {
                    Some(pipe) => {
                        let bytes: Vec<u8> = pipe.buf.drain(..want).collect();
                        pipe.read += bytes.len() as u64;
                        bytes
                    }
                    None => return Err(io_error(libc::EBADF)),
                };
                self.counters.bytes_read += bytes.len() as u64;
                let buffer = fill_read_buffer(buffer, &bytes)?;
                if is_file {
                    Ok(CompletionKind::ReadFile {
                        bytes_read: bytes.len(),
                        data: buffer,
                    })
                } else {
                    Ok(CompletionKind::ReadRent { buffer })
                }
            }
            PipeAction::WriteEpipe => match op {
                KernOp::WriteRent { .. }
                | KernOp::WriteFile { .. }
                | KernOp::WriteStatic { .. } => Err(io_error(libc::EPIPE)),
                other => Err(io_error_for_op(other)),
            },
            PipeAction::Write { space } => {
                let is_file = matches!(op, KernOp::WriteFile { .. });
                if let KernOp::WriteStatic { fd: _, data } = op {
                    if self.inject_io_error() {
                        return Err(io_error(libc::EIO));
                    }
                    let full = data.len().min(space);
                    let want = self.shape_transfer(full);
                    if let Some(pipe) = self.pipes.get_mut(&pipe_id) {
                        pipe.buf.extend(data[..want].iter().copied());
                        pipe.written += want as u64;
                    }
                    self.counters.bytes_written += want as u64;
                    return Ok(CompletionKind::Write {
                        bytes_written: want,
                    });
                }
                let data = match op {
                    KernOp::WriteRent { fd: _, data }
                    | KernOp::WriteFile {
                        fd: _,
                        offset: _,
                        data,
                    } => data,
                    other => return Err(io_error_for_op(other)),
                };
                if self.inject_io_error() {
                    return Err(io_error(libc::EIO));
                }
                let len = data.len();
                let full = len.min(space);
                let want = self.shape_transfer(full);
                let bytes: Vec<u8> = data.as_ref()[..want].to_vec();
                if let Some(pipe) = self.pipes.get_mut(&pipe_id) {
                    pipe.buf.extend(bytes.iter().copied());
                    pipe.written += want as u64;
                }
                self.counters.bytes_written += want as u64;
                if is_file {
                    Ok(CompletionKind::WriteFile {
                        bytes_written: want,
                        data,
                    })
                } else {
                    Ok(CompletionKind::WriteRent {
                        bytes_written: want,
                        data,
                    })
                }
            }
            PipeAction::Poll { events } => match op {
                KernOp::PollAdd { .. } => Ok(CompletionKind::PollAdd { events }),
                other => Err(io_error_for_op(other)),
            },
        }
    }

    fn drain_ready(&mut self, limit: usize) -> Vec<(IoToken, Result<CompletionKind, IoError>)> {
        let mut due: Vec<(u64, u64, u64)> = self
            .ops
            .iter()
            .filter_map(|(&id, entry)| {
                if entry.result.is_some() && entry.ready_at_us.is_some_and(|at| at <= self.now_us) {
                    Some((entry.ready_at_us.unwrap_or(0), entry.seq, id))
                } else {
                    None
                }
            })
            .collect();
        due.sort_unstable();
        let mut ids: Vec<u64> = due.into_iter().map(|(_, _, id)| id).collect();

        if self.faults.shuffle_ready && ids.len() > 1 {
            for i in (1..ids.len()).rev() {
                let j = self.decisions.below((i + 1) as u64) as usize;
                ids.swap(i, j);
            }
        }
        ids.truncate(limit);

        let mut delivered = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(entry) = self.ops.remove(&id) else {
                continue;
            };
            if entry.lease.is_some() {
                self.ledger.lease_released();
            }
            let Some(result) = entry.result else {
                continue;
            };
            let label = entry.op.label();
            let outcome = self.outcome_of(&result);
            match &result {
                Ok(_) => self.counters.completed_ok += 1,
                Err(IoError::Io(err)) => {
                    self.counters.completed_err += 1;
                    match err.raw_os_error() {
                        Some(libc::ECANCELED) => self.counters.cancel_completions += 1,
                        Some(libc::ETIME) => self.counters.kernel_timeouts_delivered += 1,
                        _ => {}
                    }
                }
                Err(IoError::Other(_)) => self.counters.completed_err += 1,
            }
            self.counters.terminal_delivered += 1;
            self.ledger.op_released();
            self.record(SimEvent::Completed {
                at_us: self.now_us,
                token: id,
                op: label,
                result: outcome,
            });
            delivered.push((entry.token, result));
        }
        delivered
    }

    fn cancel(&mut self, token: IoToken) -> bool {
        let id = token.id();
        let Some(entry) = self.ops.get(&id) else {
            return false;
        };
        // A terminal completion already queued for drain wins over the cancel
        // request (the op finished before the cancel reached the kernel).
        if entry.ready_at_us.is_some() {
            return false;
        }
        let Some(mut entry) = self.ops.remove(&id) else {
            return false;
        };
        self.detach_waiter(id);
        self.counters.cancel_requests += 1;
        match self.protocol {
            IoProtocol::Readiness => {
                // Synchronous retirement: the runtime's readiness branch
                // recycles the slot immediately and no completion follows.
                self.ledger.op_released();
                if entry.lease.is_some() {
                    self.ledger.lease_released();
                }
                self.counters.terminal_delivered += 1;
                self.counters.readiness_retirements += 1;
                self.record(SimEvent::Cancelled {
                    at_us: self.now_us,
                    token: id,
                    delivered: false,
                });
                true
            }
            IoProtocol::Completion => {
                // Asynchronous cancellation: terminal ECANCELED completion.
                let latency = self.draw_latency_us();
                let at = self.now_us.saturating_add(latency);
                Self::set_ready(&mut entry, at, Err(io_error(libc::ECANCELED)));
                self.record(SimEvent::Cancelled {
                    at_us: self.now_us,
                    token: id,
                    delivered: true,
                });
                self.ops.insert(id, entry);
                true
            }
        }
    }

    fn cancel_all(&mut self) {
        let ids: Vec<u64> = self.ops.keys().copied().collect();
        for id in ids {
            self.cancel(IoToken::from_id(id));
        }
    }

    fn detach_waiter(&mut self, id: u64) {
        for pipe in self.pipes.values_mut() {
            pipe.waiters.retain(|&token| token != id);
        }
    }

    fn expire_timeouts(&mut self) {
        let due: Vec<u64> = self
            .ops
            .iter()
            .filter_map(|(&id, entry)| {
                (entry.result.is_none()
                    && entry
                        .deadline_us
                        .is_some_and(|deadline| deadline <= self.now_us))
                .then_some(id)
            })
            .collect();
        for id in due {
            if let Some(mut entry) = self.ops.remove(&id) {
                let deadline = entry.deadline_us.unwrap_or(self.now_us);
                Self::set_ready(&mut entry, deadline, Err(io_error(libc::ETIME)));
                self.ops.insert(id, entry);
            }
        }
    }

    pub(crate) fn park(&mut self, timeout: Duration) -> usize {
        self.counters.parks += 1;
        let timeout_us = timeout.as_micros().min(u128::from(u64::MAX)) as u64;
        let target = match self.next_event_us() {
            Some(next) => next.min(self.now_us.saturating_add(timeout_us)),
            None => self.now_us.saturating_add(timeout_us),
        };
        if target > self.now_us {
            self.now_us = target;
        }
        self.expire_timeouts();
        let ready = self.ready_count();
        self.record(SimEvent::Parked {
            at_us: self.now_us,
            timeout_us,
            ready,
        });
        ready
    }

    fn pending_operation_count(&self) -> usize {
        self.ops.len()
    }

    fn resource_balance(&self) -> ResourceBalanceSnapshot {
        let live_leases = self
            .ops
            .values()
            .filter(|entry| entry.lease.is_some())
            .count();
        self.ledger.snapshot(live_leases, self.ops.len())
    }

    fn outcome_of(&self, result: &Result<CompletionKind, IoError>) -> SimResult {
        match result {
            Ok(kind) => SimResult::Ok {
                label: completion_label(kind),
                detail: self.completion_detail(kind),
            },
            Err(IoError::Io(err)) => SimResult::Err(err.raw_os_error().unwrap_or(-1)),
            Err(IoError::Other(_)) => SimResult::Err(-1),
        }
    }

    fn completion_detail(&self, kind: &CompletionKind) -> u64 {
        match kind {
            CompletionKind::PollAdd { events } => u64::from(*events),
            CompletionKind::ReadRent { buffer } => buffer.len() as u64,
            CompletionKind::WriteRent { bytes_written, .. } => *bytes_written as u64,
            CompletionKind::Write { bytes_written } => *bytes_written as u64,
            CompletionKind::Read { bytes_read, .. } => *bytes_read as u64,
            CompletionKind::ReadFile { bytes_read, .. } => *bytes_read as u64,
            CompletionKind::WriteFile { bytes_written, .. } => *bytes_written as u64,
            CompletionKind::WriteVectored { bytes_written, .. } => *bytes_written as u64,
            CompletionKind::OpenAt { fd } => self.trace_fd(fd.as_raw_fd()),
            CompletionKind::OpenAt2 { fd } => self.trace_fd(fd.as_raw_fd()),
            CompletionKind::FixedFdInstall { fd } => self.trace_fd(fd.as_raw_fd()),
            CompletionKind::Pipe { read, .. } => self.trace_fd(read.as_raw_fd()),
            CompletionKind::GetXattr { value } | CompletionKind::ListXattr { value } => {
                value.len() as u64
            }
            CompletionKind::Statx(metadata) => metadata.inode(),
            _ => 0,
        }
    }

    /// Per-boundary kernel invariants (the simulator's own oracle half).
    pub(crate) fn check_invariants(&self) -> Result<(), &'static str> {
        if self.counters.terminal_delivered
            != self.counters.completed_ok
                + self.counters.completed_err
                + self.counters.readiness_retirements
        {
            return Err("completion_accounting");
        }
        if self.counters.submitted != self.counters.terminal_delivered + self.ops.len() as u64 {
            return Err("op_accounting");
        }
        let balance = self.resource_balance();
        if balance.pending_ops_live != self.ops.len() as u64 {
            return Err("ledger_live_mismatch");
        }
        let live_leases = self
            .ops
            .values()
            .filter(|entry| entry.lease.is_some())
            .count() as u64;
        if balance.descriptor_leases_held != live_leases {
            return Err("descriptor_live_mismatch");
        }
        // The production ledger's acquire/release counters exist only in
        // test/debug builds (release compiles them away); check the full
        // equation where the counters are live and the live table count always.
        if cfg!(any(test, debug_assertions))
            && (balance.pending_ops_acquired != self.counters.submitted
                || balance.pending_ops_released != self.counters.terminal_delivered
                || balance.descriptor_leases_acquired
                    != balance.descriptor_leases_released + live_leases)
        {
            return Err("ledger_mismatch");
        }
        for pipe in self.pipes.values() {
            if pipe.buf.len() > pipe.capacity {
                return Err("pipe_overflow");
            }
            if pipe.written.saturating_sub(pipe.read) != pipe.buf.len() as u64 {
                return Err("pipe_byte_accounting");
            }
        }
        self.fs.check_invariants()?;
        Ok(())
    }
}

fn io_error_for_op(op: KernOp) -> IoError {
    let _ = op;
    io_error(libc::EOPNOTSUPP)
}

/// Copies a simulated read's bytes into the caller's buffer through the
/// buffer's read-window contract (aligned buffers carry an internal offset, so
/// `extend_from_slice` would corrupt them; `as_mut_ptr` + `publish_read_len`
/// is the same shape the real backends use).
fn fill_read_buffer(mut buffer: Buffer, bytes: &[u8]) -> Result<Buffer, IoError> {
    if bytes.len() > buffer.read_window() {
        return Err(IoError::Other(
            "simulated read exceeded the buffer read window".into(),
        ));
    }
    if !bytes.is_empty() {
        // SAFETY: `bytes` holds `bytes.len()` initialized bytes and the buffer
        // has at least `bytes.len()` writable bytes at `as_mut_ptr()` (bounded
        // by `read_window` above); `publish_read_len` then exposes exactly the
        // bytes initialized here.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.as_mut_ptr(), bytes.len());
        }
    }
    if !buffer.publish_read_len(bytes.len()) {
        return Err(IoError::Other(
            "simulated read exceeded the buffer publish window".into(),
        ));
    }
    Ok(buffer)
}

fn path_str(path: &std::ffi::CString) -> Result<&str, IoError> {
    path.to_str().map_err(|_| io_error(libc::EINVAL))
}

fn name_str(name: &std::ffi::CString) -> Result<&str, IoError> {
    name.to_str().map_err(|_| io_error(libc::EINVAL))
}

/// [`IoProvider`] implementation backed by [`SimKernel`].
pub(crate) struct SimIoProvider {
    shared: Rc<SimShared>,
}

impl SimIoProvider {
    pub(crate) fn new(shared: Rc<SimShared>) -> Self {
        Self { shared }
    }
}

impl IoProvider for SimIoProvider {
    type Completion = (IoToken, Result<CompletionKind, IoError>);

    fn submit(&self, op: Op) -> Result<IoToken, IoError> {
        self.shared.kernel.borrow_mut().submit(op)
    }

    fn submit_with_descriptor(
        &self,
        op: Op,
        descriptor: DescriptorLease,
    ) -> Result<IoToken, IoError> {
        self.shared
            .kernel
            .borrow_mut()
            .submit_with_lease(op, Some(descriptor))
    }

    fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
        let drained = self.shared.kernel.borrow_mut().drain_ready(usize::MAX);
        if drained.is_empty() {
            Poll::Pending
        } else {
            Poll::Ready(drained)
        }
    }

    fn drain_completions_into(&self, completions: &mut Vec<Self::Completion>) -> Poll<()> {
        let drained = self.shared.kernel.borrow_mut().drain_ready(usize::MAX);
        if drained.is_empty() {
            Poll::Pending
        } else {
            completions.extend(drained);
            Poll::Ready(())
        }
    }

    fn flush(&self) {
        self.shared.kernel.borrow_mut().flush();
    }

    fn pending_operation_count(&self) -> usize {
        self.shared.kernel.borrow().pending_operation_count()
    }

    fn retained_descriptor_count(&self) -> usize {
        0
    }

    fn resource_balance(&self) -> ResourceBalanceSnapshot {
        self.shared.kernel.borrow().resource_balance()
    }

    fn cancel(&self, token: IoToken) -> bool {
        self.shared.kernel.borrow_mut().cancel(token)
    }

    fn cancel_all(&self) {
        self.shared.kernel.borrow_mut().cancel_all();
    }

    fn park(&self, timeout: Duration) -> usize {
        self.shared.kernel.borrow_mut().park(timeout)
    }

    fn uses_completion_io(&self) -> bool {
        self.shared.kernel.borrow().protocol == IoProtocol::Completion
    }

    fn interrupt_waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
    }

    /// Fused CQE drain (Linux `io_uring` cfg shape).
    ///
    /// # Safety
    ///
    /// Must be called on the shard's owning thread with a runtime context
    /// installed — the same contract as the real backends' fused drain.
    unsafe fn drain_completions_fused(
        &self,
        wakeup_poll_token: Option<IoToken>,
        batch_limit: usize,
    ) -> (usize, bool, usize) {
        let drained = self.shared.kernel.borrow_mut().drain_ready(batch_limit);
        let mut processed = 0usize;
        let mut saw_wakeup_poll = false;
        let mut wakeups = 0usize;
        crate::cpu::with_io_state(|state| {
            for (token, result) in drained {
                if Some(token) == wakeup_poll_token {
                    saw_wakeup_poll = true;
                    processed += 1;
                    continue;
                }
                // SAFETY: fused drain runs on the owning shard and this token
                // came from this shard's own simulated completion queue.
                if unsafe { state.take_discarded(token) } {
                    processed += 1;
                    continue;
                }
                // SAFETY: `token` names a live slot on this shard and the
                // owner thread holds exclusive access to its shard state.
                if let Some(task_id) = unsafe { state.take_pending_task(token) } {
                    // SAFETY: the task is waiting on this token on this shard,
                    // which is the exclusive access `push_owner_completion`
                    // requires.
                    unsafe { state.push_owner_completion(task_id, token, result) };
                    // SAFETY: same live shard-local token on the owner thread.
                    let _ = unsafe { state.take_waker(token) };
                } else if let Some(waker) =
                    // SAFETY: `token` is live on this shard with no pending
                    // task, so the slot can hold the result for a later poll.
                    unsafe { state.insert_completed_and_take_waker(token, result) }
                {
                    wakeups += 1;
                    waker.wake();
                }
                processed += 1;
            }
        });
        (processed, saw_wakeup_poll, wakeups)
    }
}

/// [`crate::io::EventLoopDriver`] over [`SimKernel`].
pub(crate) struct SimDriver {
    shared: Rc<SimShared>,
    park_count: u64,
}

impl SimDriver {
    pub(crate) fn new(shared: Rc<SimShared>) -> Self {
        Self {
            shared,
            park_count: 0,
        }
    }
}

impl crate::io::EventLoopDriver for SimDriver {
    fn park(&mut self, timeout: Duration) -> usize {
        self.park_count += 1;
        self.shared.kernel.borrow_mut().park(timeout)
    }

    fn flush(&mut self) {
        self.shared.kernel.borrow_mut().flush();
    }

    fn now(&self) -> Instant {
        self.shared.kernel.borrow().now_instant()
    }

    fn park_count(&self) -> u64 {
        self.park_count
    }

    fn pending_operation_count(&self) -> usize {
        self.shared.kernel.borrow().pending_operation_count()
    }
}
