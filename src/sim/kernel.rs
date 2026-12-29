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
//! * **Disk** (`src/sim/fs.rs`): persistent in-memory filesystem behind the
//!   file/path/xattr/pipe operations.
//! * **Network**: a simulated TCP/UDP world (listeners, connected byte-stream
//!   pairs with bounded buffers, UDP sockets with datagram queues) with
//!   packet latency, loss, duplication and partitions. Every packet is a
//!   timed kernel event on the virtual timeline; production
//!   `AsyncTcpListener`/`AsyncTcpStream`/`AsyncUdpSocket` run unmodified over
//!   the synthetic socket descriptors.
//! * **Operations**, a subset of [`Op`]: timers, pipes, files, paths, xattrs,
//!   TCP/UDP socket operations and zero-copy sends. Any other op is rejected
//!   with `EOPNOTSUPP` before a token is allocated.
//! * **Two backend protocols** ([`IoProtocol`]): a completion backend
//!   (`io_uring`-like: `cancel()` publishes an `ECANCELED` terminal completion)
//!   and a readiness backend (`epoll`/`kqueue`-like: `cancel()` retires the op
//!   synchronously and no completion is published). Production
//!   `CpuIoState::cancel_and_discard`, `IoFuture`, `ReadinessArm`, the event
//!   loop and the ledger all run unmodified against both.
//! * **Faults** ([`SimFaults`]): per-op completion latency, submit rejection,
//!   injected I/O errors, short transfers, chunk caps, shuffling of
//!   completions due at the same instant, and network packet faults
//!   ([`SimNetworkFaults`]). Each fault draw is a journal entry.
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
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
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
/// Per-direction TCP receive window of a simulated connection (matches the
/// production socket send/receive buffer size).
const SIM_TCP_BUFFER_SIZE: usize = 256 * 1024;
/// Default listen backlog when an operation passes a non-positive value.
const SIM_DEFAULT_BACKLOG: usize = 128;
/// Deterministic ephemeral port range used when a bind requests port 0.
const SIM_EPHEMERAL_PORT_START: u16 = 40000;
const SIM_EPHEMERAL_PORT_END: u16 = 60000;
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

/// Network fault-injection knobs: shape the simulated TCP/UDP network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimNetworkFaults {
    /// Inclusive one-way packet latency range in microseconds. `(0, 0)` means
    /// instant delivery and consumes no decision draw.
    pub latency_us: (u64, u64),
    /// Percent chance a packet is lost. UDP datagrams are dropped; TCP data
    /// is retransmitted after `retransmit_us` with byte order preserved.
    pub loss_pct: u8,
    /// Percent chance a UDP datagram is duplicated (delivered twice).
    pub dup_pct: u8,
    /// Retransmission delay after a lost TCP packet (also the drain spacing
    /// when a partition heals).
    pub retransmit_us: u64,
}

impl Default for SimNetworkFaults {
    fn default() -> Self {
        Self {
            latency_us: (0, 0),
            loss_pct: 0,
            dup_pct: 0,
            retransmit_us: 200_000,
        }
    }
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
    /// Simulated network shaping (TCP/UDP packet faults and partitions).
    pub network: SimNetworkFaults,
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
            network: SimNetworkFaults::default(),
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
    /// TCP connections established by `Op::Connect`.
    pub connections_established: u64,
    /// TCP data packets queued for delivery.
    pub tcp_packets_sent: u64,
    /// TCP data packets delivered into a peer receive buffer.
    pub tcp_packets_delivered: u64,
    /// TCP data packets delayed by an injected loss/retransmission.
    pub tcp_retransmits: u64,
    /// UDP datagrams accepted by `Send`/`SendMsgZc`.
    pub udp_datagrams_sent: u64,
    /// UDP datagrams delivered to a receiver queue.
    pub udp_datagrams_delivered: u64,
    /// UDP datagrams dropped (loss, partition, or no bound receiver).
    pub udp_datagrams_dropped: u64,
    /// UDP datagrams duplicated by the network.
    pub udp_datagrams_duplicated: u64,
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
    /// One simulated network packet reaching its fate: `status` 1 = delivered,
    /// 2 = dropped (UDP loss/partition/no receiver).
    NetworkPacket {
        at_us: u64,
        kind: &'static str,
        bytes: u64,
        status: u64,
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
        SimEvent::NetworkPacket {
            at_us,
            kind,
            bytes,
            status,
        } => {
            digest = digest_u64(digest, 8);
            digest = digest_u64(digest, *at_us);
            digest = digest_bytes(digest, kind.as_bytes());
            digest = digest_u64(digest, *bytes);
            digest = digest_u64(digest, *status);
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
        CompletionKind::Accept { .. } => "accept",
        CompletionKind::Connect => "connect",
        CompletionKind::Shutdown => "shutdown",
        CompletionKind::SocketBindListener { .. } => "socket_bind_listener",
        CompletionKind::ReadVectored { .. } => "read_vectored",
        CompletionKind::SendZc { .. } => "send_zc",
        CompletionKind::SendMsgZc { .. } => "send_msg_zc",
        CompletionKind::UdpRecv { .. } => "udp_recv",
        CompletionKind::UdpSend { .. } => "udp_send",
        CompletionKind::UdpRecvVectored { .. } => "udp_recv_vectored",
        CompletionKind::UdpSendVectored { .. } => "udp_send_vectored",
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
    Listener {
        listener: u32,
    },
    Stream {
        stream: u32,
    },
    Udp {
        socket: u32,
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

/// One endpoint of a simulated TCP connection.
#[derive(Debug)]
struct SimStream {
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    peer: Option<u32>,
    connected: bool,
    /// Bytes received from the peer and not yet read by this endpoint.
    recv_buf: VecDeque<u8>,
    /// Bytes accepted from this endpoint's writes that have not reached the
    /// peer's `recv_buf` yet (scheduled or partition-held).
    in_flight: usize,
    /// The peer shut down or closed its write side; reads see EOF once
    /// `recv_buf` and `in_flight` drain.
    peer_fin: bool,
    /// This endpoint closed its write side (`SHUT_WR` or descriptor close).
    write_finished: bool,
    /// This endpoint closed its read side (`SHUT_RD` or descriptor close).
    read_closed: bool,
    /// The endpoint descriptor was released.
    closed: bool,
    /// The peer sent a reset: queued data is discarded and every read fails
    /// with `ECONNRESET` (the model's close-with-unread-data behaviour).
    reset: bool,
    /// Pending ops waiting on this endpoint, in submission order.
    waiters: Vec<u64>,
    /// Ordered delivery horizon for TCP data addressed to this endpoint.
    next_delivery_us: u64,
}

#[derive(Debug)]
struct SimListener {
    addr: SocketAddr,
    reuse_port: bool,
    backlog: usize,
    /// Established but not yet accepted server endpoint stream ids.
    accept_queue: VecDeque<u32>,
    waiters: Vec<u64>,
    closed: bool,
}

#[derive(Debug)]
struct SimUdpSocket {
    addr: SocketAddr,
    reuse_port: bool,
    recv_queue: VecDeque<(SocketAddr, Vec<u8>)>,
    waiters: Vec<u64>,
    closed: bool,
}

/// One ordered TCP segment on the wire: data bytes, a FIN (peer closed its
/// write side) or a RST (peer closed with unread data / aborted).
#[derive(Debug)]
enum TcpSegment {
    Data(Vec<u8>),
    Fin,
    Rst,
}

#[derive(Debug)]
enum PacketKind {
    TcpData {
        stream: u32,
        bytes: Vec<u8>,
    },
    /// FIN/RST delivered to `stream` (the receiving endpoint).
    TcpSignal {
        stream: u32,
        reset: bool,
    },
    UdpDatagram {
        socket: u32,
        from: SocketAddr,
        bytes: Vec<u8>,
    },
}

#[derive(Debug)]
struct SimPacket {
    at_us: u64,
    seq: u64,
    kind: PacketKind,
}

#[derive(Debug)]
struct SimNetwork {
    next_listener: u32,
    next_stream: u32,
    next_udp: u32,
    next_ephemeral_port: u16,
    listeners: BTreeMap<u32, SimListener>,
    streams: BTreeMap<u32, SimStream>,
    udp_sockets: BTreeMap<u32, SimUdpSocket>,
    packets: Vec<SimPacket>,
    next_packet_seq: u64,
    /// TCP segments (data, FIN, RST) accepted while the network is
    /// partitioned, per destination endpoint, released in order when the
    /// partition heals — a close signal cannot cross a partition any more
    /// than data can.
    partitioned_tcp: BTreeMap<u32, VecDeque<TcpSegment>>,
    partitioned: bool,
}

impl SimNetwork {
    fn new() -> Self {
        Self {
            next_listener: 1,
            next_stream: 1,
            next_udp: 1,
            next_ephemeral_port: SIM_EPHEMERAL_PORT_START,
            listeners: BTreeMap::new(),
            streams: BTreeMap::new(),
            udp_sockets: BTreeMap::new(),
            packets: Vec::new(),
            next_packet_seq: 0,
            partitioned_tcp: BTreeMap::new(),
            partitioned: false,
        }
    }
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
    Accept {
        fd: i32,
    },
    Connect {
        fd: i32,
        addr: SocketAddr,
    },
    Shutdown {
        fd: i32,
        how: i32,
    },
    SocketBindListener {
        addr: SocketAddr,
        backlog: i32,
        reuse_port: bool,
    },
    ReadVectored {
        fd: i32,
        buffers: Vec<Buffer>,
    },
    SendZc {
        fd: i32,
        data: Buffer,
    },
    SendMsgZc {
        fd: i32,
        data: Buffer,
        addr: Option<SocketAddr>,
    },
    UdpRecv {
        fd: i32,
        buffer: Buffer,
    },
    UdpSend {
        fd: i32,
        data: Buffer,
        addr: SocketAddr,
    },
    UdpRecvVectored {
        fd: i32,
        iovecs: Vec<Buffer>,
    },
    UdpSendVectored {
        fd: i32,
        iovecs: Vec<Buffer>,
        addr: SocketAddr,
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
            Self::Accept { .. } => "accept",
            Self::Connect { .. } => "connect",
            Self::Shutdown { .. } => "shutdown",
            Self::SocketBindListener { .. } => "socket_bind_listener",
            Self::ReadVectored { .. } => "read_vectored",
            Self::SendZc { .. } => "send_zc",
            Self::SendMsgZc { .. } => "send_msg_zc",
            Self::UdpRecv { .. } => "udp_recv",
            Self::UdpSend { .. } => "udp_send",
            Self::UdpRecvVectored { .. } => "udp_recv_vectored",
            Self::UdpSendVectored { .. } => "udp_send_vectored",
        }
    }

    /// File descriptor a data-moving operation names, if any.
    fn data_fd(&self) -> Option<i32> {
        match self {
            Self::ReadRent { fd, .. }
            | Self::WriteRent { fd, .. }
            | Self::WriteStatic { fd, .. }
            | Self::PollAdd { fd, .. }
            | Self::Read { fd, .. }
            | Self::ReadFile { fd, .. }
            | Self::WriteFile { fd, .. }
            | Self::WriteVectored { fd, .. }
            | Self::ReadVectored { fd, .. }
            | Self::SendZc { fd, .. }
            | Self::SendMsgZc { fd, .. }
            | Self::UdpRecv { fd, .. }
            | Self::UdpRecvVectored { fd, .. } => Some(*fd),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct OpEntry {
    token: IoToken,
    op: KernOp,
    /// Simulated shard that submitted this op. Its completion may only be
    /// drained by that shard's provider (and readiness/cancel bookkeeping stays
    /// on the owning shard).
    owner_core: usize,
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
enum IoAction {
    Read { available: usize, cap: usize },
    ReadEof,
    Write { space: usize },
    WriteEpipe,
    Poll { events: u32 },
    Err(i32),
    Accept { stream: u32 },
    Datagram,
}

#[derive(Debug)]
pub(crate) struct SimKernel {
    origin: Instant,
    now_us: u64,
    /// Next production timer-wheel deadline (see `set_timer_deadline_hint`).
    timer_deadline_hint_us: Option<u64>,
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
    /// Simulated TCP/UDP network world.
    network: SimNetwork,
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
            timer_deadline_hint_us: None,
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
            network: SimNetwork::new(),
            next_canonical_fd: 1_000_000,
        }
    }

    pub(crate) fn now_us(&self) -> u64 {
        self.now_us
    }

    /// Durable (fsynced) filesystem contents, see [`SimFs::durable_image`].
    pub(crate) fn durable_image(&self) -> std::collections::BTreeMap<String, Vec<u8>> {
        self.fs.durable_image()
    }

    /// Roll the whole world back to durable storage (power loss).
    pub(crate) fn power_cycle(&mut self) {
        self.fs.power_cycle();
    }

    /// Replace the filesystem with a durable image (a restarted machine).
    pub(crate) fn install_durable_image(
        &mut self,
        image: &std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        if let Ok(fs) = SimFs::from_durable_image(image) {
            self.fs = fs;
        }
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

    /// Hint from the simulated shard's production timer wheel: the next wheel
    /// deadline (microseconds since origin). The wheel lives in `CpuCore`, not
    /// in the kernel, so the single-shard loop publishes it before each turn
    /// and `park` treats it as a wake source: an idle shard jumps straight to
    /// its next timer instead of spinning one park-timeout step per millisecond.
    pub(crate) fn set_timer_deadline_hint(&mut self, deadline_us: Option<u64>) {
        self.timer_deadline_hint_us = deadline_us;
    }

    fn record(&mut self, event: SimEvent) {
        self.digest = digest_event(self.digest, &event);
        self.events += 1;
    }

    fn draw_latency_us(&mut self) -> u64 {
        let (lo, hi) = self.faults.latency_us;
        self.decisions.range_inclusive(lo, hi)
    }

    fn draw_network_delay_us(&mut self) -> u64 {
        let (lo, hi) = self.faults.network.latency_us;
        self.decisions.range_inclusive(lo, hi)
    }

    fn next_event_us(&self) -> Option<u64> {
        let op_next = self
            .ops
            .values()
            .filter_map(|entry| entry.ready_at_us.or(entry.deadline_us))
            .min();
        let packet_next = self.network.packets.iter().map(|packet| packet.at_us).min();
        let kernel_next = match (op_next, packet_next) {
            (Some(op), Some(packet)) => Some(op.min(packet)),
            (Some(op), None) => Some(op),
            (None, Some(packet)) => Some(packet),
            (None, None) => None,
        };
        match (kernel_next, self.timer_deadline_hint_us) {
            (Some(kernel), Some(timer)) => Some(kernel.min(timer)),
            (kernel, timer) => kernel.or(timer),
        }
    }

    fn ready_count(&self) -> usize {
        self.ops
            .values()
            .filter(|entry| {
                entry.result.is_some() && entry.ready_at_us.is_some_and(|at| at <= self.now_us)
            })
            .count()
    }

    /// Ready terminal completions owned by `owner_core` (drained only by that
    /// shard's provider).
    pub(crate) fn ready_count_for(&self, owner_core: usize) -> usize {
        self.ops
            .values()
            .filter(|entry| {
                entry.owner_core == owner_core
                    && entry.result.is_some()
                    && entry.ready_at_us.is_some_and(|at| at <= self.now_us)
            })
            .count()
    }

    /// Expire due kernel timeouts and deliver due packets. Called by the
    /// multi-shard scheduler between shard turns (the single-shard driver runs
    /// the same work inside `park`/`drain_ready`).
    pub(crate) fn process_due(&mut self) {
        self.expire_timeouts();
        self.deliver_due_packets();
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

    fn submit(&mut self, op: Op, owner_core: usize) -> Result<IoToken, IoError> {
        self.submit_with_lease(op, None, owner_core)
    }

    fn submit_with_lease(
        &mut self,
        op: Op,
        lease: Option<DescriptorLease>,
        owner_core: usize,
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
            Op::Accept { fd } => KernOp::Accept { fd },
            Op::Connect { fd, addr } => KernOp::Connect { fd, addr },
            Op::Shutdown { fd, how } => KernOp::Shutdown { fd, how },
            Op::SocketBindListener {
                addr,
                backlog,
                reuse_port,
            } => KernOp::SocketBindListener {
                addr,
                backlog,
                reuse_port,
            },
            Op::ReadVectored { fd, buffers } => KernOp::ReadVectored {
                fd,
                buffers: buffers.into_iter().collect(),
            },
            Op::SendZc { fd, data } => KernOp::SendZc { fd, data },
            Op::SendMsgZc { fd, data, addr } => KernOp::SendMsgZc { fd, data, addr },
            Op::UdpRecv { fd, buffer } => KernOp::UdpRecv { fd, buffer },
            Op::UdpSend { fd, data, addr } => KernOp::UdpSend { fd, data, addr },
            Op::UdpRecvVectored { fd, iovecs } => KernOp::UdpRecvVectored {
                fd,
                iovecs: iovecs.into_iter().collect(),
            },
            Op::UdpSendVectored { fd, iovecs, addr } => KernOp::UdpSendVectored {
                fd,
                iovecs: iovecs.into_iter().collect(),
                addr,
            },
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
                owner_core,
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
            KernOp::ReadRent { .. }
            | KernOp::WriteRent { .. }
            | KernOp::WriteStatic { .. }
            | KernOp::PollAdd { .. }
            | KernOp::ReadFile { .. }
            | KernOp::WriteFile { .. }
            | KernOp::WriteVectored { .. }
            | KernOp::Read { .. }
            | KernOp::ReadVectored { .. }
            | KernOp::SendZc { .. }
            | KernOp::SendMsgZc { .. } => self.start_data_op(entry, op),
            KernOp::Accept { fd } => self.start_accept(entry, fd),
            KernOp::UdpRecv { fd, buffer } => {
                self.start_udp_recv(entry, KernOp::UdpRecv { fd, buffer }, fd)
            }
            KernOp::UdpRecvVectored { fd, iovecs } => {
                self.start_udp_recv(entry, KernOp::UdpRecvVectored { fd, iovecs }, fd)
            }
            KernOp::Connect { fd, addr } => {
                let result = self.execute_connect(fd, addr);
                entry.op = KernOp::Connect { fd, addr };
                if result.is_ok() {
                    // A successful handshake pays the link's one-way latency,
                    // the same delay data and control segments do. A refused
                    // or unreachable connect fails immediately (as a local
                    // error), so it keeps the generic op latency.
                    let delay = self.draw_network_delay_us();
                    let at = self.now_us.saturating_add(delay);
                    Self::set_ready(&mut entry, at, result);
                    self.finish(entry);
                } else {
                    self.schedule_completion(entry, result);
                }
            }
            KernOp::SocketBindListener {
                addr,
                backlog,
                reuse_port,
            } => {
                let result = self.execute_bind_listener(addr, backlog, reuse_port);
                entry.op = KernOp::SocketBindListener {
                    addr,
                    backlog,
                    reuse_port,
                };
                self.schedule_completion(entry, result);
            }
            KernOp::Shutdown { fd, how } => {
                let result = self.execute_shutdown(fd, how);
                entry.op = KernOp::Shutdown { fd, how };
                self.schedule_completion(entry, result);
            }
            KernOp::UdpSend { fd, data, addr } => {
                let payload_len = data.len();
                let payload = data.as_ref().to_vec();
                let result = match self.send_datagram_from(fd, &payload, addr) {
                    Ok(()) => Ok(CompletionKind::UdpSend {
                        bytes_written: payload_len,
                        data,
                    }),
                    Err(err) => Err(err),
                };
                entry.op = KernOp::UdpSend {
                    fd,
                    data: Buffer::empty(),
                    addr,
                };
                self.schedule_completion(entry, result);
            }
            KernOp::UdpSendVectored { fd, iovecs, addr } => {
                let mut payload = Vec::new();
                for buffer in &iovecs {
                    payload.extend_from_slice(buffer.as_ref());
                }
                let payload_len = payload.len();
                let result = match self.send_datagram_from(fd, &payload, addr) {
                    Ok(()) => Ok(CompletionKind::UdpSendVectored {
                        bytes_written: payload_len,
                    }),
                    Err(err) => Err(err),
                };
                entry.op = KernOp::UdpSendVectored {
                    fd,
                    iovecs: Vec::new(),
                    addr,
                };
                self.schedule_completion(entry, result);
            }
            other => {
                let result = self.execute_control_op(&other);
                entry.op = other;
                self.schedule_completion(entry, result);
            }
        }
    }

    fn start_data_op(&mut self, mut entry: OpEntry, op: KernOp) {
        let Some(fd) = op.data_fd() else {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::EINVAL)));
            return;
        };
        let Some(sim_fd) = self.fds.get(&fd).copied() else {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        };
        if !sim_fd.open {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        }
        match sim_fd.kind {
            SimFdKind::Pipe { pipe, .. } => match op {
                KernOp::ReadRent { .. }
                | KernOp::WriteRent { .. }
                | KernOp::WriteStatic { .. }
                | KernOp::ReadFile { .. }
                | KernOp::WriteFile { .. }
                | KernOp::PollAdd { .. } => self.park_pipe_waiter(entry, op, pipe),
                KernOp::Read { .. } | KernOp::WriteVectored { .. } => {
                    entry.op = op;
                    self.schedule_completion(entry, Err(io_error(libc::EINVAL)));
                }
                other => {
                    entry.op = other;
                    self.schedule_completion(entry, Err(io_error(libc::EOPNOTSUPP)));
                }
            },
            SimFdKind::File {
                inode,
                access,
                append,
            } => match op {
                KernOp::ReadFile { offset, buffer, .. } => {
                    let result = self.execute_read_file(inode, access, offset, buffer);
                    entry.op = KernOp::ReadFile {
                        fd,
                        offset,
                        buffer: Buffer::empty(),
                    };
                    self.schedule_completion(entry, result);
                }
                KernOp::WriteFile { offset, data, .. } => {
                    let result = self.execute_write_file(inode, access, append, offset, data);
                    entry.op = KernOp::WriteFile {
                        fd,
                        offset,
                        data: Buffer::empty(),
                    };
                    self.schedule_completion(entry, result);
                }
                KernOp::WriteVectored { offset, shards, .. } => {
                    let result = self.execute_write_vectored(fd, offset, shards);
                    entry.op = KernOp::WriteVectored {
                        fd,
                        offset,
                        shards: Vec::new(),
                    };
                    self.schedule_completion(entry, result);
                }
                KernOp::Read { offset, len, .. } => {
                    let result = self.execute_read_legacy(fd, offset, len);
                    entry.op = KernOp::Read { fd, offset, len };
                    self.schedule_completion(entry, result);
                }
                other => {
                    entry.op = other;
                    self.schedule_completion(entry, Err(io_error(libc::EOPNOTSUPP)));
                }
            },
            SimFdKind::Stream { stream } => match op {
                KernOp::ReadRent { .. }
                | KernOp::WriteRent { .. }
                | KernOp::WriteStatic { .. }
                | KernOp::PollAdd { .. }
                | KernOp::Read { .. }
                | KernOp::ReadFile { .. }
                | KernOp::WriteFile { .. }
                | KernOp::WriteVectored { .. }
                | KernOp::ReadVectored { .. }
                | KernOp::SendZc { .. }
                | KernOp::SendMsgZc { .. } => self.park_stream_waiter(entry, op, stream),
                other => {
                    entry.op = other;
                    self.schedule_completion(entry, Err(io_error(libc::EOPNOTSUPP)));
                }
            },
            SimFdKind::Udp { socket } => match op {
                KernOp::SendMsgZc {
                    data,
                    addr: Some(addr),
                    ..
                } => {
                    let payload_len = data.len();
                    let payload = data.as_ref().to_vec();
                    let result = match self.send_datagram_from(fd, &payload, addr) {
                        Ok(()) => Ok(CompletionKind::SendMsgZc {
                            bytes_written: payload_len,
                            data,
                        }),
                        Err(err) => Err(err),
                    };
                    entry.op = KernOp::SendMsgZc {
                        fd,
                        data: Buffer::empty(),
                        addr: Some(addr),
                    };
                    self.schedule_completion(entry, result);
                }
                KernOp::SendMsgZc { addr: None, .. } => {
                    entry.op = KernOp::SendMsgZc {
                        fd,
                        data: Buffer::empty(),
                        addr: None,
                    };
                    self.schedule_completion(entry, Err(io_error(libc::EDESTADDRREQ)));
                }
                KernOp::PollAdd { .. } => self.park_udp_waiter(entry, op, socket),
                other => {
                    entry.op = other;
                    self.schedule_completion(entry, Err(io_error(libc::EOPNOTSUPP)));
                }
            },
            SimFdKind::Listener { .. } => {
                entry.op = op;
                self.schedule_completion(entry, Err(io_error(libc::EOPNOTSUPP)));
            }
        }
    }

    fn park_pipe_waiter(&mut self, mut entry: OpEntry, op: KernOp, pipe: u32) {
        entry.op = op;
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

    fn park_stream_waiter(&mut self, mut entry: OpEntry, op: KernOp, stream: u32) {
        entry.op = op;
        let id = entry.token.id();
        self.ops.insert(id, entry);
        let Some(stream_state) = self.network.streams.get_mut(&stream) else {
            if let Some(entry) = self.ops.remove(&id) {
                self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            }
            return;
        };
        stream_state.waiters.push(id);
        self.pump_stream(stream);
    }

    fn park_udp_waiter(&mut self, mut entry: OpEntry, op: KernOp, socket: u32) {
        entry.op = op;
        let id = entry.token.id();
        self.ops.insert(id, entry);
        let Some(socket_state) = self.network.udp_sockets.get_mut(&socket) else {
            if let Some(entry) = self.ops.remove(&id) {
                self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            }
            return;
        };
        socket_state.waiters.push(id);
        self.pump_udp(socket);
    }

    fn start_accept(&mut self, mut entry: OpEntry, fd: i32) {
        let op = KernOp::Accept { fd };
        let Some(sim_fd) = self.fds.get(&fd).copied() else {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        };
        if !sim_fd.open {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        }
        let SimFdKind::Listener { listener } = sim_fd.kind else {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::EINVAL)));
            return;
        };
        entry.op = op;
        let id = entry.token.id();
        self.ops.insert(id, entry);
        let Some(listener_state) = self.network.listeners.get_mut(&listener) else {
            if let Some(entry) = self.ops.remove(&id) {
                self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            }
            return;
        };
        listener_state.waiters.push(id);
        self.pump_listener(listener);
    }

    fn start_udp_recv(&mut self, mut entry: OpEntry, op: KernOp, fd: i32) {
        let Some(sim_fd) = self.fds.get(&fd).copied() else {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        };
        if !sim_fd.open {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        }
        let SimFdKind::Udp { socket } = sim_fd.kind else {
            entry.op = op;
            self.schedule_completion(entry, Err(io_error(libc::ENOTSOCK)));
            return;
        };
        entry.op = op;
        let id = entry.token.id();
        self.ops.insert(id, entry);
        let Some(socket_state) = self.network.udp_sockets.get_mut(&socket) else {
            if let Some(entry) = self.ops.remove(&id) {
                self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            }
            return;
        };
        socket_state.waiters.push(id);
        self.pump_udp(socket);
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
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                self.fs.sync_inode(inode).map_err(io_error)?;
                Ok(CompletionKind::Fsync)
            }
            KernOp::Fdatasync { fd } => {
                let (inode, _, _) = self.file_desc(*fd).map_err(io_error)?;
                self.fs.sync_inode(inode).map_err(io_error)?;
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
            SimFdKind::Pipe { .. }
            | SimFdKind::Listener { .. }
            | SimFdKind::Stream { .. }
            | SimFdKind::Udp { .. } => Err(libc::EINVAL),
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
        } else {
            match sim_fd.kind {
                SimFdKind::Listener { listener } => self.close_listener(listener),
                SimFdKind::Stream { stream } => self.close_stream_endpoint(stream),
                SimFdKind::Udp { socket } => self.close_udp_socket(socket),
                SimFdKind::File { .. } | SimFdKind::Pipe { .. } => {}
            }
        }
    }

    fn next_pipe_action(&self, pipe_id: u32) -> Option<(u64, IoAction)> {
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
                        return Some((token_id, IoAction::Err(libc::EBADF)));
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
                        return Some((token_id, IoAction::Err(libc::EBADF)));
                    }
                    if !pipe.buf.is_empty() {
                        return Some((
                            token_id,
                            IoAction::Read {
                                available: pipe.buf.len(),
                                cap: buffer.read_window(),
                            },
                        ));
                    }
                    if !pipe.writer_open {
                        return Some((token_id, IoAction::ReadEof));
                    }
                }
                KernOp::WriteRent { fd, .. }
                | KernOp::WriteFile { fd, .. }
                | KernOp::WriteStatic { fd, .. } => {
                    let Some(sim_fd) = self.fds.get(fd).copied() else {
                        return Some((token_id, IoAction::Err(libc::EBADF)));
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
                        return Some((token_id, IoAction::Err(libc::EBADF)));
                    }
                    if !pipe.reader_open {
                        return Some((token_id, IoAction::WriteEpipe));
                    }
                    if space > 0 {
                        return Some((token_id, IoAction::Write { space }));
                    }
                }
                KernOp::PollAdd { fd, events } => {
                    let Some(sim_fd) = self.fds.get(fd).copied() else {
                        return Some((token_id, IoAction::Err(libc::EBADF)));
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
                        return Some((token_id, IoAction::Err(libc::EBADF)));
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
                        return Some((token_id, IoAction::Poll { events: hit }));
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
        action: IoAction,
    ) -> Result<CompletionKind, IoError> {
        match action {
            IoAction::Err(errno) => Err(io_error(errno)),
            IoAction::ReadEof => match op {
                KernOp::ReadRent { fd: _, buffer } => {
                    fill_read_buffer(buffer, &[]).map(|buffer| CompletionKind::ReadRent { buffer })
                }
                KernOp::ReadFile {
                    fd: _,
                    offset: _,
                    buffer,
                } => fill_read_buffer(buffer, &[]).map(|data| CompletionKind::ReadFile {
                    bytes_read: 0,
                    data,
                }),
                other => Err(io_error_for_op(other)),
            },
            IoAction::Read { available, cap } => {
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
            IoAction::WriteEpipe => match op {
                KernOp::WriteRent { .. }
                | KernOp::WriteFile { .. }
                | KernOp::WriteStatic { .. } => Err(io_error(libc::EPIPE)),
                other => Err(io_error_for_op(other)),
            },
            IoAction::Write { space } => {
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
            IoAction::Poll { events } => match op {
                KernOp::PollAdd { .. } => Ok(CompletionKind::PollAdd { events }),
                other => Err(io_error_for_op(other)),
            },
            IoAction::Accept { .. } | IoAction::Datagram => Err(io_error_for_op(op)),
        }
    }

    fn ip_port_in_use(&self, ip: IpAddr, port: u16, udp: bool) -> bool {
        if udp {
            self.network.udp_sockets.values().any(|socket| {
                !socket.closed && socket.addr.port() == port && ip_overlaps(socket.addr.ip(), ip)
            })
        } else {
            self.network.listeners.values().any(|listener| {
                !listener.closed
                    && listener.addr.port() == port
                    && ip_overlaps(listener.addr.ip(), ip)
            }) || self.network.streams.values().any(|stream| {
                !stream.closed
                    && stream.connected
                    && stream.local_addr.port() == port
                    && ip_overlaps(stream.local_addr.ip(), ip)
            })
        }
    }

    fn alloc_ephemeral_port(&mut self, ip: IpAddr, udp: bool) -> Result<u16, IoError> {
        let start = self.network.next_ephemeral_port;
        let mut port = start;
        loop {
            if !self.ip_port_in_use(ip, port, udp) {
                self.network.next_ephemeral_port = if port >= SIM_EPHEMERAL_PORT_END {
                    SIM_EPHEMERAL_PORT_START
                } else {
                    port + 1
                };
                return Ok(port);
            }
            port = if port >= SIM_EPHEMERAL_PORT_END {
                SIM_EPHEMERAL_PORT_START
            } else {
                port + 1
            };
            if port == start {
                return Err(io_error(libc::EADDRINUSE));
            }
        }
    }

    fn resolve_bind_addr(
        &mut self,
        mut addr: SocketAddr,
        udp: bool,
    ) -> Result<SocketAddr, IoError> {
        if addr.port() == 0 {
            let port = self.alloc_ephemeral_port(addr.ip(), udp)?;
            addr.set_port(port);
        }
        Ok(addr)
    }

    fn bind_listener(
        &mut self,
        addr: SocketAddr,
        backlog: i32,
        reuse_port: bool,
    ) -> Result<(u32, SocketAddr), IoError> {
        let addr = self.resolve_bind_addr(addr, false)?;
        for listener in self.network.listeners.values() {
            if listener.closed {
                continue;
            }
            if listener.addr.port() == addr.port()
                && ip_overlaps(listener.addr.ip(), addr.ip())
                && !(listener.reuse_port && reuse_port)
            {
                return Err(io_error(libc::EADDRINUSE));
            }
        }
        let listener = self.network.next_listener;
        self.network.next_listener += 1;
        let backlog = if backlog > 0 {
            backlog as usize
        } else {
            SIM_DEFAULT_BACKLOG
        };
        self.network.listeners.insert(
            listener,
            SimListener {
                addr,
                reuse_port,
                backlog,
                accept_queue: VecDeque::new(),
                waiters: Vec::new(),
                closed: false,
            },
        );
        Ok((listener, addr))
    }

    fn execute_bind_listener(
        &mut self,
        addr: SocketAddr,
        backlog: i32,
        reuse_port: bool,
    ) -> Result<CompletionKind, IoError> {
        let (listener, _bound) = self.bind_listener(addr, backlog, reuse_port)?;
        match self.alloc_placeholder_fd(SimFdKind::Listener { listener }) {
            Ok((owned, _)) => Ok(CompletionKind::SocketBindListener { fd: owned }),
            Err(err) => {
                self.network.listeners.remove(&listener);
                Err(err)
            }
        }
    }

    fn bind_udp_raw(
        &mut self,
        addr: SocketAddr,
        reuse_port: bool,
    ) -> Result<(u32, SocketAddr), IoError> {
        let addr = self.resolve_bind_addr(addr, true)?;
        for socket in self.network.udp_sockets.values() {
            if socket.closed {
                continue;
            }
            if socket.addr.port() == addr.port()
                && ip_overlaps(socket.addr.ip(), addr.ip())
                && !(socket.reuse_port && reuse_port)
            {
                return Err(io_error(libc::EADDRINUSE));
            }
        }
        let socket = self.network.next_udp;
        self.network.next_udp += 1;
        self.network.udp_sockets.insert(
            socket,
            SimUdpSocket {
                addr,
                reuse_port,
                recv_queue: VecDeque::new(),
                waiters: Vec::new(),
                closed: false,
            },
        );
        Ok((socket, addr))
    }

    fn find_listener(&self, addr: SocketAddr) -> Option<u32> {
        self.network.listeners.iter().find_map(|(&id, listener)| {
            (!listener.closed
                && listener.addr.port() == addr.port()
                && ip_overlaps(listener.addr.ip(), addr.ip()))
            .then_some(id)
        })
    }

    fn find_udp_socket(&self, addr: SocketAddr) -> Option<u32> {
        self.network.udp_sockets.iter().find_map(|(&id, socket)| {
            (!socket.closed
                && socket.addr.port() == addr.port()
                && ip_overlaps(socket.addr.ip(), addr.ip()))
            .then_some(id)
        })
    }

    fn execute_connect(&mut self, fd: i32, addr: SocketAddr) -> Result<CompletionKind, IoError> {
        let SimFdKind::Stream { stream } = self.fd_kind(fd).map_err(io_error)? else {
            return Err(io_error(libc::EOPNOTSUPP));
        };
        {
            let Some(state) = self.network.streams.get(&stream) else {
                return Err(io_error(libc::EBADF));
            };
            if state.closed {
                return Err(io_error(libc::EBADF));
            }
            if state.connected {
                return Err(io_error(libc::EISCONN));
            }
        }
        if self.network.partitioned {
            return Err(io_error(libc::ENETUNREACH));
        }
        let Some(listener_id) = self.find_listener(addr) else {
            return Err(io_error(libc::ECONNREFUSED));
        };
        let (backlog_full, listener_local) = {
            let Some(listener) = self.network.listeners.get(&listener_id) else {
                return Err(io_error(libc::ECONNREFUSED));
            };
            (
                listener.accept_queue.len() >= listener.backlog,
                listener.addr,
            )
        };
        if backlog_full {
            return Err(io_error(libc::ECONNREFUSED));
        }
        let local_ip = match addr {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        };
        let local_port = self.alloc_ephemeral_port(local_ip, false)?;
        let local_addr = SocketAddr::new(local_ip, local_port);
        let server_local = if listener_local.ip().is_unspecified() {
            SocketAddr::new(addr.ip(), listener_local.port())
        } else {
            listener_local
        };
        let server_stream = self.network.next_stream;
        self.network.next_stream += 1;
        {
            let Some(client) = self.network.streams.get_mut(&stream) else {
                return Err(io_error(libc::EBADF));
            };
            client.local_addr = local_addr;
            client.peer_addr = addr;
            client.peer = Some(server_stream);
            client.connected = true;
        }
        self.network.streams.insert(
            server_stream,
            SimStream {
                local_addr: server_local,
                peer_addr: local_addr,
                peer: Some(stream),
                connected: true,
                recv_buf: VecDeque::new(),
                in_flight: 0,
                peer_fin: false,
                write_finished: false,
                read_closed: false,
                closed: false,
                reset: false,
                waiters: Vec::new(),
                next_delivery_us: 0,
            },
        );
        if let Some(listener) = self.network.listeners.get_mut(&listener_id) {
            listener.accept_queue.push_back(server_stream);
        }
        self.counters.connections_established += 1;
        self.pump_listener(listener_id);
        self.pump_stream(stream);
        Ok(CompletionKind::Connect)
    }

    fn execute_shutdown(&mut self, fd: i32, how: i32) -> Result<CompletionKind, IoError> {
        let SimFdKind::Stream { stream } = self.fd_kind(fd).map_err(io_error)? else {
            return Err(io_error(libc::ENOTSOCK));
        };
        if how != libc::SHUT_RD && how != libc::SHUT_WR && how != libc::SHUT_RDWR {
            return Err(io_error(libc::EINVAL));
        }
        let shut_read = how == libc::SHUT_RD || how == libc::SHUT_RDWR;
        let shut_write = how == libc::SHUT_WR || how == libc::SHUT_RDWR;
        let peer = match self.network.streams.get_mut(&stream) {
            Some(state) => {
                if shut_read {
                    state.read_closed = true;
                }
                if shut_write {
                    state.write_finished = true;
                }
                state.peer
            }
            None => return Err(io_error(libc::EBADF)),
        };
        if shut_write {
            if let Some(peer_id) = peer {
                self.schedule_tcp_signal(peer_id, false);
            }
        }
        self.pump_stream(stream);
        if let Some(peer_id) = peer {
            self.pump_stream(peer_id);
        }
        Ok(CompletionKind::Shutdown)
    }

    fn send_datagram_from(
        &mut self,
        fd: i32,
        payload: &[u8],
        addr: SocketAddr,
    ) -> Result<(), IoError> {
        let SimFdKind::Udp { socket } = self.fd_kind(fd).map_err(io_error)? else {
            return Err(io_error(libc::ENOTSOCK));
        };
        let src_addr = match self.network.udp_sockets.get(&socket) {
            Some(state) if !state.closed => state.addr,
            _ => return Err(io_error(libc::EBADF)),
        };
        if self.inject_io_error() {
            return Err(io_error(libc::EIO));
        }
        self.counters.udp_datagrams_sent += 1;
        let bytes_len = payload.len() as u64;
        let Some(dest) = self.find_udp_socket(addr) else {
            self.counters.udp_datagrams_dropped += 1;
            self.record(SimEvent::NetworkPacket {
                at_us: self.now_us,
                kind: "udp",
                bytes: bytes_len,
                status: 2,
            });
            return Ok(());
        };
        if self.network.partitioned {
            self.counters.udp_datagrams_dropped += 1;
            self.record(SimEvent::NetworkPacket {
                at_us: self.now_us,
                kind: "udp",
                bytes: bytes_len,
                status: 2,
            });
            return Ok(());
        }
        if self.decisions.chance_pct(self.faults.network.loss_pct) {
            self.counters.udp_datagrams_dropped += 1;
            self.record(SimEvent::NetworkPacket {
                at_us: self.now_us,
                kind: "udp",
                bytes: bytes_len,
                status: 2,
            });
            return Ok(());
        }
        let mut copies = 1u32;
        if self.decisions.chance_pct(self.faults.network.dup_pct) {
            copies = 2;
            self.counters.udp_datagrams_duplicated += 1;
        }
        for _ in 0..copies {
            let delay = self.draw_network_delay_us();
            let at_us = self.now_us.saturating_add(delay);
            let seq = self.network.next_packet_seq;
            self.network.next_packet_seq += 1;
            self.network.packets.push(SimPacket {
                at_us,
                seq,
                kind: PacketKind::UdpDatagram {
                    socket: dest,
                    from: src_addr,
                    bytes: payload.to_vec(),
                },
            });
        }
        Ok(())
    }

    fn send_tcp_bytes(&mut self, stream_id: u32, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let Some(peer_id) = self
            .network
            .streams
            .get(&stream_id)
            .and_then(|stream| stream.peer)
        else {
            return;
        };
        let Some(peer) = self.network.streams.get_mut(&peer_id) else {
            return;
        };
        peer.in_flight += bytes.len();
        self.counters.tcp_packets_sent += 1;
        self.schedule_tcp_data(peer_id, bytes);
    }

    fn schedule_tcp_data(&mut self, target_stream: u32, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.schedule_tcp_segment(target_stream, TcpSegment::Data(bytes));
    }

    /// Schedule a FIN (`reset == false`) or RST (`reset == true`) for the
    /// destination endpoint. The signal crosses the same wire as data: it
    /// waits out a partition and pays the link delay, so a partition hides a
    /// close exactly as it hides bytes.
    fn schedule_tcp_signal(&mut self, target_stream: u32, reset: bool) {
        self.schedule_tcp_segment(
            target_stream,
            if reset {
                TcpSegment::Rst
            } else {
                TcpSegment::Fin
            },
        );
    }

    fn schedule_tcp_segment(&mut self, target_stream: u32, segment: TcpSegment) {
        if self.network.partitioned {
            self.network
                .partitioned_tcp
                .entry(target_stream)
                .or_default()
                .push_back(segment);
            return;
        }
        self.enqueue_tcp_segment(target_stream, segment);
    }

    fn enqueue_tcp_segment(&mut self, target_stream: u32, segment: TcpSegment) {
        let mut delay = self.draw_network_delay_us();
        if matches!(segment, TcpSegment::Data(_))
            && self.decisions.chance_pct(self.faults.network.loss_pct)
        {
            delay = delay.saturating_add(self.faults.network.retransmit_us);
            self.counters.tcp_retransmits += 1;
        }
        let base = self.now_us.saturating_add(delay);
        let at_us = match self.network.streams.get_mut(&target_stream) {
            Some(stream) => {
                let at_us = base.max(stream.next_delivery_us);
                stream.next_delivery_us = at_us;
                at_us
            }
            None => base,
        };
        let seq = self.network.next_packet_seq;
        self.network.next_packet_seq += 1;
        let kind = match segment {
            TcpSegment::Data(bytes) => PacketKind::TcpData {
                stream: target_stream,
                bytes,
            },
            TcpSegment::Fin => PacketKind::TcpSignal {
                stream: target_stream,
                reset: false,
            },
            TcpSegment::Rst => PacketKind::TcpSignal {
                stream: target_stream,
                reset: true,
            },
        };
        self.network.packets.push(SimPacket { at_us, seq, kind });
    }

    pub(crate) fn set_partitioned(&mut self, partitioned: bool) {
        if self.network.partitioned == partitioned {
            return;
        }
        self.network.partitioned = partitioned;
        if partitioned {
            return;
        }
        let held = std::mem::take(&mut self.network.partitioned_tcp);
        for (stream, segments) in held {
            for segment in segments {
                self.enqueue_tcp_segment(stream, segment);
            }
        }
    }

    fn deliver_due_packets(&mut self) {
        loop {
            let mut best: Option<(usize, (u64, u64))> = None;
            for (index, packet) in self.network.packets.iter().enumerate() {
                if packet.at_us <= self.now_us {
                    let key = (packet.at_us, packet.seq);
                    if best.is_none_or(|(_, current)| key < current) {
                        best = Some((index, key));
                    }
                }
            }
            let Some((index, _)) = best else {
                break;
            };
            let packet = self.network.packets.remove(index);
            self.deliver_packet(packet);
        }
    }

    fn deliver_packet(&mut self, packet: SimPacket) {
        match packet.kind {
            PacketKind::TcpSignal { stream, reset } => {
                if self.network.partitioned {
                    let segment = if reset {
                        TcpSegment::Rst
                    } else {
                        TcpSegment::Fin
                    };
                    self.network
                        .partitioned_tcp
                        .entry(stream)
                        .or_default()
                        .push_back(segment);
                    return;
                }
                if reset {
                    if let Some(state) = self.network.streams.get_mut(&stream) {
                        state.reset = true;
                        state.peer_fin = true;
                        state.recv_buf.clear();
                        state.in_flight = 0;
                    }
                    self.record(SimEvent::NetworkPacket {
                        at_us: self.now_us,
                        kind: "rst",
                        bytes: 0,
                        status: 1,
                    });
                } else {
                    if let Some(state) = self.network.streams.get_mut(&stream) {
                        state.peer_fin = true;
                    }
                    self.record(SimEvent::NetworkPacket {
                        at_us: self.now_us,
                        kind: "fin",
                        bytes: 0,
                        status: 1,
                    });
                }
                self.pump_stream(stream);
            }
            PacketKind::TcpData { stream, bytes } => {
                let bytes_len = bytes.len() as u64;
                if self.network.partitioned {
                    self.network
                        .partitioned_tcp
                        .entry(stream)
                        .or_default()
                        .push_back(TcpSegment::Data(bytes));
                    return;
                }
                let delivered = match self.network.streams.get_mut(&stream) {
                    Some(state) => {
                        state.in_flight = state.in_flight.saturating_sub(bytes.len());
                        state.recv_buf.extend(bytes.iter().copied());
                        true
                    }
                    None => false,
                };
                if delivered {
                    self.counters.tcp_packets_delivered += 1;
                    self.record(SimEvent::NetworkPacket {
                        at_us: self.now_us,
                        kind: "tcp",
                        bytes: bytes_len,
                        status: 1,
                    });
                    self.pump_stream(stream);
                }
            }
            PacketKind::UdpDatagram {
                socket,
                from,
                bytes,
            } => {
                let bytes_len = bytes.len() as u64;
                if self.network.partitioned {
                    self.counters.udp_datagrams_dropped += 1;
                    self.record(SimEvent::NetworkPacket {
                        at_us: self.now_us,
                        kind: "udp",
                        bytes: bytes_len,
                        status: 2,
                    });
                    return;
                }
                let delivered = match self.network.udp_sockets.get_mut(&socket) {
                    Some(state) if !state.closed => {
                        state.recv_queue.push_back((from, bytes));
                        true
                    }
                    _ => false,
                };
                if delivered {
                    self.counters.udp_datagrams_delivered += 1;
                    self.record(SimEvent::NetworkPacket {
                        at_us: self.now_us,
                        kind: "udp",
                        bytes: bytes_len,
                        status: 1,
                    });
                    self.pump_udp(socket);
                } else {
                    self.counters.udp_datagrams_dropped += 1;
                    self.record(SimEvent::NetworkPacket {
                        at_us: self.now_us,
                        kind: "udp",
                        bytes: bytes_len,
                        status: 2,
                    });
                }
            }
        }
    }

    fn close_stream_endpoint(&mut self, stream_id: u32) {
        let (peer, unread) = match self.network.streams.get_mut(&stream_id) {
            Some(state) => {
                if state.closed {
                    return;
                }
                state.closed = true;
                state.read_closed = true;
                state.write_finished = true;
                (state.peer, !state.recv_buf.is_empty())
            }
            None => return,
        };
        if let Some(peer_id) = peer {
            // Closing with unread data in the receive queue aborts the
            // connection (RST); an empty queue sends an orderly FIN.
            self.schedule_tcp_signal(peer_id, unread);
        }
        self.pump_stream(stream_id);
        if let Some(peer_id) = peer {
            self.pump_stream(peer_id);
        }
    }

    fn close_listener(&mut self, listener_id: u32) {
        let queued: Vec<u32> = match self.network.listeners.get_mut(&listener_id) {
            Some(listener) => {
                if listener.closed {
                    return;
                }
                listener.closed = true;
                listener.accept_queue.drain(..).collect()
            }
            None => return,
        };
        for stream in queued {
            self.close_stream_endpoint(stream);
        }
        self.pump_listener(listener_id);
    }

    fn close_udp_socket(&mut self, socket_id: u32) {
        let Some(socket) = self.network.udp_sockets.get_mut(&socket_id) else {
            return;
        };
        if socket.closed {
            return;
        }
        socket.closed = true;
        socket.recv_queue.clear();
        self.pump_udp(socket_id);
    }

    fn next_listener_action(&self, listener_id: u32) -> Option<(u64, IoAction)> {
        let listener = self.network.listeners.get(&listener_id)?;
        let queued = listener.accept_queue.front().copied();
        for &token_id in &listener.waiters {
            let Some(entry) = self.ops.get(&token_id) else {
                continue;
            };
            let KernOp::Accept { fd } = &entry.op else {
                continue;
            };
            let fd = *fd;
            let Some(sim_fd) = self.fds.get(&fd).copied() else {
                return Some((token_id, IoAction::Err(libc::EBADF)));
            };
            if !sim_fd.open {
                return Some((token_id, IoAction::Err(libc::EBADF)));
            }
            if let Some(stream) = queued {
                return Some((token_id, IoAction::Accept { stream }));
            }
            if listener.closed {
                return Some((token_id, IoAction::Err(libc::EBADF)));
            }
        }
        None
    }

    fn pump_listener(&mut self, listener_id: u32) {
        while let Some((token_id, action)) = self.next_listener_action(listener_id) {
            if let Some(listener) = self.network.listeners.get_mut(&listener_id) {
                listener.waiters.retain(|&token| token != token_id);
            }
            let Some(mut entry) = self.ops.remove(&token_id) else {
                continue;
            };
            let op = std::mem::replace(&mut entry.op, KernOp::Nop);
            let (result, stored) = self.apply_listener_action(listener_id, op, action);
            entry.op = stored;
            self.schedule_completion(entry, result);
        }
    }

    fn apply_listener_action(
        &mut self,
        listener_id: u32,
        op: KernOp,
        action: IoAction,
    ) -> (Result<CompletionKind, IoError>, KernOp) {
        match action {
            IoAction::Err(errno) => (Err(io_error(errno)), op),
            IoAction::Accept { stream } => {
                if let Some(listener) = self.network.listeners.get_mut(&listener_id) {
                    if listener.accept_queue.front() == Some(&stream) {
                        listener.accept_queue.pop_front();
                    } else {
                        listener.accept_queue.retain(|&queued| queued != stream);
                    }
                }
                let peer_addr = self
                    .network
                    .streams
                    .get(&stream)
                    .map(|state| state.peer_addr);
                match self.alloc_placeholder_fd(SimFdKind::Stream { stream }) {
                    Ok((owned, _)) => match peer_addr {
                        Some(addr) => (
                            Ok(CompletionKind::Accept {
                                fd: owned,
                                addr: Some(addr),
                            }),
                            op,
                        ),
                        None => {
                            drop(owned);
                            (Err(io_error(libc::EBADF)), op)
                        }
                    },
                    Err(err) => (Err(err), op),
                }
            }
            _ => (Err(io_error(libc::EOPNOTSUPP)), op),
        }
    }

    fn next_stream_action(&self, stream_id: u32) -> Option<(u64, IoAction)> {
        let stream = self.network.streams.get(&stream_id)?;
        for &token_id in &stream.waiters {
            let Some(entry) = self.ops.get(&token_id) else {
                continue;
            };
            let Some(fd) = entry.op.data_fd() else {
                continue;
            };
            let Some(sim_fd) = self.fds.get(&fd).copied() else {
                return Some((token_id, IoAction::Err(libc::EBADF)));
            };
            if !sim_fd.open {
                return Some((token_id, IoAction::Err(libc::EBADF)));
            }
            if !matches!(sim_fd.kind, SimFdKind::Stream { stream: owner } if owner == stream_id) {
                continue;
            }
            match &entry.op {
                KernOp::ReadRent { .. }
                | KernOp::ReadFile { .. }
                | KernOp::Read { .. }
                | KernOp::ReadVectored { .. } => {
                    if !stream.connected {
                        return Some((token_id, IoAction::Err(libc::ENOTCONN)));
                    }
                    if stream.reset {
                        return Some((token_id, IoAction::Err(libc::ECONNRESET)));
                    }
                    if !stream.recv_buf.is_empty() {
                        return Some((
                            token_id,
                            IoAction::Read {
                                available: stream.recv_buf.len(),
                                cap: stream_read_cap(&entry.op),
                            },
                        ));
                    }
                    let eof = stream.read_closed || (stream.peer_fin && stream.in_flight == 0);
                    if eof {
                        return Some((token_id, IoAction::ReadEof));
                    }
                }
                KernOp::WriteRent { .. }
                | KernOp::WriteFile { .. }
                | KernOp::WriteStatic { .. }
                | KernOp::WriteVectored { .. }
                | KernOp::SendZc { .. }
                | KernOp::SendMsgZc { .. } => {
                    if !stream.connected {
                        return Some((token_id, IoAction::Err(libc::ENOTCONN)));
                    }
                    if stream.reset {
                        return Some((token_id, IoAction::Err(libc::ECONNRESET)));
                    }
                    if stream.write_finished || stream.closed {
                        return Some((token_id, IoAction::Err(libc::EPIPE)));
                    }
                    let Some(peer_id) = stream.peer else {
                        return Some((token_id, IoAction::Err(libc::ENOTCONN)));
                    };
                    let Some(peer) = self.network.streams.get(&peer_id) else {
                        return Some((token_id, IoAction::Err(libc::EPIPE)));
                    };
                    if peer.read_closed || peer.closed {
                        return Some((token_id, IoAction::Err(libc::EPIPE)));
                    }
                    let pending = peer.recv_buf.len() + peer.in_flight;
                    let space = SIM_TCP_BUFFER_SIZE.saturating_sub(pending);
                    if space > 0 {
                        return Some((token_id, IoAction::Write { space }));
                    }
                }
                KernOp::PollAdd { events, .. } => {
                    let readable = stream.connected
                        && (stream.reset
                            || !stream.recv_buf.is_empty()
                            || stream.read_closed
                            || (stream.peer_fin && stream.in_flight == 0));
                    let writable = stream.connected
                        && match stream.peer.and_then(|peer| self.network.streams.get(&peer)) {
                            Some(peer) => {
                                stream.write_finished
                                    || peer.read_closed
                                    || peer.closed
                                    || SIM_TCP_BUFFER_SIZE
                                        .saturating_sub(peer.recv_buf.len() + peer.in_flight)
                                        > 0
                            }
                            None => stream.write_finished,
                        };
                    let mut ready = 0u32;
                    if readable {
                        ready |= libc::POLLIN as u32;
                    }
                    if writable {
                        ready |= libc::POLLOUT as u32;
                    }
                    let hit = ready & *events;
                    if hit != 0 {
                        return Some((token_id, IoAction::Poll { events: hit }));
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn pump_stream(&mut self, stream_id: u32) {
        while let Some((token_id, action)) = self.next_stream_action(stream_id) {
            if let Some(stream) = self.network.streams.get_mut(&stream_id) {
                stream.waiters.retain(|&token| token != token_id);
            }
            let Some(mut entry) = self.ops.remove(&token_id) else {
                continue;
            };
            let op = std::mem::replace(&mut entry.op, KernOp::Nop);
            let (result, stored) = self.apply_stream_action(stream_id, op, action);
            entry.op = stored;
            self.schedule_completion(entry, result);
        }
    }

    fn plan_stream_write(&mut self, total: usize, space: usize) -> Result<usize, IoError> {
        if self.inject_io_error() {
            return Err(io_error(libc::EIO));
        }
        let full = total.min(space);
        Ok(self.shape_transfer(full))
    }

    fn read_stream_bytes(
        &mut self,
        stream_id: u32,
        cap: usize,
        available: usize,
    ) -> Result<Vec<u8>, IoError> {
        if self.inject_io_error() {
            return Err(io_error(libc::EIO));
        }
        let full = cap.min(available);
        let want = self.shape_transfer(full);
        let bytes: Vec<u8> = match self.network.streams.get_mut(&stream_id) {
            Some(stream) => stream.recv_buf.drain(..want).collect(),
            None => return Err(io_error(libc::EBADF)),
        };
        let peer = self
            .network
            .streams
            .get(&stream_id)
            .and_then(|stream| stream.peer);
        if let Some(peer_id) = peer {
            self.pump_stream(peer_id);
        }
        Ok(bytes)
    }

    fn apply_stream_action(
        &mut self,
        stream_id: u32,
        op: KernOp,
        action: IoAction,
    ) -> (Result<CompletionKind, IoError>, KernOp) {
        match action {
            IoAction::Err(errno) => (Err(io_error(errno)), op),
            IoAction::ReadEof => match op {
                KernOp::ReadRent { fd, buffer } => {
                    let outcome = fill_read_buffer(buffer, &[])
                        .map(|buffer| CompletionKind::ReadRent { buffer });
                    (
                        outcome,
                        KernOp::ReadRent {
                            fd,
                            buffer: Buffer::empty(),
                        },
                    )
                }
                KernOp::ReadFile { fd, offset, buffer } => {
                    let outcome =
                        fill_read_buffer(buffer, &[]).map(|data| CompletionKind::ReadFile {
                            bytes_read: 0,
                            data,
                        });
                    (
                        outcome,
                        KernOp::ReadFile {
                            fd,
                            offset,
                            buffer: Buffer::empty(),
                        },
                    )
                }
                KernOp::Read { fd, offset, len } => (
                    Ok(CompletionKind::Read {
                        bytes_read: 0,
                        data: Buffer::empty(),
                    }),
                    KernOp::Read { fd, offset, len },
                ),
                KernOp::ReadVectored { fd, buffers } => {
                    let mut filled: smallvec::SmallVec<[Buffer; 4]> = smallvec::SmallVec::new();
                    let mut error = None;
                    for buffer in buffers {
                        match fill_read_buffer(buffer, &[]) {
                            Ok(buffer) => filled.push(buffer),
                            Err(err) => {
                                error = Some(err);
                                break;
                            }
                        }
                    }
                    let outcome = match error {
                        Some(err) => Err(err),
                        None => Ok(CompletionKind::ReadVectored {
                            bytes_read: 0,
                            buffers: filled,
                        }),
                    };
                    (
                        outcome,
                        KernOp::ReadVectored {
                            fd,
                            buffers: Vec::new(),
                        },
                    )
                }
                other => (Err(io_error(libc::EOPNOTSUPP)), other),
            },
            IoAction::Read { available, cap } => match op {
                KernOp::ReadRent { fd, buffer } => {
                    let outcome = match self.read_stream_bytes(stream_id, cap, available) {
                        Ok(bytes) => fill_read_buffer(buffer, &bytes)
                            .map(|buffer| CompletionKind::ReadRent { buffer }),
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::ReadRent {
                            fd,
                            buffer: Buffer::empty(),
                        },
                    )
                }
                KernOp::ReadFile { fd, offset, buffer } => {
                    let outcome = match self.read_stream_bytes(stream_id, cap, available) {
                        Ok(bytes) => {
                            let bytes_read = bytes.len();
                            fill_read_buffer(buffer, &bytes)
                                .map(|data| CompletionKind::ReadFile { bytes_read, data })
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::ReadFile {
                            fd,
                            offset,
                            buffer: Buffer::empty(),
                        },
                    )
                }
                KernOp::Read { fd, offset, len } => {
                    let outcome = match self.read_stream_bytes(stream_id, cap, available) {
                        Ok(bytes) => {
                            let bytes_read = bytes.len();
                            Ok(CompletionKind::Read {
                                bytes_read,
                                data: Buffer::from_slice(&bytes),
                            })
                        }
                        Err(err) => Err(err),
                    };
                    (outcome, KernOp::Read { fd, offset, len })
                }
                KernOp::ReadVectored { fd, buffers } => {
                    let outcome = match self.read_stream_bytes(stream_id, cap, available) {
                        Ok(bytes) => {
                            let mut offset = 0usize;
                            let mut filled: smallvec::SmallVec<[Buffer; 4]> =
                                smallvec::SmallVec::new();
                            let mut error = None;
                            for buffer in buffers {
                                let take =
                                    buffer.read_window().min(bytes.len().saturating_sub(offset));
                                match fill_read_buffer(buffer, &bytes[offset..offset + take]) {
                                    Ok(buffer) => {
                                        offset += take;
                                        filled.push(buffer);
                                    }
                                    Err(err) => {
                                        error = Some(err);
                                        break;
                                    }
                                }
                            }
                            match error {
                                Some(err) => Err(err),
                                None => Ok(CompletionKind::ReadVectored {
                                    bytes_read: offset,
                                    buffers: filled,
                                }),
                            }
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::ReadVectored {
                            fd,
                            buffers: Vec::new(),
                        },
                    )
                }
                other => (Err(io_error(libc::EOPNOTSUPP)), other),
            },
            IoAction::Write { space } => match op {
                KernOp::WriteRent { fd, data } => {
                    let outcome = match self.plan_stream_write(data.len(), space) {
                        Ok(want) => {
                            let payload = data.as_ref()[..want].to_vec();
                            self.send_tcp_bytes(stream_id, payload);
                            Ok(CompletionKind::WriteRent {
                                bytes_written: want,
                                data,
                            })
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::WriteRent {
                            fd,
                            data: Buffer::empty(),
                        },
                    )
                }
                KernOp::WriteFile { fd, offset, data } => {
                    let outcome = match self.plan_stream_write(data.len(), space) {
                        Ok(want) => {
                            let payload = data.as_ref()[..want].to_vec();
                            self.send_tcp_bytes(stream_id, payload);
                            Ok(CompletionKind::WriteFile {
                                bytes_written: want,
                                data,
                            })
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::WriteFile {
                            fd,
                            offset,
                            data: Buffer::empty(),
                        },
                    )
                }
                KernOp::WriteStatic { fd, data } => {
                    let outcome = match self.plan_stream_write(data.len(), space) {
                        Ok(want) => {
                            let payload = data[..want].to_vec();
                            self.send_tcp_bytes(stream_id, payload);
                            Ok(CompletionKind::Write {
                                bytes_written: want,
                            })
                        }
                        Err(err) => Err(err),
                    };
                    (outcome, KernOp::WriteStatic { fd, data })
                }
                KernOp::WriteVectored { fd, offset, shards } => {
                    let total: usize = shards.iter().map(Buffer::len).sum();
                    let outcome = match self.plan_stream_write(total, space) {
                        Ok(want) => {
                            let mut payload = Vec::with_capacity(want);
                            for shard in &shards {
                                if payload.len() >= want {
                                    break;
                                }
                                let take = (want - payload.len()).min(shard.len());
                                payload.extend_from_slice(&shard.as_ref()[..take]);
                            }
                            self.send_tcp_bytes(stream_id, payload);
                            Ok(CompletionKind::WriteVectored {
                                bytes_written: want,
                                shards: shards.into_iter().collect(),
                            })
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::WriteVectored {
                            fd,
                            offset,
                            shards: Vec::new(),
                        },
                    )
                }
                KernOp::SendZc { fd, data } => {
                    let outcome = match self.plan_stream_write(data.len(), space) {
                        Ok(want) => {
                            let payload = data.as_ref()[..want].to_vec();
                            self.send_tcp_bytes(stream_id, payload);
                            Ok(CompletionKind::SendZc {
                                bytes_written: want,
                                data,
                            })
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::SendZc {
                            fd,
                            data: Buffer::empty(),
                        },
                    )
                }
                KernOp::SendMsgZc { fd, data, addr } => {
                    let outcome = match self.plan_stream_write(data.len(), space) {
                        Ok(want) => {
                            let payload = data.as_ref()[..want].to_vec();
                            self.send_tcp_bytes(stream_id, payload);
                            Ok(CompletionKind::SendMsgZc {
                                bytes_written: want,
                                data,
                            })
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::SendMsgZc {
                            fd,
                            data: Buffer::empty(),
                            addr,
                        },
                    )
                }
                other => (Err(io_error(libc::EOPNOTSUPP)), other),
            },
            IoAction::WriteEpipe => (Err(io_error(libc::EPIPE)), op),
            IoAction::Poll { events } => (Ok(CompletionKind::PollAdd { events }), op),
            IoAction::Accept { .. } | IoAction::Datagram => (Err(io_error(libc::EOPNOTSUPP)), op),
        }
    }

    fn next_udp_action(&self, socket_id: u32) -> Option<(u64, IoAction)> {
        let socket = self.network.udp_sockets.get(&socket_id)?;
        for &token_id in &socket.waiters {
            let Some(entry) = self.ops.get(&token_id) else {
                continue;
            };
            let Some(fd) = entry.op.data_fd() else {
                continue;
            };
            let Some(sim_fd) = self.fds.get(&fd).copied() else {
                return Some((token_id, IoAction::Err(libc::EBADF)));
            };
            if !sim_fd.open {
                return Some((token_id, IoAction::Err(libc::EBADF)));
            }
            if !matches!(sim_fd.kind, SimFdKind::Udp { socket: owner } if owner == socket_id) {
                continue;
            }
            match &entry.op {
                KernOp::UdpRecv { .. } | KernOp::UdpRecvVectored { .. } => {
                    if !socket.recv_queue.is_empty() {
                        return Some((token_id, IoAction::Datagram));
                    }
                    if socket.closed {
                        return Some((token_id, IoAction::Err(libc::EBADF)));
                    }
                }
                KernOp::PollAdd { events, .. } => {
                    let mut ready = libc::POLLOUT as u32;
                    if !socket.recv_queue.is_empty() {
                        ready |= libc::POLLIN as u32;
                    }
                    let hit = ready & *events;
                    if hit != 0 {
                        return Some((token_id, IoAction::Poll { events: hit }));
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn pump_udp(&mut self, socket_id: u32) {
        while let Some((token_id, action)) = self.next_udp_action(socket_id) {
            if let Some(socket) = self.network.udp_sockets.get_mut(&socket_id) {
                socket.waiters.retain(|&token| token != token_id);
            }
            let Some(mut entry) = self.ops.remove(&token_id) else {
                continue;
            };
            let op = std::mem::replace(&mut entry.op, KernOp::Nop);
            let (result, stored) = self.apply_udp_action(socket_id, op, action);
            entry.op = stored;
            self.schedule_completion(entry, result);
        }
    }

    fn apply_udp_action(
        &mut self,
        socket_id: u32,
        op: KernOp,
        action: IoAction,
    ) -> (Result<CompletionKind, IoError>, KernOp) {
        match action {
            IoAction::Err(errno) => (Err(io_error(errno)), op),
            IoAction::Poll { events } => (Ok(CompletionKind::PollAdd { events }), op),
            IoAction::Datagram => match op {
                KernOp::UdpRecv { fd, buffer } => {
                    let outcome = match self.pop_datagram(socket_id) {
                        Ok((from, bytes)) => {
                            let take = bytes.len().min(buffer.read_window());
                            fill_read_buffer(buffer, &bytes[..take]).map(|buffer| {
                                CompletionKind::UdpRecv {
                                    bytes_read: take,
                                    buffer,
                                    addr: from,
                                }
                            })
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::UdpRecv {
                            fd,
                            buffer: Buffer::empty(),
                        },
                    )
                }
                KernOp::UdpRecvVectored { fd, iovecs } => {
                    let outcome = match self.pop_datagram(socket_id) {
                        Ok((from, bytes)) => {
                            let mut offset = 0usize;
                            let mut filled: smallvec::SmallVec<[Buffer; 4]> =
                                smallvec::SmallVec::new();
                            let mut error = None;
                            for buffer in iovecs {
                                let take =
                                    buffer.read_window().min(bytes.len().saturating_sub(offset));
                                match fill_read_buffer(buffer, &bytes[offset..offset + take]) {
                                    Ok(buffer) => {
                                        offset += take;
                                        filled.push(buffer);
                                    }
                                    Err(err) => {
                                        error = Some(err);
                                        break;
                                    }
                                }
                            }
                            match error {
                                Some(err) => Err(err),
                                None => Ok(CompletionKind::UdpRecvVectored {
                                    bytes_read: offset,
                                    addr: from,
                                    iovecs: filled,
                                }),
                            }
                        }
                        Err(err) => Err(err),
                    };
                    (
                        outcome,
                        KernOp::UdpRecvVectored {
                            fd,
                            iovecs: Vec::new(),
                        },
                    )
                }
                other => (Err(io_error(libc::EOPNOTSUPP)), other),
            },
            _ => (Err(io_error(libc::EOPNOTSUPP)), op),
        }
    }

    fn pop_datagram(&mut self, socket_id: u32) -> Result<(SocketAddr, Vec<u8>), IoError> {
        if self.inject_io_error() {
            return Err(io_error(libc::EIO));
        }
        match self.network.udp_sockets.get_mut(&socket_id) {
            Some(socket) => socket
                .recv_queue
                .pop_front()
                .ok_or_else(|| io_error(libc::EBADF)),
            None => Err(io_error(libc::EBADF)),
        }
    }

    pub(crate) fn net_bind_listener(
        &mut self,
        addr: SocketAddr,
        backlog: i32,
        reuse_port: bool,
    ) -> Result<(OwnedFd, SocketAddr), IoError> {
        let (listener, bound) = self.bind_listener(addr, backlog, reuse_port)?;
        match self.alloc_placeholder_fd(SimFdKind::Listener { listener }) {
            Ok((owned, _)) => Ok((owned, bound)),
            Err(err) => {
                self.network.listeners.remove(&listener);
                Err(err)
            }
        }
    }

    pub(crate) fn net_bind_udp(
        &mut self,
        addr: SocketAddr,
        reuse_port: bool,
    ) -> Result<(OwnedFd, SocketAddr), IoError> {
        let (socket, bound) = self.bind_udp_raw(addr, reuse_port)?;
        match self.alloc_placeholder_fd(SimFdKind::Udp { socket }) {
            Ok((owned, _)) => Ok((owned, bound)),
            Err(err) => {
                self.network.udp_sockets.remove(&socket);
                Err(err)
            }
        }
    }

    pub(crate) fn net_connect_socket(&mut self) -> Result<OwnedFd, IoError> {
        let stream = self.network.next_stream;
        self.network.next_stream += 1;
        let any = SocketAddr::from(([0, 0, 0, 0], 0));
        self.network.streams.insert(
            stream,
            SimStream {
                local_addr: any,
                peer_addr: any,
                peer: None,
                connected: false,
                recv_buf: VecDeque::new(),
                in_flight: 0,
                peer_fin: false,
                write_finished: false,
                read_closed: false,
                closed: false,
                reset: false,
                waiters: Vec::new(),
                next_delivery_us: 0,
            },
        );
        match self.alloc_placeholder_fd(SimFdKind::Stream { stream }) {
            Ok((owned, _)) => Ok(owned),
            Err(err) => {
                self.network.streams.remove(&stream);
                Err(err)
            }
        }
    }

    pub(crate) fn net_local_addr(&self, fd: i32) -> Result<SocketAddr, IoError> {
        let sim_fd = self.fds.get(&fd).ok_or_else(|| io_error(libc::EBADF))?;
        if !sim_fd.open {
            return Err(io_error(libc::EBADF));
        }
        match sim_fd.kind {
            SimFdKind::Listener { listener } => self
                .network
                .listeners
                .get(&listener)
                .map(|state| state.addr)
                .ok_or_else(|| io_error(libc::EBADF)),
            SimFdKind::Stream { stream } => self
                .network
                .streams
                .get(&stream)
                .map(|state| state.local_addr)
                .ok_or_else(|| io_error(libc::EBADF)),
            SimFdKind::Udp { socket } => self
                .network
                .udp_sockets
                .get(&socket)
                .map(|state| state.addr)
                .ok_or_else(|| io_error(libc::EBADF)),
            _ => Err(io_error(libc::ENOTSOCK)),
        }
    }

    pub(crate) fn net_release_fd(&mut self, fd: i32) {
        self.close_fd(fd);
    }

    fn drain_ready(
        &mut self,
        owner_core: usize,
        limit: usize,
    ) -> Vec<(IoToken, Result<CompletionKind, IoError>)> {
        self.deliver_due_packets();
        let mut due: Vec<(u64, u64, u64)> = self
            .ops
            .iter()
            .filter_map(|(&id, entry)| {
                if entry.owner_core == owner_core
                    && entry.result.is_some()
                    && entry.ready_at_us.is_some_and(|at| at <= self.now_us)
                {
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

    fn cancel_all_for(&mut self, owner_core: usize) {
        let ids: Vec<u64> = self
            .ops
            .iter()
            .filter_map(|(&id, entry)| (entry.owner_core == owner_core).then_some(id))
            .collect();
        for id in ids {
            self.cancel(IoToken::from_id(id));
        }
    }

    fn detach_waiter(&mut self, id: u64) {
        for pipe in self.pipes.values_mut() {
            pipe.waiters.retain(|&token| token != id);
        }
        for stream in self.network.streams.values_mut() {
            stream.waiters.retain(|&token| token != id);
        }
        for listener in self.network.listeners.values_mut() {
            listener.waiters.retain(|&token| token != id);
        }
        for socket in self.network.udp_sockets.values_mut() {
            socket.waiters.retain(|&token| token != id);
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
        let deadline = self.now_us.saturating_add(timeout_us);
        // An idle loop that would only spin through empty `timeout`-sized
        // turns jumping toward the next wake source is fast-forwarded to that
        // source in one park; intermediate turns observe nothing, so no
        // decision or event is skipped. With no scheduled wake source the
        // park still advances by the timeout.
        let target = match self.next_event_us() {
            Some(next) => next.max(self.now_us),
            None => deadline,
        };
        if target > self.now_us {
            self.now_us = target;
        }
        self.expire_timeouts();
        self.deliver_due_packets();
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
            CompletionKind::Accept { fd, .. } => self.trace_fd(fd.as_raw_fd()),
            CompletionKind::SocketBindListener { fd } => self.trace_fd(fd.as_raw_fd()),
            CompletionKind::ReadVectored { bytes_read, .. } => *bytes_read as u64,
            CompletionKind::SendZc { bytes_written, .. }
            | CompletionKind::SendMsgZc { bytes_written, .. } => *bytes_written as u64,
            CompletionKind::UdpRecv { bytes_read, .. }
            | CompletionKind::UdpRecvVectored { bytes_read, .. } => *bytes_read as u64,
            CompletionKind::UdpSend { bytes_written, .. }
            | CompletionKind::UdpSendVectored { bytes_written } => *bytes_written as u64,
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
        for (stream_id, stream) in &self.network.streams {
            if stream.recv_buf.len() > SIM_TCP_BUFFER_SIZE {
                return Err("stream_buffer_overflow");
            }
            if stream.connected && stream.peer.is_none() {
                return Err("stream_peer_missing");
            }
            if let Some(peer_id) = stream.peer {
                match self.network.streams.get(&peer_id) {
                    Some(peer) if peer.peer == Some(*stream_id) => {}
                    _ => return Err("stream_peer_asymmetry"),
                }
            }
            let scheduled: usize = self
                .network
                .packets
                .iter()
                .filter_map(|packet| match &packet.kind {
                    PacketKind::TcpData {
                        stream: target,
                        bytes,
                    } if target == stream_id => Some(bytes.len()),
                    _ => None,
                })
                .sum();
            let held: usize = self
                .network
                .partitioned_tcp
                .get(stream_id)
                .map(|segments| {
                    segments
                        .iter()
                        .map(|segment| match segment {
                            TcpSegment::Data(bytes) => bytes.len(),
                            TcpSegment::Fin | TcpSegment::Rst => 0,
                        })
                        .sum()
                })
                .unwrap_or(0);
            if scheduled + held != stream.in_flight {
                return Err("stream_inflight_mismatch");
            }
        }
        for listener in self.network.listeners.values() {
            for stream_id in &listener.accept_queue {
                if !self.network.streams.contains_key(stream_id) {
                    return Err("listener_queue_dangling");
                }
            }
        }
        for packet in &self.network.packets {
            match &packet.kind {
                PacketKind::TcpData { stream, .. } | PacketKind::TcpSignal { stream, .. } => {
                    if !self.network.streams.contains_key(stream) {
                        return Err("packet_stream_dangling");
                    }
                }
                PacketKind::UdpDatagram { socket, .. } => {
                    if !self.network.udp_sockets.contains_key(socket) {
                        return Err("packet_socket_dangling");
                    }
                }
            }
        }
        for sim_fd in self.fds.values() {
            match sim_fd.kind {
                SimFdKind::Listener { listener } => {
                    if !self.network.listeners.contains_key(&listener) {
                        return Err("fd_listener_dangling");
                    }
                }
                SimFdKind::Stream { stream } => {
                    if !self.network.streams.contains_key(&stream) {
                        return Err("fd_stream_dangling");
                    }
                }
                SimFdKind::Udp { socket } => {
                    if !self.network.udp_sockets.contains_key(&socket) {
                        return Err("fd_udp_dangling");
                    }
                }
                SimFdKind::File { .. } | SimFdKind::Pipe { .. } => {}
            }
        }
        Ok(())
    }
}

fn ip_overlaps(a: IpAddr, b: IpAddr) -> bool {
    if a == b {
        return true;
    }
    let same_family = a.is_ipv4() == b.is_ipv4();
    same_family && (a.is_unspecified() || b.is_unspecified())
}

fn stream_read_cap(op: &KernOp) -> usize {
    match op {
        KernOp::ReadRent { buffer, .. } | KernOp::ReadFile { buffer, .. } => buffer.read_window(),
        KernOp::Read { len, .. } => *len,
        KernOp::ReadVectored { buffers, .. } => {
            buffers.iter().map(|buffer| buffer.read_window()).sum()
        }
        _ => 0,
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
///
/// Each simulated shard owns its own provider over the shared kernel world;
/// `core_id` tags submitted operations so only that shard's drain receives
/// their completions.
pub(crate) struct SimIoProvider {
    shared: Rc<SimShared>,
    core_id: usize,
}

impl SimIoProvider {
    pub(crate) fn new(shared: Rc<SimShared>, core_id: usize) -> Self {
        Self { shared, core_id }
    }
}

impl IoProvider for SimIoProvider {
    type Completion = (IoToken, Result<CompletionKind, IoError>);

    fn submit(&self, op: Op) -> Result<IoToken, IoError> {
        self.shared.kernel.borrow_mut().submit(op, self.core_id)
    }

    fn submit_with_descriptor(
        &self,
        op: Op,
        descriptor: DescriptorLease,
    ) -> Result<IoToken, IoError> {
        self.shared
            .kernel
            .borrow_mut()
            .submit_with_lease(op, Some(descriptor), self.core_id)
    }

    fn drain_completions(&self) -> Poll<Vec<Self::Completion>> {
        let drained = self
            .shared
            .kernel
            .borrow_mut()
            .drain_ready(self.core_id, usize::MAX);
        if drained.is_empty() {
            Poll::Pending
        } else {
            Poll::Ready(drained)
        }
    }

    fn drain_completions_into(&self, completions: &mut Vec<Self::Completion>) -> Poll<()> {
        let drained = self
            .shared
            .kernel
            .borrow_mut()
            .drain_ready(self.core_id, usize::MAX);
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
        self.shared.kernel.borrow_mut().cancel_all_for(self.core_id);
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
        let drained = self
            .shared
            .kernel
            .borrow_mut()
            .drain_ready(self.core_id, batch_limit);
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
                    // The token's waker stays in its slot: a poll that does not
                    // consume the completion parks it and needs the waker.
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
    core_id: usize,
    /// Single-shard runs keep the original park behaviour (advance the virtual
    /// clock to the next event inside every turn). Multi-shard runs let the
    /// simulator scheduler own time advancement, so each shard's park only
    /// reports completions ready for this shard without moving time.
    advance_time: bool,
    park_count: u64,
}

impl SimDriver {
    pub(crate) fn new(shared: Rc<SimShared>, core_id: usize, advance_time: bool) -> Self {
        Self {
            shared,
            core_id,
            advance_time,
            park_count: 0,
        }
    }
}

impl crate::io::EventLoopDriver for SimDriver {
    fn park(&mut self, timeout: Duration) -> usize {
        self.park_count += 1;
        let mut kernel = self.shared.kernel.borrow_mut();
        let ready = if self.advance_time {
            kernel.park(timeout)
        } else {
            kernel.process_due();
            kernel.ready_count_for(self.core_id)
        };
        // Park may have moved virtual time and woken tasks that this turn will
        // poll; keep the turn's virtual clock on the same timeline.
        crate::clock::VirtualClockGuard::set_virtual_now(kernel.now_instant());
        ready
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
