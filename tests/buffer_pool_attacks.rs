//! I/O-layer buffer lifecycle attacks (chaos/attack-probes).
//!
//! Each probe attacks one seam of the rented-buffer lifecycle against the
//! REAL readiness backend (mio/kqueue on this platform) and records a
//! verdict: HELD = the defense survived, BROKEN = reproduced defect.
//!
//! Discipline: fds are owned by `OwnedFd` guards (closed on drop, including
//! unwind), every backend call is non-blocking (`drain_completions` polls
//! with a zero timeout), and no threads, sleeps, or wall clocks are used.
//! Pipe writes complete synchronously into the kernel buffer, so readiness
//! is observable on the next zero-timeout poll without waiting.

// This suite drives the readiness fallback backend directly, which does not
// exist on io_uring builds; compile it to an empty target there.
#![cfg(any(io_backend = "epoll", all(unix, not(target_os = "linux"))))]

use rust_miniss::buffer::Buffer;
use rust_miniss::io::mio_poll::MioBackend;
use rust_miniss::io::{CompletionKind, IoProvider, Op};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::task::Poll;

/// Bounded pipe pair; both ends close on drop (including unwind), so an
/// assertion panic can never leak a descriptor.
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

/// Write `payload` to the pipe write end; the syscall either writes all of
/// it or the probe fails loudly (pipe capacity is far above these payloads).
fn write_all(pipe: &PipePair, payload: &[u8]) {
    // SAFETY: the write end is owned by the test and valid for the call.
    let written = unsafe {
        libc::write(
            pipe.write_end.as_raw_fd(),
            payload.as_ptr().cast(),
            payload.len(),
        )
    };
    assert_eq!(written, payload.len() as isize, "short pipe write");
}

/// Drain the backend once; returns the completions or an empty vec on
/// Pending. Never blocks: the underlying poll uses a zero timeout.
fn drain(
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

/// VERDICT: HELD for correctness, with evidence for the lease-layer report.
///
/// Attack: stage a rented buffer in an in-flight `Op::ReadRent`, cancel it
/// mid-flight (the backend's recycle_slot drops the staged buffer back into
/// the thread-local pool), then immediately rent a buffer of the same size.
/// The pool hands the SAME allocation to the new rent, with the staged
/// buffer's previous contents fully intact — no quarantine, no poison, no
/// zeroization. If the kernel had written into the old buffer between
/// cancel and re-rent, the new owner would observe those stale bytes. The
/// ordering that actually protects the new owner is "cancel retires the op
/// before the buffer is dropped", enforced only by the cancellation
/// protocol's discipline, not by the pool.
#[test]
fn readrent_midflight_cancel_rehands_staged_buffer_with_stale_content_intact() {
    let pipe = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    // Stage a recognizable pattern in the rented buffer.
    let mut staged = Buffer::with_capacity(64);
    staged.resize(64, 0xAA);
    // SAFETY: as_mut_ptr reads the allocation identity; no deref happens.
    let staged_ptr = staged.as_mut_ptr();

    let token = backend
        .submit(Op::ReadRent {
            fd: pipe.read_end.as_raw_fd(),
            buffer: staged,
        })
        .expect("read rent admitted");

    // Mid-flight cancel before any readiness event: the staged buffer is
    // dropped by the backend's slot recycle and re-enters the pool.
    assert!(backend.cancel(token), "mid-flight cancel succeeded");

    // The next same-size rent receives the SAME allocation.
    let mut rehanded = Buffer::with_capacity(64);
    assert_eq!(
        rehanded.as_mut_ptr(),
        staged_ptr,
        "the recycled allocation was rehanded to the next rent immediately"
    );

    // The old contents survive into the new owner: the pool does not
    // zeroize or quarantine. (Safe here because the cancelled op provably
    // never wrote: no readiness event was harvested before the cancel.)
    // SAFETY: the whole 64-byte allocation was initialized by `resize`
    // above and is still intact.
    unsafe { rehanded.set_len(64) };
    assert!(
        rehanded.as_ref().iter().all(|byte| *byte == 0xAA),
        "stale staged content is handed to the new owner unpoisoned"
    );
}

/// VERDICT: HELD.
///
/// Attack sequence from the slot-ABA menu, buffer half: cancel an in-flight
/// ReadRent mid-flight, resubmit on the same pipe with a fresh rent, then
/// let data arrive. The kernel writes the NEW op's payload into the reused
/// allocation and exactly one completion is published — for the new token
/// only, with the fresh payload. The cancelled token produces no completion
/// and none of the old buffer's stale pattern (0xAA) survives.
#[test]
fn readrent_completion_after_rehand_delivers_fresh_payload_to_the_reused_allocation() {
    let pipe = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    let mut staged = Buffer::with_capacity(64);
    staged.resize(64, 0xAA);
    // SAFETY: allocation identity only; no deref.
    let staged_ptr = staged.as_mut_ptr();

    let first = backend
        .submit(Op::ReadRent {
            fd: pipe.read_end.as_raw_fd(),
            buffer: staged,
        })
        .expect("first read rent admitted");

    // Cancel before any event, then resubmit with the rehanded allocation.
    assert!(backend.cancel(first));
    let mut rehanded = Buffer::with_capacity(64);
    assert_eq!(rehanded.as_mut_ptr(), staged_ptr, "allocation reused");

    let second = backend
        .submit(Op::ReadRent {
            fd: pipe.read_end.as_raw_fd(),
            buffer: rehanded,
        })
        .expect("second read rent admitted");
    assert_ne!(second.id(), first.id(), "mio tokens stay unique");

    write_all(&pipe, b"PAYLOAD");
    let completions = drain(&backend);
    assert_eq!(
        completions.len(),
        1,
        "exactly one completion: the cancelled op must stay silent"
    );
    let (token, result) = completions.into_iter().next().expect("one completion");
    assert_eq!(
        token, second,
        "the completion belongs to the resubmitted op"
    );
    match result {
        Ok(CompletionKind::ReadRent { buffer }) => {
            assert_eq!(buffer.as_ref(), b"PAYLOAD");
            assert_eq!(
                buffer.len(),
                7,
                "only the kernel-written length is published"
            );
            // SAFETY: allocation identity check on the completed buffer.
            assert_eq!(
                buffer.as_ref().as_ptr(),
                staged_ptr as *const u8,
                "the payload landed in the reused allocation"
            );
        }
        other => panic!("unexpected completion: {other:?}"),
    }
}

/// VERDICT: HELD.
///
/// Attack the publish boundary through the real call site: a read into a
/// 64-byte rent where the kernel writes 3 bytes must publish exactly 3
/// bytes. The spare capacity (61 uninitialized bytes) must stay hidden
/// behind len == 3 on the safe `AsRef`/`Deref` surface.
#[test]
fn readrent_normal_completion_publishes_only_the_kernel_written_length() {
    let pipe = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    let rented = Buffer::with_capacity(64);
    let token = backend
        .submit(Op::ReadRent {
            fd: pipe.read_end.as_raw_fd(),
            buffer: rented,
        })
        .expect("read rent admitted");

    write_all(&pipe, b"XYZ");
    let completions = drain(&backend);
    assert_eq!(completions.len(), 1);
    let (done, result) = completions.into_iter().next().expect("one completion");
    assert_eq!(done, token);
    match result {
        Ok(CompletionKind::ReadRent { buffer }) => {
            assert_eq!(buffer.as_ref(), b"XYZ");
            assert_eq!(buffer.len(), 3);
            assert_eq!(buffer.capacity(), 64);
        }
        other => panic!("unexpected completion: {other:?}"),
    }
}

/// VERDICT: HELD.
///
/// The rented write path roundtrips the payload unchanged: WriteRent of
/// b"OUT" through the backend lands those bytes on the pipe's read end.
#[test]
fn writerent_roundtrip_preserves_payload() {
    let pipe = PipePair::new();
    let backend = MioBackend::new().expect("mio backend");

    let mut data = Buffer::with_capacity(8);
    data.extend_from_slice(b"OUT");
    let token = backend
        .submit(Op::WriteRent {
            fd: pipe.write_end.as_raw_fd(),
            data,
        })
        .expect("write rent admitted");

    let completions = drain(&backend);
    assert_eq!(completions.len(), 1);
    let (done, result) = completions.into_iter().next().expect("one completion");
    assert_eq!(done, token);
    match result {
        Ok(CompletionKind::WriteRent { bytes_written, .. }) => {
            assert_eq!(bytes_written, 3);
        }
        other => panic!("unexpected completion: {other:?}"),
    }

    // Read the payload back through the pipe's read end.
    let mut buf = [0u8; 8];
    // SAFETY: the read end is owned by the test and buf outlives the call.
    let n = unsafe {
        libc::read(
            pipe.read_end.as_raw_fd(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    assert_eq!(n, 3);
    assert_eq!(&buf[..3], b"OUT");
}
