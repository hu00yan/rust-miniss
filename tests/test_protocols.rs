#![allow(dead_code)]
#![allow(clippy::duplicate_mod)]

#[path = "common/quiescent.rs"]
pub mod quiescent;

#[path = "common/probe.rs"]
pub mod probe;

#[path = "tonic_grpc.rs"]
mod tonic_grpc;

#[path = "tonic_grpc_client.rs"]
mod tonic_grpc_client;

#[path = "tonic_tower_compat.rs"]
mod tonic_tower_compat;

#[path = "tokio_compat_ux_test.rs"]
mod tokio_compat_ux_test;

#[path = "tokio_io_native.rs"]
mod tokio_io_native;

#[path = "grpc_soundness_probe.rs"]
mod grpc_soundness_probe;

#[path = "grpc_engine_matrix.rs"]
mod grpc_engine_matrix;

#[path = "quic_tests.rs"]
mod quic_tests;

#[path = "quic_sim_canary.rs"]
mod quic_sim_canary;

#[path = "quinn_h3.rs"]
mod quinn_h3;

#[path = "quic_lifecycle_props.rs"]
mod quic_lifecycle_props;

#[path = "quic_acceptor_props.rs"]
mod quic_acceptor_props;

#[path = "quic_shutdown_props.rs"]
mod quic_shutdown_props;
