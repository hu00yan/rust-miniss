//! Deterministic simulator pins (Tier 2: virtual time, no real sockets,
//! threads, or sleep; kept out of `just fast` per the Tier-1 protocol-sim
//! rule). Design and semantics mapping live in `src/sim/mod.rs` and
//! `docs/SIMULATOR.md`.

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use rust_miniss::buffer::Buffer;
use rust_miniss::cpu::with_io_state;
use rust_miniss::io::future::IoFuture;
use rust_miniss::io::{arm_readiness, CompletionKind, IoError, Op};
use rust_miniss::sim::{IoProtocol, SimConfig, SimFailure, SimFaults, Simulator};
use rust_miniss::timer::SleepFuture;

const PROTOCOLS: [IoProtocol; 2] = [IoProtocol::Completion, IoProtocol::Readiness];

async fn submit_op(op: Op) -> Result<CompletionKind, IoError> {
    let token = with_io_state(|state| state.io_backend.submit(op))?;
    IoFuture::new(token).await
}

/// Closes a simulated fd, retrying a submit rejection (a legal injected
/// fault). Returns whether the close was accepted.
async fn close_fd(ctx: &rust_miniss::sim::SimContext, fd: i32) -> bool {
    for _ in 0..8 {
        match submit_op(Op::Close { fd }).await {
            Ok(CompletionKind::Close) => return true,
            Ok(_) => break,
            Err(err)
                if matches!(
                    &err,
                    IoError::Io(io) if io.raw_os_error() == Some(libc::ENOMEM)
                ) =>
            {
                continue
            }
            Err(_) => break,
        }
    }
    ctx.fail("close_rejected");
    false
}

fn is_injected_error(err: &IoError) -> bool {
    matches!(
        err,
        IoError::Io(io)
            if matches!(
                io.raw_os_error(),
                Some(libc::ENOMEM) | Some(libc::EIO) | Some(libc::EPIPE)
            )
    )
}

fn adversarial_faults() -> SimFaults {
    SimFaults {
        latency_us: (1, 300),
        max_io_chunk: 5,
        reject_submit_pct: 4,
        io_error_pct: 4,
        short_io_pct: 35,
        shuffle_ready: true,
    }
}

#[derive(Default)]
struct PipeOracle {
    expected: Vec<u8>,
    received: Vec<u8>,
    saw_error: bool,
}

/// Randomised byte-stream workload over one bounded simulated pipe: a writer
/// emits journaled chunks, a reader drains them, and a checker verifies the
/// bytes after both finish.
fn pipe_workload(sim: &mut Simulator) {
    let ctx = sim.context();
    let (read_fd, write_fd) = sim.open_pipe(16);
    let oracle = Rc::new(RefCell::new(PipeOracle::default()));

    let (done_tx_w, done_rx_w) = futures::channel::oneshot::channel::<()>();
    let (done_tx_r, done_rx_r) = futures::channel::oneshot::channel::<()>();

    {
        let ctx = ctx.clone();
        let oracle = oracle.clone();
        sim.spawn(async move {
            let chunks = ctx.random_below(6) + 3;
            for _ in 0..chunks {
                let len = (ctx.random_below(12) + 1) as usize;
                let base = ctx.random_below(251) as u8;
                let payload: Vec<u8> = (0..len)
                    .map(|index| base.wrapping_add(index as u8))
                    .collect();
                let mut data = Buffer::from_slice(&payload);
                while !data.is_empty() {
                    match submit_op(Op::WriteRent { fd: write_fd, data }).await {
                        Ok(CompletionKind::WriteRent {
                            bytes_written,
                            data: returned,
                        }) => {
                            if bytes_written == 0 {
                                ctx.fail("write_zero");
                                break;
                            }
                            let mut data_mut = returned;
                            {
                                let mut state = oracle.borrow_mut();
                                state
                                    .expected
                                    .extend_from_slice(&data_mut.as_ref()[..bytes_written]);
                            }
                            data_mut.advance(bytes_written);
                            data = data_mut;
                        }
                        Ok(_) => {
                            ctx.fail("write_completion_kind");
                            break;
                        }
                        Err(err) => {
                            if is_injected_error(&err) {
                                oracle.borrow_mut().saw_error = true;
                            } else {
                                ctx.fail("unexpected_write_error");
                            }
                            data = Buffer::empty();
                        }
                    }
                }
                if ctx.random_below(2) == 0 {
                    let ms = 1 + ctx.random_below(3);
                    rust_miniss::timer::sleep(Duration::from_millis(ms)).await;
                }
            }
            let _ = close_fd(&ctx, write_fd).await;
            let _ = done_tx_w.send(());
        });
    }

    {
        let ctx = ctx.clone();
        let oracle = oracle.clone();
        sim.spawn(async move {
            loop {
                let buffer = Buffer::new_uninitialized(8);
                match submit_op(Op::ReadRent {
                    fd: read_fd,
                    buffer,
                })
                .await
                {
                    Ok(CompletionKind::ReadRent { buffer }) => {
                        if buffer.is_empty() {
                            break;
                        }
                        oracle.borrow_mut().received.extend_from_slice(&buffer);
                        if ctx.random_below(3) == 0 {
                            let ms = 1 + ctx.random_below(2);
                            rust_miniss::timer::sleep(Duration::from_millis(ms)).await;
                        }
                    }
                    Ok(_) => {
                        ctx.fail("read_completion_kind");
                        break;
                    }
                    Err(err) => {
                        if is_injected_error(&err) {
                            oracle.borrow_mut().saw_error = true;
                        } else {
                            ctx.fail("unexpected_read_error");
                        }
                        break;
                    }
                }
            }
            let _ = close_fd(&ctx, read_fd).await;
            let _ = done_tx_r.send(());
        });
    }

    {
        let ctx = ctx.clone();
        let oracle = oracle.clone();
        sim.spawn(async move {
            let _ = done_rx_w.await;
            let _ = done_rx_r.await;
            let state = oracle.borrow();
            if state.saw_error {
                if !state.expected.starts_with(&state.received) {
                    ctx.fail("received_not_a_prefix");
                }
            } else if state.expected != state.received {
                ctx.fail("bytes_mismatch");
            }
        });
    }
}

#[test]
fn same_seed_replays_identically_and_the_digest_is_pinned() {
    let config = SimConfig::seeded(7).with_faults(adversarial_faults());
    let first = Simulator::run_scenario(config, pipe_workload);
    assert!(first.is_ok(), "{}", first.failure_detail());
    let second = Simulator::run_scenario(config, pipe_workload);
    assert_eq!(first.trace_digest, second.trace_digest);
    assert_eq!(first.decisions, second.decisions);
    assert_eq!(first.counters, second.counters);
    assert_eq!(first.steps, second.steps);
    assert_eq!(first.virtual_time_us, second.virtual_time_us);
    assert_eq!(first.failure, second.failure);

    // Golden determinism pin: the digest is a pure function of the seed, the
    // scenario and this crate's simulation code. Update deliberately when that
    // code changes; never by rerunning until green.
    assert_eq!(
        first.trace_digest, 0x4952_6f7a_fecf_06cd,
        "seed=7 golden digest changed; update deliberately after reviewing why"
    );

    let other = Simulator::run_scenario(
        SimConfig::seeded(8).with_faults(adversarial_faults()),
        pipe_workload,
    );
    assert_ne!(
        first.trace_digest, other.trace_digest,
        "different seeds must diverge (fault decisions / workload draws are live)"
    );
}

#[test]
fn decision_journal_replay_reproduces_the_run() {
    let config = SimConfig::seeded(7).with_faults(adversarial_faults());
    let original = Simulator::run_scenario(config, pipe_workload);
    assert!(original.is_ok(), "{}", original.failure_detail());

    let replay = Simulator::replay_scenario(config, &original.decisions, pipe_workload);
    assert_eq!(replay.trace_digest, original.trace_digest);
    assert_eq!(replay.decisions, original.decisions);
    assert_eq!(replay.counters, original.counters);
    assert_eq!(replay.steps, original.steps);
    assert_eq!(replay.failure, original.failure);

    // A truncated journal falls back to the seeded stream past its end; the
    // fallback draws are recorded, and replaying that new journal is exact.
    let truncated = &original.decisions[..original.decisions.len() / 2];
    let short = Simulator::replay_scenario(config, truncated, pipe_workload);
    let short_again = Simulator::replay_scenario(config, &short.decisions, pipe_workload);
    assert_eq!(short_again.trace_digest, short.trace_digest);
    assert_eq!(short_again.decisions, short.decisions);
    assert_eq!(short_again.counters, short.counters);
}

#[test]
fn faulty_pipe_workload_quiesces_with_exact_bytes_across_seeds() {
    let faults = adversarial_faults();
    let mut rejected = 0u64;
    let mut io_errors = 0u64;
    let mut shorts = 0u64;
    let mut runs = 0u32;
    for seed in 0..16u64 {
        for protocol in PROTOCOLS {
            let config = SimConfig::seeded(seed)
                .with_faults(faults)
                .with_protocol(protocol);
            let report = Simulator::run_scenario(config, pipe_workload);
            assert!(
                report.is_ok(),
                "seed={seed} protocol={protocol:?}: {} (digest {:#x})",
                report.failure_detail(),
                report.trace_digest
            );
            assert!(report.snapshot.is_zero(), "seed={seed} snapshot not zero");
            assert!(report.counters.submitted > 0);
            assert!(report.counters.bytes_read <= report.counters.bytes_written);
            if report.counters.injected_io_errors == 0 && report.counters.rejected_submits == 0 {
                assert_eq!(
                    report.counters.bytes_read, report.counters.bytes_written,
                    "seed={seed} protocol={protocol:?}: lossless run must move equal bytes"
                );
            }
            rejected += report.counters.rejected_submits;
            io_errors += report.counters.injected_io_errors;
            shorts += report.counters.short_transfers;
            runs += 1;
        }
    }
    assert!(runs >= 32);
    assert!(rejected > 0, "submit rejection fault never fired");
    assert!(io_errors > 0, "I/O error fault never fired");
    assert!(shorts > 0, "short-transfer fault never fired");
}

#[test]
fn cancellation_retires_ops_on_both_protocols() {
    for protocol in PROTOCOLS {
        let config = SimConfig::seeded(3).with_protocol(protocol);
        let report = Simulator::run_scenario(config, |sim| {
            let ctx = sim.context();
            let (read_fd, write_fd) = sim.open_pipe(8);
            sim.spawn(async move {
                let token = with_io_state(|state| {
                    state.io_backend.submit(Op::ReadRent {
                        fd: read_fd,
                        buffer: Buffer::new_uninitialized(4),
                    })
                })
                .expect("submit read");
                let mut read = Box::pin(IoFuture::new(token));
                let waker = futures::task::noop_waker();
                let mut cx = Context::from_waker(&waker);
                if !matches!(read.as_mut().poll(&mut cx), Poll::Pending) {
                    ctx.fail("read_not_pending");
                }
                drop(read);
                if submit_op(Op::Nop).await.is_err() {
                    ctx.fail("nop_failed");
                }
                rust_miniss::timer::sleep(Duration::from_millis(2)).await;
                let _ = submit_op(Op::Close { fd: read_fd }).await;
                let _ = submit_op(Op::Close { fd: write_fd }).await;
            });
        });
        assert!(report.is_ok(), "{protocol:?}: {}", report.failure_detail());
        assert_eq!(report.counters.cancel_requests, 1, "{protocol:?}");
        match protocol {
            IoProtocol::Completion => assert_eq!(report.counters.cancel_completions, 1),
            IoProtocol::Readiness => assert_eq!(report.counters.cancel_completions, 0),
        }
    }
}

#[test]
fn dropping_an_unpolled_completed_future_still_retires_cleanly() {
    for protocol in PROTOCOLS {
        let config = SimConfig::seeded(11).with_protocol(protocol);
        let report = Simulator::run_scenario(config, |sim| {
            let (read_fd, write_fd) = sim.open_pipe(8);
            sim.spawn(async move {
                let token =
                    with_io_state(|state| state.io_backend.submit(Op::Nop)).expect("submit nop");
                let pending = Box::pin(IoFuture::new(token));
                // Never poll the future: the completion lands in the cpu slot
                // while this branch sleeps, then the drop must reclaim it.
                rust_miniss::timer::sleep(Duration::from_millis(2)).await;
                drop(pending);
                let _ = submit_op(Op::Close { fd: read_fd }).await;
                let _ = submit_op(Op::Close { fd: write_fd }).await;
            });
        });
        assert!(report.is_ok(), "{protocol:?}: {}", report.failure_detail());
        assert!(report.counters.completed_ok >= 1, "{protocol:?}");
        assert_eq!(
            report.counters.submitted, report.counters.terminal_delivered,
            "{protocol:?}"
        );
    }
}

#[test]
fn readiness_arm_completes_when_peer_writes_and_drop_retires() {
    for protocol in PROTOCOLS {
        let config = SimConfig::seeded(5).with_protocol(protocol);
        let report = Simulator::run_scenario(config, |sim| {
            let ctx = sim.context();
            let (read_fd, write_fd) = sim.open_pipe(8);
            let ctx_writer = ctx.clone();
            sim.spawn(async move {
                rust_miniss::timer::sleep(Duration::from_millis(2)).await;
                let data = Buffer::from_slice(b"x");
                match submit_op(Op::WriteRent { fd: write_fd, data }).await {
                    Ok(CompletionKind::WriteRent {
                        bytes_written: 1, ..
                    }) => {}
                    Ok(_) => ctx_writer.fail("write_completion"),
                    Err(_) => ctx_writer.fail("write_error"),
                }
                let _ = submit_op(Op::Close { fd: write_fd }).await;
            });
            sim.spawn(async move {
                let arm = with_io_state(|state| arm_readiness(state, read_fd, libc::POLLIN as u32))
                    .expect("arm readiness");
                match arm.await {
                    Ok(events) if events & (libc::POLLIN as u32) != 0 => {}
                    Ok(_) => ctx.fail("poll_events_missing_pollin"),
                    Err(_) => ctx.fail("arm_error"),
                }
                // A second, never-awaited arm is retired by Drop.
                let dangling =
                    with_io_state(|state| arm_readiness(state, read_fd, libc::POLLIN as u32))
                        .expect("arm readiness 2");
                drop(dangling);
                rust_miniss::timer::sleep(Duration::from_millis(2)).await;
                let _ = submit_op(Op::Close { fd: read_fd }).await;
            });
        });
        assert!(report.is_ok(), "{protocol:?}: {}", report.failure_detail());
        assert_eq!(report.counters.cancel_requests, 1, "{protocol:?}");
    }
}

#[test]
fn timers_and_kernel_timeouts_respect_virtual_deadlines() {
    for protocol in PROTOCOLS {
        let config = SimConfig::seeded(2).with_protocol(protocol);
        let report = Simulator::run_scenario(config, |sim| {
            let ctx = sim.context();
            sim.spawn(async move {
                let start = ctx.now_us();
                rust_miniss::timer::sleep(Duration::from_millis(5)).await;
                if ctx.now_us().saturating_sub(start) < 5_000 {
                    ctx.fail("sleep_woke_early");
                }

                let started = ctx.now_us();
                match submit_op(Op::KernelTimeout {
                    duration: Duration::from_millis(3),
                })
                .await
                {
                    Err(IoError::Io(err)) if err.raw_os_error() == Some(libc::ETIME) => {
                        if ctx.now_us().saturating_sub(started) < 3_000 {
                            ctx.fail("kernel_timeout_early");
                        }
                    }
                    Ok(_) => ctx.fail("kernel_timeout_ok"),
                    Err(_) => ctx.fail("kernel_timeout_wrong_error"),
                }

                // Cancel a long kernel timeout before it fires.
                let token = with_io_state(|state| {
                    state.io_backend.submit(Op::KernelTimeout {
                        duration: Duration::from_millis(50),
                    })
                })
                .expect("submit long timeout");
                let mut pending = Box::pin(IoFuture::new(token));
                let waker = futures::task::noop_waker();
                let mut cx = Context::from_waker(&waker);
                if !matches!(pending.as_mut().poll(&mut cx), Poll::Pending) {
                    ctx.fail("long_timeout_not_pending");
                }
                drop(pending);
                rust_miniss::timer::sleep(Duration::from_millis(2)).await;
            });
        });
        assert!(report.is_ok(), "{protocol:?}: {}", report.failure_detail());
        assert_eq!(
            report.counters.kernel_timeouts_delivered, 1,
            "{protocol:?}: only the uncancelled timeout may deliver ETIME"
        );
        assert!(report.virtual_time_us >= 10_000, "{protocol:?}");
        assert_eq!(report.counters.cancel_requests, 1, "{protocol:?}");
    }
}

#[test]
fn stuck_workload_is_reported_not_hung() {
    let report = Simulator::run_scenario(SimConfig::seeded(0).with_max_steps(1_000), |sim| {
        sim.spawn(async {
            futures::future::pending::<()>().await;
        });
    });
    assert_eq!(report.failure, Some(SimFailure::Stuck));
    assert_eq!(report.snapshot.task_arena_len, 1);
    assert!(
        report.steps < 5,
        "stuck must be detected at the first idle boundary"
    );
}

#[test]
fn residue_is_reported_when_a_task_leaves_a_timer() {
    let report = Simulator::run_scenario(SimConfig::seeded(0).with_max_steps(1_000), |sim| {
        sim.spawn(async {
            let mut sleep = Box::pin(SleepFuture::new(Duration::from_millis(50)));
            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);
            let _ = sleep.as_mut().poll(&mut cx);
            std::mem::forget(sleep);
        });
    });
    assert_eq!(report.failure, Some(SimFailure::Residue));
    assert_eq!(report.snapshot.timer_count, 1);
    assert_eq!(report.snapshot.task_arena_len, 0);
}

fn shrinkable_oracle(sim: &mut Simulator) {
    let ctx = sim.context();
    sim.spawn(async move {
        let draws = ctx.random_below(6) as usize;
        let mut hit = false;
        for _ in 0..draws {
            if ctx.next_decision() == u64::MAX {
                hit = true;
            }
        }
        if hit {
            ctx.fail("sentinel_hit");
        }
    });
}

#[test]
fn shrink_reduces_a_failing_decision_journal() {
    let config = SimConfig::seeded(0);
    // First draw = 5 -> five loop draws; u64::MAX is the third loop draw.
    let journal = [5u64, 1, 2, u64::MAX, 4, 5, 6];
    let initial = Simulator::replay_scenario(config, &journal, shrinkable_oracle);
    assert_eq!(
        initial.failure,
        Some(SimFailure::Oracle("sentinel_hit")),
        "{}",
        initial.failure_detail()
    );
    assert_eq!(initial.decisions, &journal[..6]);

    let shrunk = Simulator::shrink(config, shrinkable_oracle, &initial);
    assert_eq!(shrunk.failure, initial.failure);
    assert!(
        shrunk.decisions.len() < initial.decisions.len(),
        "shrink did not reduce the journal: {} -> {}",
        initial.decisions.len(),
        shrunk.decisions.len()
    );

    let replay = Simulator::replay_scenario(config, &shrunk.decisions, shrinkable_oracle);
    assert_eq!(replay.failure, shrunk.failure);
    assert_eq!(replay.trace_digest, shrunk.trace_digest);
}

#[test]
fn injected_faults_appear_in_counters() {
    // Submit rejection at 100%: no token, no completion, error ENOMEM.
    let faults = SimFaults {
        reject_submit_pct: 100,
        ..SimFaults::default()
    };
    let report = Simulator::run_scenario(SimConfig::seeded(0).with_faults(faults), |sim| {
        let ctx = sim.context();
        sim.spawn(async move {
            match submit_op(Op::Nop).await {
                Err(IoError::Io(err)) if err.raw_os_error() == Some(libc::ENOMEM) => {}
                _ => ctx.fail("expected_explicit_enomem"),
            }
        });
    });
    assert!(report.is_ok(), "{}", report.failure_detail());
    assert_eq!(report.counters.submitted, 0);
    assert_eq!(report.counters.rejected_submits, 1);
    assert_eq!(report.counters.terminal_delivered, 0);

    // I/O error at 100%: a satisfiable write completes with EIO and retires
    // cleanly (errors are injected when a transfer executes).
    let faults = SimFaults {
        io_error_pct: 100,
        ..SimFaults::default()
    };
    let report = Simulator::run_scenario(SimConfig::seeded(0).with_faults(faults), |sim| {
        let ctx = sim.context();
        let (read_fd, write_fd) = sim.open_pipe(8);
        sim.spawn(async move {
            let data = Buffer::from_slice(b"data");
            match submit_op(Op::WriteRent { fd: write_fd, data }).await {
                Err(IoError::Io(err)) if err.raw_os_error() == Some(libc::EIO) => {}
                _ => ctx.fail("expected_explicit_eio"),
            }
            let _ = submit_op(Op::Close { fd: read_fd }).await;
            let _ = submit_op(Op::Close { fd: write_fd }).await;
        });
    });
    assert!(report.is_ok(), "{}", report.failure_detail());
    assert_eq!(report.counters.injected_io_errors, 1);
    assert_eq!(report.counters.completed_err, 1);
}

#[test]
fn production_async_file_roundtrips_on_simulated_disk() {
    use rust_miniss::fs::{AsyncFile, OPEN_CREATE, OPEN_READ_ONLY, OPEN_READ_WRITE, OPEN_TRUNCATE};
    let report = Simulator::run_scenario(SimConfig::seeded(1), |sim| {
        let ctx = sim.context();
        sim.spawn(async move {
            let file = match AsyncFile::open_at(
                "/data.txt",
                OPEN_READ_WRITE | OPEN_CREATE | OPEN_TRUNCATE,
            )
            .await
            {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("open_failed");
                    return;
                }
            };
            match file.write_at(0, b"hello world").await {
                Ok(11) => {}
                Ok(_) => {
                    ctx.fail("short_write");
                    return;
                }
                Err(_) => {
                    ctx.fail("write_error");
                    return;
                }
            }
            let (n, buf) = match file.read_at(0, 32).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_error");
                    return;
                }
            };
            if n != 11 || &buf[..n] != b"hello world" {
                ctx.fail("bytes_mismatch");
                return;
            }
            let meta = match file.metadata().await {
                Ok(meta) => meta,
                Err(_) => {
                    ctx.fail("metadata_error");
                    return;
                }
            };
            if meta.size() != 11 || !meta.is_file() || meta.inode() == 0 {
                ctx.fail("metadata_fields");
                return;
            }
            drop(file);
            let reopened = match AsyncFile::open_at("/data.txt", OPEN_READ_ONLY).await {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("reopen_error");
                    return;
                }
            };
            let (n, buf) = match reopened.read_at(0, 32).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("reopen_read_error");
                    return;
                }
            };
            if n != 11 || &buf[..n] != b"hello world" {
                ctx.fail("persisted_bytes_mismatch");
            }
        });
    });
    assert!(
        report.is_ok(),
        "{} (digest {:#x})",
        report.failure_detail(),
        report.trace_digest
    );
    assert!(report.snapshot.is_zero());
}

fn is_transient_fs_error(err: &std::io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ENOMEM) | Some(libc::EIO))
}

#[test]
fn simulated_file_extended_ops_round_trip() {
    use rust_miniss::fs::{
        AsyncFile, OPEN_CREATE, OPEN_READ_WRITE, OPEN_TRUNCATE, POSIX_FADV_SEQUENTIAL,
        POSIX_FADV_WILLNEED, STATX_SIZE, SYNC_FILE_RANGE_WAIT_AFTER, SYNC_FILE_RANGE_WRITE,
    };
    let report = Simulator::run_scenario(SimConfig::seeded(4), |sim| {
        let ctx = sim.context();
        sim.spawn(async move {
            let file =
                match AsyncFile::open_at("/ext.bin", OPEN_READ_WRITE | OPEN_CREATE | OPEN_TRUNCATE)
                    .await
                {
                    Ok(file) => file,
                    Err(_) => {
                        ctx.fail("open_failed");
                        return;
                    }
                };
            if !matches!(file.write_at(0, b"0123456789").await, Ok(10)) {
                ctx.fail("seed_write");
                return;
            }
            if file.allocate(10, 6).await.is_err() {
                ctx.fail("allocate_failed");
                return;
            }
            let (n, buf) = match file.read_at(0, 32).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_after_allocate");
                    return;
                }
            };
            if n != 16 || &buf[..10] != b"0123456789" || !buf[10..16].iter().all(|byte| *byte == 0)
            {
                ctx.fail("allocate_bytes");
                return;
            }
            match file.allocate(0, 0).await {
                Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {}
                _ => {
                    ctx.fail("zero_length_allocate");
                    return;
                }
            }
            if file.punch_hole(2, 3).await.is_err() {
                ctx.fail("punch_hole_failed");
                return;
            }
            let (n, buf) = match file.read_at(0, 32).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_after_punch");
                    return;
                }
            };
            if n != 16
                || &buf[..2] != b"01"
                || !buf[2..5].iter().all(|byte| *byte == 0)
                || &buf[5..10] != b"56789"
            {
                ctx.fail("punch_bytes");
                return;
            }
            // Re-seed before the truncate checks: the punched range was zeroed.
            if !matches!(file.write_at(0, b"0123456789").await, Ok(10)) {
                ctx.fail("reseed_for_truncate");
                return;
            }
            if file.set_len(4).await.is_err() {
                ctx.fail("truncate_short");
                return;
            }
            let (n, buf) = match file.read_at(0, 32).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_after_truncate");
                    return;
                }
            };
            if n != 4 || &buf[..4] != b"0123" {
                ctx.fail("truncate_bytes");
                return;
            }
            if file.set_len(8).await.is_err() {
                ctx.fail("extend_len");
                return;
            }
            let (n, buf) = match file.read_at(0, 32).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_after_extend");
                    return;
                }
            };
            if n != 8 || &buf[..4] != b"0123" || !buf[4..8].iter().all(|byte| *byte == 0) {
                ctx.fail("extend_bytes");
                return;
            }
            if file.set_len(10).await.is_err()
                || !matches!(file.write_at(0, b"0123456789").await, Ok(10))
            {
                ctx.fail("reseed_failed");
                return;
            }
            let written = match file
                .write_vectored_at(
                    3,
                    vec![
                        Buffer::from_slice(b"AB"),
                        Buffer::from_slice(b""),
                        Buffer::from_slice(b"CDE"),
                    ],
                )
                .await
            {
                Ok(written) => written,
                Err(_) => {
                    ctx.fail("vectored_failed");
                    return;
                }
            };
            if written != 5 {
                ctx.fail("vectored_count");
                return;
            }
            let (n, buf) = match file.read_at(0, 32).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_after_vectored");
                    return;
                }
            };
            if n != 10 || &buf[..10] != b"012ABCDE89" {
                ctx.fail("vectored_bytes");
                return;
            }
            if file.sync_all().await.is_err() || file.sync_data().await.is_err() {
                ctx.fail("sync_failed");
                return;
            }
            if file.advise(0, 0, POSIX_FADV_WILLNEED).await.is_err()
                || file.advise(2, 3, POSIX_FADV_SEQUENTIAL).await.is_err()
            {
                ctx.fail("advise_failed");
                return;
            }
            match file.advise(0, 0, 999).await {
                Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {}
                _ => {
                    ctx.fail("advise_invalid");
                    return;
                }
            }
            if file
                .sync_file_range(0, 19, SYNC_FILE_RANGE_WRITE | SYNC_FILE_RANGE_WAIT_AFTER)
                .await
                .is_err()
            {
                ctx.fail("sync_file_range");
                return;
            }
            let meta = match file.metadata().await {
                Ok(meta) => meta,
                Err(_) => {
                    ctx.fail("metadata_failed");
                    return;
                }
            };
            if meta.size() != 10
                || !meta.is_file()
                || meta.mode() & 0o170000 != 0o100000
                || meta.mask() & STATX_SIZE == 0
                || meta.inode() == 0
            {
                ctx.fail("metadata_fields");
                return;
            }
            if file.set_xattr("user.test", b"hello", 0).await.is_err() {
                ctx.fail("set_xattr");
                return;
            }
            match file.get_xattr("user.test", 64).await {
                Ok(value) if value == b"hello" => {}
                _ => {
                    ctx.fail("get_xattr");
                    return;
                }
            }
            match file.get_xattr("user.test", 0).await {
                Ok(value) if value.len() == 5 => {}
                _ => {
                    ctx.fail("xattr_probe");
                    return;
                }
            }
            match file.get_xattr("user.missing", 8).await {
                Err(err) if err.raw_os_error() == Some(libc::ENODATA) => {}
                _ => {
                    ctx.fail("xattr_missing");
                    return;
                }
            }
            match file.list_xattr(0).await {
                Ok(value) if value.len() == 10 => {}
                _ => {
                    ctx.fail("list_xattr_probe");
                    return;
                }
            }
            match file.list_xattr(64).await {
                Ok(value) if value == b"user.test\0" => {}
                _ => {
                    ctx.fail("list_xattr");
                    return;
                }
            }
            if file.remove_xattr("user.test").await.is_err() {
                ctx.fail("remove_xattr");
                return;
            }
            match file.get_xattr("user.test", 8).await {
                Err(err) if err.raw_os_error() == Some(libc::ENODATA) => {}
                _ => {
                    ctx.fail("xattr_after_remove");
                    return;
                }
            }
            let path = std::path::Path::new("/ext.bin");
            if rust_miniss::fs::set_xattr_at(path, "user.path", b"v", 0)
                .await
                .is_err()
            {
                ctx.fail("set_xattr_at");
                return;
            }
            match rust_miniss::fs::get_xattr_at(path, "user.path", 8).await {
                Ok(value) if value == b"v" => {}
                _ => {
                    ctx.fail("get_xattr_at");
                    return;
                }
            }
            let duplicate = match file.install_fd(true).await {
                Ok(fd) => fd,
                Err(_) => {
                    ctx.fail("install_fd");
                    return;
                }
            };
            let duplicate_file = match AsyncFile::from_std(std::fs::File::from(duplicate)) {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("install_wrap");
                    return;
                }
            };
            let (n, buf) = match duplicate_file.read_at(0, 16).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("install_read");
                    return;
                }
            };
            if n != 10 || &buf[..10] != b"012ABCDE89" {
                ctx.fail("install_bytes");
            }
        });
    });
    assert!(
        report.is_ok(),
        "{} (digest {:#x})",
        report.failure_detail(),
        report.trace_digest
    );
    assert!(report.snapshot.is_zero());
}

#[test]
fn simulated_filesystem_namespace_ops_match_name_model() {
    use rust_miniss::fs::{
        AsyncFile, OpenHow, OPEN_CREATE, OPEN_READ_ONLY, OPEN_READ_WRITE, RESOLVE_NO_SYMLINKS,
    };
    let report = Simulator::run_scenario(SimConfig::seeded(6), |sim| {
        let ctx = sim.context();
        sim.spawn(async move {
            let dir = std::path::Path::new("/dir");
            if rust_miniss::fs::create_dir_at(dir, 0o755).await.is_err() {
                ctx.fail("mkdir");
                return;
            }
            match rust_miniss::fs::create_dir_at(dir, 0o755).await {
                Err(err) if err.raw_os_error() == Some(libc::EEXIST) => {}
                _ => {
                    ctx.fail("mkdir_duplicate");
                    return;
                }
            }
            if rust_miniss::fs::create_dir_at(std::path::Path::new("/dir/sub"), 0o755)
                .await
                .is_err()
            {
                ctx.fail("mkdir_sub");
                return;
            }
            let file = match AsyncFile::open_at("/dir/sub/a", OPEN_READ_WRITE | OPEN_CREATE).await {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("open_a");
                    return;
                }
            };
            if !matches!(file.write_at(0, b"shared").await, Ok(6)) {
                ctx.fail("write_a");
                return;
            }
            if rust_miniss::fs::hard_link_at(&dir.join("sub/a"), &dir.join("b"))
                .await
                .is_err()
            {
                ctx.fail("hard_link");
                return;
            }
            let hard = match AsyncFile::open_at("/dir/b", OPEN_READ_WRITE).await {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("open_hard_link");
                    return;
                }
            };
            if !matches!(hard.write_at(0, b"CHANGED").await, Ok(7)) {
                ctx.fail("write_hard_link");
                return;
            }
            let (n, buf) = match file.read_at(0, 16).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_through_original");
                    return;
                }
            };
            if n != 7 || &buf[..7] != b"CHANGED" {
                ctx.fail("hard_link_shares_inode");
                return;
            }
            if rust_miniss::fs::sym_link_at(
                std::path::Path::new("b"),
                std::path::Path::new("/dir/link"),
            )
            .await
            .is_err()
            {
                ctx.fail("symlink");
                return;
            }
            let follow = OpenHow {
                flags: OPEN_READ_ONLY as u64,
                mode: 0,
                resolve: 0,
            };
            let linked = match AsyncFile::open_at2("/dir/link", follow).await {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("open_at2_follow");
                    return;
                }
            };
            let (n, buf) = match linked.read_at(0, 16).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_symlink");
                    return;
                }
            };
            if n != 7 || &buf[..7] != b"CHANGED" {
                ctx.fail("symlink_bytes");
                return;
            }
            let no_symlinks = OpenHow {
                flags: OPEN_READ_ONLY as u64,
                mode: 0,
                resolve: RESOLVE_NO_SYMLINKS,
            };
            match AsyncFile::open_at2("/dir/link", no_symlinks).await {
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {}
                _ => {
                    ctx.fail("resolve_no_symlinks");
                    return;
                }
            }
            if rust_miniss::fs::rename_at(&dir.join("sub/a"), &dir.join("moved"))
                .await
                .is_err()
            {
                ctx.fail("rename");
                return;
            }
            match AsyncFile::open_at("/dir/sub/a", OPEN_READ_ONLY).await {
                Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {}
                _ => {
                    ctx.fail("renamed_old_name");
                    return;
                }
            }
            let moved = match AsyncFile::open_at("/dir/moved", OPEN_READ_ONLY).await {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("open_moved");
                    return;
                }
            };
            let (n, buf) = match moved.read_at(0, 16).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_moved");
                    return;
                }
            };
            if n != 7 || &buf[..7] != b"CHANGED" {
                ctx.fail("moved_bytes");
                return;
            }
            match rust_miniss::fs::remove_file_at(std::path::Path::new("/dir/sub")).await {
                Err(err) if err.raw_os_error() == Some(libc::EISDIR) => {}
                _ => {
                    ctx.fail("remove_dir_as_file");
                    return;
                }
            }
            match rust_miniss::fs::remove_dir_at(dir).await {
                Err(err) if err.raw_os_error() == Some(libc::ENOTEMPTY) => {}
                _ => {
                    ctx.fail("remove_nonempty_dir");
                    return;
                }
            }
            if rust_miniss::fs::remove_file_at(std::path::Path::new("/dir/link"))
                .await
                .is_err()
            {
                ctx.fail("remove_symlink");
                return;
            }
            // The symlink target `/dir/b` survives the link's removal.
            let b = match AsyncFile::open_at("/dir/b", OPEN_READ_ONLY).await {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("target_survives_symlink_unlink");
                    return;
                }
            };
            let (n, buf) = match b.read_at(0, 16).await {
                Ok(value) => value,
                Err(_) => {
                    ctx.fail("read_b");
                    return;
                }
            };
            if n != 7 || &buf[..7] != b"CHANGED" {
                ctx.fail("b_bytes");
            }
            if rust_miniss::fs::remove_file_at(std::path::Path::new("/dir/b"))
                .await
                .is_err()
                || rust_miniss::fs::remove_file_at(std::path::Path::new("/dir/moved"))
                    .await
                    .is_err()
                || rust_miniss::fs::remove_dir_at(std::path::Path::new("/dir/sub"))
                    .await
                    .is_err()
                || rust_miniss::fs::remove_dir_at(dir).await.is_err()
            {
                ctx.fail("cleanup_names");
                return;
            }
            match AsyncFile::open_at("/dir", OPEN_READ_ONLY).await {
                Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {}
                _ => ctx.fail("dir_still_exists"),
            }
        });
    });
    assert!(
        report.is_ok(),
        "{} (digest {:#x})",
        report.failure_detail(),
        report.trace_digest
    );
    assert!(report.snapshot.is_zero());
}

#[test]
fn simulated_async_file_pipe_round_trips() {
    use rust_miniss::fs::AsyncFile;
    let faults = SimFaults {
        latency_us: (1, 50),
        max_io_chunk: 7,
        short_io_pct: 30,
        ..SimFaults::default()
    };
    let report = Simulator::run_scenario(SimConfig::seeded(9).with_faults(faults), |sim| {
        let ctx = sim.context();
        sim.spawn(async move {
            let (reader, writer) = match AsyncFile::pipe().await {
                Ok(pair) => pair,
                Err(_) => {
                    ctx.fail("pipe_failed");
                    return;
                }
            };
            let payload: Vec<u8> = (0..40u8)
                .map(|i| i.wrapping_mul(7).wrapping_add(3))
                .collect();
            let mut written = 0usize;
            while written < payload.len() {
                let data = Buffer::from_slice(&payload[written..]);
                match writer.write_rent_at(0, data).await {
                    Ok((n, returned)) if n > 0 => {
                        if returned.len() != payload.len() - written {
                            ctx.fail("write_buffer_length");
                            return;
                        }
                        written += n;
                    }
                    Ok(_) => {
                        ctx.fail("write_zero");
                        return;
                    }
                    Err(_) => {
                        ctx.fail("write_error");
                        return;
                    }
                }
            }
            let mut received = Vec::new();
            while received.len() < payload.len() {
                let buffer = Buffer::new_uninitialized(16);
                match reader.read_rent_at(0, buffer).await {
                    Ok((n, returned)) => {
                        if n == 0 {
                            ctx.fail("early_eof");
                            return;
                        }
                        received.extend_from_slice(&returned[..n]);
                    }
                    Err(_) => {
                        ctx.fail("read_error");
                        return;
                    }
                }
            }
            if received != payload {
                ctx.fail("pipe_bytes");
            }
        });
    });
    assert!(
        report.is_ok(),
        "{} (digest {:#x})",
        report.failure_detail(),
        report.trace_digest
    );
    assert_eq!(report.counters.bytes_written, 40);
    assert_eq!(report.counters.bytes_read, 40);
    assert!(report.counters.short_transfers > 0);
    assert!(report.snapshot.is_zero());
}

#[test]
fn simulated_filesystem_under_faults_preserves_bytes_and_balances_leases() {
    use rust_miniss::fs::{AsyncFile, OPEN_CREATE, OPEN_READ_WRITE, OPEN_TRUNCATE};
    let faults = SimFaults {
        latency_us: (1, 120),
        max_io_chunk: 9,
        reject_submit_pct: 5,
        io_error_pct: 8,
        short_io_pct: 40,
        shuffle_ready: true,
    };
    let mut injected_errors = 0u64;
    let mut short_transfers = 0u64;
    let mut rejected = 0u64;
    for seed in 0..6u64 {
        for protocol in PROTOCOLS {
            let config = SimConfig::seeded(seed)
                .with_faults(faults)
                .with_protocol(protocol);
            let report = Simulator::run_scenario(config, |sim| {
                let ctx = sim.context();
                sim.spawn(async move {
                    let payload: Vec<u8> = (0..48u8)
                        .map(|i| i.wrapping_mul(11).wrapping_add(seed as u8))
                        .collect();
                    let mut attempts = 0u32;
                    let file = loop {
                        attempts += 1;
                        match AsyncFile::open_at(
                            "/fault.bin",
                            OPEN_READ_WRITE | OPEN_CREATE | OPEN_TRUNCATE,
                        )
                        .await
                        {
                            Ok(file) => break file,
                            Err(err) if is_transient_fs_error(&err) && attempts < 128 => continue,
                            Err(_) => {
                                ctx.fail("open_failed");
                                return;
                            }
                        }
                    };
                    let mut written = 0usize;
                    let mut attempts = 0u32;
                    while written < payload.len() {
                        let data = Buffer::from_slice(&payload[written..]);
                        match file.write_rent_at(written as u64, data).await {
                            Ok((n, _)) => {
                                if n == 0 {
                                    ctx.fail("write_zero");
                                    return;
                                }
                                written += n;
                                attempts = 0;
                            }
                            Err(err) if is_transient_fs_error(&err) && attempts < 512 => {
                                attempts += 1;
                            }
                            Err(_) => {
                                ctx.fail("write_failed");
                                return;
                            }
                        }
                    }
                    let mut received = vec![0u8; payload.len()];
                    let mut offset = 0usize;
                    let mut attempts = 0u32;
                    while offset < payload.len() {
                        let buffer = Buffer::new_uninitialized(payload.len() - offset);
                        match file.read_rent_at(offset as u64, buffer).await {
                            Ok((n, data)) => {
                                if n == 0 {
                                    ctx.fail("early_eof");
                                    return;
                                }
                                if data[..n] != payload[offset..offset + n] {
                                    ctx.fail("read_mismatch");
                                    return;
                                }
                                received[offset..offset + n].copy_from_slice(&data[..n]);
                                offset += n;
                                attempts = 0;
                            }
                            Err(err) if is_transient_fs_error(&err) && attempts < 512 => {
                                attempts += 1;
                            }
                            Err(_) => {
                                ctx.fail("read_failed");
                                return;
                            }
                        }
                    }
                    if received != payload {
                        ctx.fail("final_bytes");
                        return;
                    }
                    let mut attempts = 0u32;
                    loop {
                        attempts += 1;
                        match file.metadata().await {
                            Ok(meta) => {
                                if meta.size() != payload.len() as u64 {
                                    ctx.fail("metadata_size");
                                }
                                break;
                            }
                            Err(err) if is_transient_fs_error(&err) && attempts < 128 => continue,
                            Err(_) => {
                                ctx.fail("metadata_failed");
                                break;
                            }
                        }
                    }
                });
            });
            assert!(
                report.is_ok(),
                "seed={seed} protocol={protocol:?}: {} (digest {:#x})",
                report.failure_detail(),
                report.trace_digest
            );
            assert!(report.snapshot.is_zero());
            injected_errors += report.counters.injected_io_errors;
            short_transfers += report.counters.short_transfers;
            rejected += report.counters.rejected_submits;
            if cfg!(debug_assertions) {
                let resources = &report.snapshot.resources;
                assert!(
                    resources.descriptor_leases_acquired > 0,
                    "AsyncFile ops must submit descriptor leases"
                );
                assert_eq!(
                    resources.descriptor_leases_acquired,
                    resources.descriptor_leases_released
                );
                assert_eq!(resources.descriptor_leases_held, 0);
            }
        }
    }
    assert!(
        injected_errors > 0 || rejected > 0,
        "faults never fired ({injected_errors} errors, {rejected} rejections)"
    );
    assert!(short_transfers > 0);
}

#[test]
fn simulated_filesystem_run_is_seed_deterministic_and_replayable() {
    use rust_miniss::fs::{AsyncFile, OPEN_CREATE, OPEN_READ_WRITE, OPEN_TRUNCATE};

    fn workload(sim: &mut Simulator) {
        let ctx = sim.context();
        sim.spawn(async move {
            let file = match AsyncFile::open_at(
                "/deterministic.bin",
                OPEN_READ_WRITE | OPEN_CREATE | OPEN_TRUNCATE,
            )
            .await
            {
                Ok(file) => file,
                Err(_) => {
                    ctx.fail("open");
                    return;
                }
            };
            let chunks = ctx.random_below(4) + 2;
            let mut expected = Vec::new();
            for index in 0..chunks {
                let len = (ctx.random_below(10) + 1) as usize;
                let byte = ctx.random_below(251) as u8;
                let payload = vec![byte.wrapping_add(index as u8); len];
                let mut written = 0usize;
                while written < payload.len() {
                    match file
                        .write_at(expected.len() as u64 + written as u64, &payload[written..])
                        .await
                    {
                        Ok(n) if n > 0 => written += n,
                        Ok(_) => {
                            ctx.fail("write_zero");
                            return;
                        }
                        Err(_) => {
                            ctx.fail("write");
                            return;
                        }
                    }
                }
                expected.extend_from_slice(&payload);
            }
            let mut received = Vec::new();
            while received.len() < expected.len() {
                let (n, buf) = match file
                    .read_at(received.len() as u64, expected.len() - received.len())
                    .await
                {
                    Ok(value) => value,
                    Err(_) => {
                        ctx.fail("read");
                        return;
                    }
                };
                if n == 0 {
                    ctx.fail("read_eof");
                    return;
                }
                received.extend_from_slice(&buf[..n]);
            }
            if received != expected {
                ctx.fail("read_bytes");
            }
        });
    }

    let faults = SimFaults {
        latency_us: (1, 60),
        max_io_chunk: 5,
        short_io_pct: 25,
        ..SimFaults::default()
    };
    let config = SimConfig::seeded(11).with_faults(faults);
    let first = Simulator::run_scenario(config, workload);
    assert!(first.is_ok(), "{}", first.failure_detail());
    let second = Simulator::run_scenario(config, workload);
    assert_eq!(first.trace_digest, second.trace_digest);
    assert_eq!(first.decisions, second.decisions);
    assert_eq!(first.counters, second.counters);
    let replay = Simulator::replay_scenario(config, &first.decisions, workload);
    assert_eq!(replay.trace_digest, first.trace_digest);
    assert_eq!(replay.decisions, first.decisions);
    let other = Simulator::run_scenario(SimConfig::seeded(12).with_faults(faults), workload);
    assert_ne!(first.trace_digest, other.trace_digest);
}

#[test]
fn task_panic_is_reported_as_failure() {
    let report = Simulator::run_scenario(SimConfig::seeded(0).with_max_steps(100), |sim| {
        sim.spawn(async {
            panic!("simulated task panic");
        });
    });
    assert_eq!(report.failure, Some(SimFailure::TaskPanic));
    assert!(report.steps >= 1);
}
