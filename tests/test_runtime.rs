#![allow(dead_code)]
#![allow(clippy::duplicate_mod)]

#[path = "common/quiescent.rs"]
pub mod quiescent;

#[path = "common/probe.rs"]
pub mod probe;

#[path = "multicore_tests.rs"]
mod multicore_tests;

#[path = "shutdown_quiescence.rs"]
mod shutdown_quiescence;

#[path = "spawn_delivery_probe.rs"]
mod spawn_delivery_probe;

#[path = "timer_residual_probe.rs"]
mod timer_residual_probe;

#[path = "chaos_shard_freeze.rs"]
mod chaos_shard_freeze;

#[path = "metrics_aggregation.rs"]
mod metrics_aggregation;

#[path = "integration_signal.rs"]
mod integration_signal;

#[path = "signal_shutdown.rs"]
mod signal_shutdown;
