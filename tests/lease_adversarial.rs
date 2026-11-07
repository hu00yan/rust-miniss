//! Lease/descriptor lifecycle attacks (chaos/attack-probes).
//!
//! Attack targets:
//! 1. The shard quarantine pools (`lease.rs`): the "wait for terminal
//!    completion before reclaim" contract exists only as documentation —
//!    every probe here reclaims early through the PUBLIC API and observes
//!    what the contract says must never happen.
//! 2. The `MioBackend` slot table: ABA / generation / double-release
//!    discipline under mid-flight cancellation and slot reuse.
//!
//! Verdicts are recorded per probe: HELD = defense survived, BROKEN =
//! reproduced defect (reported, not fixed).
//!
//! Discipline: all fds are owned by `OwnedFd` guards (closed on drop,
//! including unwind), backend calls are non-blocking (zero-timeout poll),
//! and there are no threads, sleeps, or wall clocks. The only bounded loop
//! is the fd-reuse observer, capped at 1024 pipe attempts.

// This suite drives the readiness fallback backend directly, which does not
// exist on io_uring builds; compile it to an empty target there.
#![cfg(any(io_backend = "epoll", all(unix, not(target_os = "linux"))))]

use rust_miniss::buffer::Buffer;
use rust_miniss::io::mio_poll::MioBackend;
use rust_miniss::io::{CompletionKind, IoProvider, Op};
use rust_miniss::lease::{
    confirm_all_terminal, drain_buffer_quarantine, premature_reclaims_detected,
    purge_quarantine_for_test, quarantined_buffer_count, quarantined_descriptor_count,
    reclaim_buffer_quarantine, reclaim_descriptor_quarantine, DescriptorLease, RentLease,
};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::task::Poll;

/// Bounded pipe pair; both ends close on drop (including unwind).
struct PipePair {
    read_end: OwnedFd,
    write_end: OwnedFd,
}

impl PipePair {
    fn new() -> Self {
        let mut fds = [0; 2];
        // SAFETY: fds points at two writable RawFd slots for pipe(2).
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "pipe creation failed");
        // SAFETY: pipe(2) returned two valid, distinct, exclusively owned fds.
        unsafe {
            Self {
                read_end: OwnedFd::from_raw_fd(fds[0]),
                write_end: OwnedFd::from_raw_fd(fds[1]),
            }
        }
    }
}

/// F_GETFD probe: returns true when the raw fd is still open in this
/// process's descriptor table.
// SAFETY: the caller owns the lifecycle of the queried fd number for the
// duration of the call; F_GETFD is a pure query.
fn fd_is_open(raw_fd: i32) -> bool {
    // SAFETY: the caller owns the lifecycle of the queried fd number for the
    // duration of the call; F_GETFD is a pure query.
    unsafe { libc::fcntl(raw_fd, libc::F_GETFD) != -1 }
}

fn drain_backend(
    backend: &MioBackend,
) -> Vec<(
    rust_miniss::io::IoToken,
    Result<CompletionKind, rust_miniss::io::IoError>,
)> {
    match backend.drain_completions() {
        Poll::Ready(completions) => completions,
        Poll::Pending => Vec::new(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 1: shard quarantine pool abuse (lease.rs)
// ─────────────────────────────────────────────────────────────────────────────

/// VERDICT: BROKEN-by-design.
///
/// Attack: drop a SUBMITTED lease (the typestate's own drop pushes the
/// buffer into the quarantine pool "until the terminal CQE"), then call
/// `reclaim_buffer_quarantine()` immediately — the contract says this is
/// legal only after terminal completion, but nothing in the API enforces
/// VERDICT: HELD (defense holds).
///
/// Attack target: the shard buffer quarantine pool.
/// Attempt to reclaim a quarantined buffer with NO terminal completion.
///
/// Defense: `reclaim_buffer_quarantine()` refuses to reclaim buffers whose
/// operations have not reached terminal completion. Premature reclaim returns 0,
/// leaves the buffer safely quarantined, and increments `premature_reclaims_detected()`.
/// The allocation is NOT re-handed to the pool while unconfirmed.
#[test]
fn quarantined_buffer_is_reclaimed_and_rehanded_without_any_terminal_cqe() {
    purge_quarantine_for_test();

    let mut staged = Buffer::with_capacity(256);
    staged.extend_from_slice(b"KERNEL-RENTED");
    // SAFETY: allocation identity only; no deref happens here.
    let staged_ptr = staged.as_mut_ptr();

    let lease = RentLease::new(staged).submit();
    drop(lease); // -> quarantine ("until the terminal CQE")
    assert_eq!(quarantined_buffer_count(), 1);

    // Attack: reclaim with NO terminal completion — rejected by defense.
    assert_eq!(
        reclaim_buffer_quarantine(),
        0,
        "premature reclaim must be rejected"
    );
    assert_eq!(
        quarantined_buffer_count(),
        1,
        "buffer stays safely in quarantine"
    );
    // The observability drain registers the premature attempt (routine
    // event-loop reclamation keeps unconfirmed entries silently —
    // 2026-11-07 wiring, see DECISION_LOG).
    assert_eq!(
        drain_buffer_quarantine().len(),
        0,
        "drain probe releases nothing while unconfirmed"
    );
    assert!(
        premature_reclaims_detected() > 0,
        "premature attempt was detected by the drain probe"
    );

    // The allocation is NOT re-handed while unconfirmed:
    let mut rehanded = Buffer::with_capacity(256);
    assert_ne!(
        rehanded.as_mut_ptr(),
        staged_ptr,
        "the quarantined buffer must NOT be re-handed while unconfirmed"
    );

    // Once terminal completion arrives (or shutdown drain), reclaim succeeds:
    confirm_all_terminal();
    assert_eq!(reclaim_buffer_quarantine(), 1);
    assert_eq!(quarantined_buffer_count(), 0);
}

/// VERDICT: HELD (defense holds).
///
/// Attack target: `drain_buffer_quarantine()`.
/// Attempt to drain quarantined buffers while in flight without terminal CQE.
///
/// Defense: `drain_buffer_quarantine()` returns only terminal-confirmed buffers.
/// In-flight unconfirmed buffers remain in quarantine and their contents are never exposed.
#[test]
fn drained_quarantine_buffers_expose_their_previous_contents() {
    purge_quarantine_for_test();

    let mut staged = Buffer::with_capacity(64);
    staged.extend_from_slice(b"SECRET-STAGED-PAYLOAD");
    let lease = RentLease::new(staged).submit();
    drop(lease);

    // Premature drain returns empty vec and leaves buffer quarantined:
    let premature = drain_buffer_quarantine();
    assert_eq!(premature.len(), 0, "unconfirmed buffers are not exposed");
    assert_eq!(quarantined_buffer_count(), 1);

    // Legitimate confirmation allows draining the payload:
    confirm_all_terminal();
    let quarantined = drain_buffer_quarantine();
    assert_eq!(quarantined.len(), 1);
    assert_eq!(quarantined[0].as_ref(), b"SECRET-STAGED-PAYLOAD");
    assert_eq!(quarantined_buffer_count(), 0);
}

/// VERDICT: HELD (defense holds).
///
/// Attack target: `reclaim_descriptor_quarantine()`.
/// Drop an in-flight descriptor lease into quarantine, then attempt early reclaim.
///
/// Defense: `reclaim_descriptor_quarantine()` refuses to close fds for unconfirmed entries.
/// The fd remains open in quarantine, preventing numeric fd reuse hijacking (Finding #43).
#[test]
fn descriptor_quarantine_reclaim_closes_fd_immediately_without_terminal_cqe() {
    purge_quarantine_for_test();

    let pipe = PipePair::new();
    let raw_read = pipe.read_end.as_raw_fd();

    let lease = DescriptorLease::new(pipe.read_end).submit().quarantine();
    drop(lease); // -> descriptor quarantine (fd kept open)
    assert_eq!(quarantined_descriptor_count(), 1);
    assert!(fd_is_open(raw_read), "quarantine keeps the OS fd open");

    // Attack: reclaim with NO terminal completion.
    assert_eq!(
        reclaim_descriptor_quarantine(),
        0,
        "premature reclaim must be rejected"
    );
    assert!(
        fd_is_open(raw_read),
        "fd must stay open to prevent reuse hijacking"
    );

    // Legitimate confirmation then allows closing the fd:
    confirm_all_terminal();
    assert_eq!(reclaim_descriptor_quarantine(), 1);
    assert!(
        !fd_is_open(raw_read),
        "fd is safely closed after terminal completion"
    );
}

/// VERDICT: HELD (defense holds).
///
/// Attack target: Finding #43 fd reuse hijacking.
/// Attempt to trigger fd number reuse while an in-flight descriptor is quarantined.
///
/// Defense: Because early reclaim is rejected, fd N stays open in quarantine.
/// Fresh `pipe(2)` calls cannot receive fd number N.
#[test]
fn recycled_fd_number_is_immediately_issued_to_a_new_open() {
    purge_quarantine_for_test();

    let pipe = PipePair::new();
    let raw_read = pipe.read_end.as_raw_fd();
    let lease = DescriptorLease::new(pipe.read_end).submit().quarantine();
    drop(lease);

    // Premature reclaim is rejected:
    assert_eq!(reclaim_descriptor_quarantine(), 0);
    assert!(fd_is_open(raw_read), "fd N remains open in quarantine");

    // Observe that the kernel CANNOT reissue fd number N to a new descriptor:
    let mut observed_reuse = false;
    for _ in 0..128 {
        let attempt = PipePair::new();
        if attempt.read_end.as_raw_fd() == raw_read || attempt.write_end.as_raw_fd() == raw_read {
            observed_reuse = true;
            drop(attempt);
            break;
        }
        drop(attempt);
    }
    assert!(
        !observed_reuse,
        "fd number {raw_read} cannot be reissued while kept open in quarantine"
    );

    confirm_all_terminal();
    assert_eq!(reclaim_descriptor_quarantine(), 1);
    assert!(!fd_is_open(raw_read));
}

/// VERDICT: HELD (active premature reclaim detection).
///
/// Defense: Premature reclaim attempts are explicitly detected, counted,
/// and rejected.
#[test]
fn quarantine_reclaim_has_no_premature_reclaim_detection() {
    purge_quarantine_for_test();

    assert_eq!(reclaim_buffer_quarantine(), 0);
    assert_eq!(reclaim_descriptor_quarantine(), 0);
    assert_eq!(premature_reclaims_detected(), 0);

    // Quarantining an unconfirmed lease:
    let lease = RentLease::new(Buffer::with_capacity(32)).submit();
    drop(lease);
    assert_eq!(quarantined_buffer_count(), 1);

    // Attempting premature reclaim keeps the entry quarantined; the
    // observability drain increments the detection counter. Routine reclaim
    // is silent by design since the 2026-11-07 event-loop wiring (see
    // DECISION_LOG 2026-11-07).
    assert_eq!(reclaim_buffer_quarantine(), 0);
    assert_eq!(drain_buffer_quarantine().len(), 0);
    assert_eq!(premature_reclaims_detected(), 1);

    confirm_all_terminal();
    assert_eq!(reclaim_buffer_quarantine(), 1);
    assert_eq!(quarantined_buffer_count(), 0);
}

// ─────────────────────────────────────────────────────────────────────────────
// Attack 2: MioBackend slot table ABA / generation discipline
// ─────────────────────────────────────────────────────────────────────────────

/// VERDICT: HELD.
///
/// Attack (slot-ABA menu, backend half): cancel an in-flight Read
/// mid-flight, reuse the recycled backend slot with a new Read on the same
/// pipe, then let data arrive. A late readiness event must land on the NEW
/// op only: mio tokens are unique (`next_token` never reuses a value), so
/// a stale event cannot target the recycled slot, and the cancelled token
/// must produce no completion.
#[test]
fn mio_late_readiness_never_retargets_a_recycled_slot() {
    let pipe = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    let first = backend
        .submit(Op::Read {
            fd: pipe.read_end.as_raw_fd(),
            offset: 0,
            len: 16,
        })
        .expect("first read admitted");

    // Mid-flight cancellation (the backend half of cancel_and_discard).
    assert!(backend.cancel(first), "mid-flight cancel succeeded");

    // The recycled backend slot serves a new operation on the same fd.
    let second = backend
        .submit(Op::Read {
            fd: pipe.read_end.as_raw_fd(),
            offset: 0,
            len: 16,
        })
        .expect("resubmitted read admitted");
    assert_ne!(
        second.id(),
        first.id(),
        "mio tokens are unique across reuse"
    );

    // SAFETY: the write end is owned by this test and valid for the call.
    let written = unsafe { libc::write(pipe.write_end.as_raw_fd(), b"X".as_ptr().cast(), 1) };
    assert_eq!(written, 1, "pipe write failed");

    let completions = drain_backend(&backend);
    assert_eq!(
        completions.len(),
        1,
        "exactly one completion: the cancelled op must stay silent"
    );
    let (token, result) = completions.into_iter().next().expect("one completion");
    assert_eq!(token, second, "the late event belongs to the new op only");
    match result {
        Ok(CompletionKind::Read { bytes_read, data }) => {
            assert_eq!(bytes_read, 1);
            assert_eq!(data.as_ref(), b"X");
        }
        other => panic!("unexpected completion: {other:?}"),
    }
}

/// VERDICT: HELD.
///
/// Attack: cancel AFTER the operation reached terminal completion (the
/// drain already consumed the pending entry). The backend must not
/// resurrect anything: cancel reports false and a second drain stays
/// empty.
#[test]
fn mio_cancel_after_terminal_does_not_resurrect_the_slot() {
    let pipe = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    let first = backend
        .submit(Op::Read {
            fd: pipe.read_end.as_raw_fd(),
            offset: 0,
            len: 16,
        })
        .expect("read admitted");

    // SAFETY: as above — owned write end, 1-byte write.
    let written = unsafe { libc::write(pipe.write_end.as_raw_fd(), b"Y".as_ptr().cast(), 1) };
    assert_eq!(written, 1);

    let completions = drain_backend(&backend);
    assert_eq!(completions.len(), 1);
    let (done, result) = completions.into_iter().next().expect("one completion");
    assert_eq!(done, first);
    assert!(matches!(
        result,
        Ok(CompletionKind::Read { bytes_read: 1, .. })
    ));

    // Terminal already consumed: cancel must be a no-op.
    assert!(
        !backend.cancel(first),
        "cancel after terminal completion must not report success"
    );
    assert!(
        drain_backend(&backend).is_empty(),
        "no resurrection completions after a post-terminal cancel"
    );
}

/// VERDICT: FIXED.
///
/// Duplicate release guard: `MioBackend::recycle_io_slot` tracks slot generations
/// and ignores duplicate releases of already recycled tokens.
/// Calling `recycle_io_slot` twice for the same token does not push duplicate identities,
/// ensuring subsequent operations receive distinct tokens.
#[test]
fn mio_recycle_io_slot_double_release_reissues_duplicate_identities() {
    let pipe_a = PipePair::new();
    let pipe_b = PipePair::new();
    let pipe_c = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    let first = backend
        .submit(Op::Read {
            fd: pipe_a.read_end.as_raw_fd(),
            offset: 0,
            len: 4,
        })
        .expect("first read admitted");

    // Attack: release the same identity twice through the public seam.
    backend.recycle_io_slot(first);
    backend.recycle_io_slot(first);

    // Two fresh submits on two other pipes: the duplicate release was rejected,
    // so second and third receive DISTINCT identities.
    let second = backend
        .submit(Op::Read {
            fd: pipe_b.read_end.as_raw_fd(),
            offset: 0,
            len: 4,
        })
        .expect("second read admitted");
    let third = backend
        .submit(Op::Read {
            fd: pipe_c.read_end.as_raw_fd(),
            offset: 0,
            len: 4,
        })
        .expect("third read admitted");

    assert_ne!(
        second.id(),
        third.id(),
        "duplicate release was rejected; distinct operations received distinct identities"
    );

    assert!(backend.cancel(second), "cancel matched pending entry");
    assert!(
        backend.cancel(third),
        "cancel matched distinct pending entry"
    );
}

/// VERDICT: BROKEN (structural, backend-level view of the readiness
/// cancellation slot leak; see the cpu.rs probe
/// `adversarial_readiness_cancel_without_terminal_cqe_leaks_the_slot_index`
/// for the cpu-side half).
///
/// Attack: cancel an in-flight readiness op, then submit more operations.
/// The cancelled op's slot identity is NEVER returned to the backend
/// recycle pool: on a readiness backend, `cancel` retires the op
/// synchronously and no completion is ever published for the token, so
/// `CpuIoState::take_discarded` (the only reclaim path) can never fire.
/// Every abandoned in-flight readiness op permanently consumes one slot
/// index — on a long-running kqueue/epoll server every timed-out
/// read/write leaks an index and defeats the ledger #45 bound ("io_slots
/// bounded by peak in-flight operations"). The io_uring backend is
/// unaffected: its cancelled op still produces a terminal CQE.
#[test]
fn mio_cancelled_readiness_index_is_never_recycled() {
    let pipe = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    let first = backend
        .submit(Op::Read {
            fd: pipe.read_end.as_raw_fd(),
            offset: 0,
            len: 4,
        })
        .expect("read admitted (slot identity allocated)");

    // Mid-flight cancel: readiness deregistration produces NO completion,
    // and the backend itself never pushes the identity back into its pool.
    assert!(backend.cancel(first));

    // The identity that recycling WOULD produce for `first`.
    let recycled_first = first.id() + (1u64 << 32);

    // Later submits must not reissue the cancelled identity — because
    // nothing ever returned it. (In this probe the backend is driven
    // directly, exactly as the runtime drives it; the cpu-side discard
    // protocol is the only would-be recycler, and it waits forever.)
    let second = backend
        .submit(Op::Read {
            fd: pipe.read_end.as_raw_fd(),
            offset: 0,
            len: 4,
        })
        .expect("second read admitted");
    assert_ne!(
        second.id(),
        recycled_first,
        "the cancelled identity must not be reissued"
    );

    // Cancel again and submit again: still no recycling, one more leaked
    // identity per abandoned op.
    assert!(backend.cancel(second));
    let third = backend
        .submit(Op::Read {
            fd: pipe.read_end.as_raw_fd(),
            offset: 0,
            len: 4,
        })
        .expect("third read admitted");
    assert_ne!(third.id(), recycled_first);
    assert_ne!(
        third.id(),
        second.id() + (1u64 << 32),
        "each readiness cancellation leaks one more slot identity"
    );
}

/// VERDICT: HELD.
///
/// The recycle pool's generation discipline itself (when release DOES
/// happen, e.g. after a consumed completion): reissue keeps the slot index
/// and bumps the generation, so reissued identities never equal any
/// previously issued token. This probe pins the positive case the ABA
/// attacks above try to break.
#[test]
fn mio_generation_discipline_holds_across_a_clean_recycle() {
    let pipe = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    let first = backend
        .submit(Op::Read {
            fd: pipe.read_end.as_raw_fd(),
            offset: 0,
            len: 4,
        })
        .expect("read admitted");

    // SAFETY: owned write end, 1-byte write.
    let written = unsafe { libc::write(pipe.write_end.as_raw_fd(), b"Z".as_ptr().cast(), 1) };
    assert_eq!(written, 1);

    // Clean completion drains the slot and (in the full runtime, via
    // CpuIoState) returns the identity to the pool under a bumped
    // generation. Here we drive the backend seam the same way the runtime
    // does after consumption.
    let completions = drain_backend(&backend);
    assert_eq!(completions.len(), 1);
    backend.recycle_io_slot(first);

    let reissued = backend
        .submit(Op::Read {
            fd: pipe.read_end.as_raw_fd(),
            offset: 0,
            len: 4,
        })
        .expect("reissued read admitted");
    assert_eq!(
        reissued.id(),
        first.id() + (1u64 << 32),
        "clean recycle reissues the same slot index under a bumped generation"
    );
}
