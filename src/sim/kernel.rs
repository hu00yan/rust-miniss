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
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use crate::buffer::Buffer;
use crate::io::{
    CompletionKind, IoError, IoProvider, IoToken, Op, ResourceBalanceSnapshot, ResourceLedger,
};
use crate::sim::rng::DecisionSource;
use crate::sim::SimShared;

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
        _ => "other",
    }
}

fn completion_detail(kind: &CompletionKind) -> u64 {
    match kind {
        CompletionKind::PollAdd { events } => u64::from(*events),
        CompletionKind::ReadRent { buffer } => buffer.len() as u64,
        CompletionKind::WriteRent { bytes_written, .. } => *bytes_written as u64,
        CompletionKind::Write { bytes_written } => *bytes_written as u64,
        _ => 0,
    }
}

fn outcome_of(result: &Result<CompletionKind, IoError>) -> SimResult {
    match result {
        Ok(kind) => SimResult::Ok {
            label: completion_label(kind),
            detail: completion_detail(kind),
        },
        Err(IoError::Io(err)) => SimResult::Err(err.raw_os_error().unwrap_or(-1)),
        Err(IoError::Other(_)) => SimResult::Err(-1),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndRole {
    Reader,
    Writer,
}

#[derive(Debug, Clone, Copy)]
struct SimFd {
    pipe: u32,
    role: EndRole,
    open: bool,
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
    Close { fd: i32 },
    KernelTimeout { duration_us: u64 },
    ReadRent { fd: i32, buffer: Buffer },
    WriteRent { fd: i32, data: Buffer },
    WriteStatic { fd: i32, data: &'static [u8] },
    PollAdd { fd: i32, events: u32 },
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
                pipe: pipe_id,
                role: EndRole::Reader,
                open: true,
            },
        );
        self.fds.insert(
            write_fd,
            SimFd {
                pipe: pipe_id,
                role: EndRole::Writer,
                open: true,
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
            },
        );
        self.ledger.op_acquired();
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
            KernOp::Close { fd } => {
                entry.op = KernOp::Close { fd };
                let open = self.fds.get(&fd).is_some_and(|sim_fd| sim_fd.open);
                if !open {
                    self.schedule_completion(entry, Err(io_error(libc::EBADF)));
                    return;
                }
                self.close_fd(fd);
                self.schedule_completion(entry, Ok(CompletionKind::Close));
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
                self.start_fd_op(entry, fd, KernOp::ReadRent { fd, buffer });
            }
            KernOp::WriteRent { fd, data } => {
                self.start_fd_op(entry, fd, KernOp::WriteRent { fd, data });
            }
            KernOp::WriteStatic { fd, data } => {
                self.start_fd_op(entry, fd, KernOp::WriteStatic { fd, data });
            }
            KernOp::PollAdd { fd, events } => {
                self.start_fd_op(entry, fd, KernOp::PollAdd { fd, events });
            }
        }
    }

    fn start_fd_op(&mut self, mut entry: OpEntry, fd: i32, op: KernOp) {
        let open = self.fds.get(&fd).is_some_and(|sim_fd| sim_fd.open);
        entry.op = op;
        if !open {
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        }
        let Some(sim_fd) = self.fds.get(&fd).copied() else {
            self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            return;
        };
        let id = entry.token.id();
        let pipe_id = sim_fd.pipe;
        self.ops.insert(id, entry);
        let Some(pipe) = self.pipes.get_mut(&pipe_id) else {
            if let Some(entry) = self.ops.remove(&id) {
                self.schedule_completion(entry, Err(io_error(libc::EBADF)));
            }
            return;
        };
        pipe.waiters.push(id);
        self.pump_pipe(pipe_id);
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
        let Some(sim_fd) = self.fds.get_mut(&fd) else {
            return;
        };
        if !sim_fd.open {
            return;
        }
        sim_fd.open = false;
        let pipe_id = sim_fd.pipe;
        let role = sim_fd.role;
        if let Some(pipe) = self.pipes.get_mut(&pipe_id) {
            match role {
                EndRole::Reader => pipe.reader_open = false,
                EndRole::Writer => pipe.writer_open = false,
            }
        }
        self.record(SimEvent::Closed {
            at_us: self.now_us,
            fd,
        });
        self.pump_pipe(pipe_id);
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
                KernOp::ReadRent { fd, buffer } => {
                    let Some(sim_fd) = self.fds.get(fd) else {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    };
                    if sim_fd.pipe != pipe_id {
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
                KernOp::WriteRent { fd, .. } | KernOp::WriteStatic { fd, .. } => {
                    let Some(sim_fd) = self.fds.get(fd) else {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    };
                    if sim_fd.pipe != pipe_id {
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
                    let Some(sim_fd) = self.fds.get(fd) else {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    };
                    if sim_fd.pipe != pipe_id {
                        continue;
                    }
                    if !sim_fd.open {
                        return Some((token_id, PipeAction::Err(libc::EBADF)));
                    }
                    let mut ready = 0u32;
                    match sim_fd.role {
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
                other => Err(io_error_for_op(other)),
            },
            PipeAction::Read { available, cap } => {
                let KernOp::ReadRent { fd: _, buffer } = op else {
                    return Err(io_error_for_op(op));
                };
                if self.decisions.chance_pct(self.faults.io_error_pct) {
                    self.counters.injected_io_errors += 1;
                    return Err(io_error(libc::EIO));
                }
                let full = cap.min(available);
                let mut want = full;
                if self.faults.max_io_chunk > 0 {
                    want = want.min(self.faults.max_io_chunk);
                }
                if want > 1 && self.decisions.chance_pct(self.faults.short_io_pct) {
                    want = 1 + self.decisions.below((want - 1) as u64) as usize;
                }
                if want < full {
                    self.counters.short_transfers += 1;
                }
                let mut buffer = buffer;
                let bytes: Vec<u8> = match self.pipes.get_mut(&pipe_id) {
                    Some(pipe) => {
                        let bytes: Vec<u8> = pipe.buf.drain(..want).collect();
                        pipe.read += bytes.len() as u64;
                        bytes
                    }
                    None => return Err(io_error(libc::EBADF)),
                };
                self.counters.bytes_read += bytes.len() as u64;
                buffer.extend_from_slice(&bytes);
                Ok(CompletionKind::ReadRent { buffer })
            }
            PipeAction::WriteEpipe => match op {
                KernOp::WriteRent { .. } | KernOp::WriteStatic { .. } => Err(io_error(libc::EPIPE)),
                other => Err(io_error_for_op(other)),
            },
            PipeAction::Write { space } => {
                if self.decisions.chance_pct(self.faults.io_error_pct) {
                    self.counters.injected_io_errors += 1;
                    return Err(io_error(libc::EIO));
                }
                match op {
                    KernOp::WriteRent { fd: _, data } => {
                        let len = data.len();
                        let full = len.min(space);
                        let mut want = full;
                        if self.faults.max_io_chunk > 0 {
                            want = want.min(self.faults.max_io_chunk);
                        }
                        if want > 1 && self.decisions.chance_pct(self.faults.short_io_pct) {
                            want = 1 + self.decisions.below((want - 1) as u64) as usize;
                        }
                        if want < full {
                            self.counters.short_transfers += 1;
                        }
                        let bytes: Vec<u8> = data.as_ref()[..want].to_vec();
                        if let Some(pipe) = self.pipes.get_mut(&pipe_id) {
                            pipe.buf.extend(bytes.iter().copied());
                            pipe.written += want as u64;
                        }
                        self.counters.bytes_written += want as u64;
                        Ok(CompletionKind::WriteRent {
                            bytes_written: want,
                            data,
                        })
                    }
                    KernOp::WriteStatic { fd: _, data } => {
                        let len = data.len();
                        let full = len.min(space);
                        let mut want = full;
                        if self.faults.max_io_chunk > 0 {
                            want = want.min(self.faults.max_io_chunk);
                        }
                        if want > 1 && self.decisions.chance_pct(self.faults.short_io_pct) {
                            want = 1 + self.decisions.below((want - 1) as u64) as usize;
                        }
                        if want < full {
                            self.counters.short_transfers += 1;
                        }
                        if let Some(pipe) = self.pipes.get_mut(&pipe_id) {
                            pipe.buf.extend(data[..want].iter().copied());
                            pipe.written += want as u64;
                        }
                        self.counters.bytes_written += want as u64;
                        Ok(CompletionKind::Write {
                            bytes_written: want,
                        })
                    }
                    other => Err(io_error_for_op(other)),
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
            let Some(result) = entry.result else {
                continue;
            };
            let label = entry.op.label();
            let outcome = outcome_of(&result);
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
        self.ledger.snapshot(0, self.ops.len())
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
        // The production ledger's acquire/release counters exist only in
        // test/debug builds (release compiles them away); check the full
        // equation where the counters are live and the live table count always.
        if cfg!(any(test, debug_assertions))
            && (balance.pending_ops_acquired != self.counters.submitted
                || balance.pending_ops_released != self.counters.terminal_delivered)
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
        Ok(())
    }
}

fn io_error_for_op(op: KernOp) -> IoError {
    let _ = op;
    io_error(libc::EOPNOTSUPP)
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
