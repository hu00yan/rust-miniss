#![allow(dead_code)]
#![allow(clippy::duplicate_mod)]

#[path = "common/quiescent.rs"]
pub mod quiescent;

#[path = "common/probe.rs"]
pub mod probe;

#[path = "net_udp.rs"]
mod net_udp;

#[path = "net_fault_injection.rs"]
mod net_fault_injection;

#[path = "tls_tests.rs"]
mod tls_tests;

#[path = "compat_futures_io.rs"]
mod compat_futures_io;

#[path = "integration_http.rs"]
mod integration_http;
