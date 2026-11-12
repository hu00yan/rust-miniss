#![allow(dead_code)]
#![allow(clippy::duplicate_mod)]

#[path = "common/quiescent.rs"]
pub mod quiescent;

#[path = "common/probe.rs"]
pub mod probe;

#[path = "runtime_regressions.rs"]
mod runtime_regressions;

#[path = "vectored_io.rs"]
mod vectored_io;

#[path = "test_fast_poll.rs"]
mod test_fast_poll;

#[path = "zero_copy.rs"]
mod zero_copy;

#[path = "async_file_tests.rs"]
mod async_file_tests;

#[path = "fallback_buffer_init.rs"]
mod fallback_buffer_init;

#[path = "uring_feature_knobs.rs"]
mod uring_feature_knobs;

#[path = "lease_adversarial.rs"]
mod lease_adversarial;

#[path = "readiness_guard_abandon.rs"]
mod readiness_guard_abandon;

#[path = "readiness_guard_cross_thread.rs"]
mod readiness_guard_cross_thread;
