#![allow(dead_code)]
#![allow(clippy::duplicate_mod)]

#[path = "common/quiescent.rs"]
pub mod quiescent;

#[path = "common/probe.rs"]
pub mod probe;

#[path = "chaos_harness_tcp.rs"]
mod chaos_harness_tcp;

#[path = "chaos_harness_http.rs"]
mod chaos_harness_http;

#[path = "chaos_harness_grpc.rs"]
mod chaos_harness_grpc;

#[path = "stress_test.rs"]
mod stress_test;
