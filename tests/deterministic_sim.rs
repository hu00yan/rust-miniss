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
