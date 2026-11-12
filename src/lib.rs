//! rust-miniss: A minimal async runtime inspired by Seastar
//!
//! This crate provides a high-performance async runtime with:
//! - Thread-per-core architecture (one thread per CPU core)
//! - Lock-free cross-CPU communication
//! - Automatic IO backend selection (io_uring/kqueue/epoll)
//! - Cooperative signal handling for graceful shutdown
//!
//! # Quick Start
//!
//! ```rust,no_run
//! use rust_miniss::MultiCoreRuntime;
//!
//! let runtime = MultiCoreRuntime::new(Some(4)).unwrap();
//!
//! // Start a task on core 0: ship a factory to the owning shard
//! runtime.start_on(0, || async {
//!     println!("Running on a core thread");
//! }).unwrap();
//!
//! // Block on a future on the current thread
//! let result = runtime.block_on(async { 42 });
//! assert_eq!(result, 42);
//!
//! // Graceful shutdown
//! runtime.shutdown().unwrap();
//! ```
//!
//! # Signal Handling
//!
//! ```rust,no_run
//! use rust_miniss::MultiCoreRuntime;
//!
//! let runtime = MultiCoreRuntime::new(Some(4)).unwrap();
//! runtime.install_signal_handler();
//!
//! // Runtime will shut down gracefully on SIGINT/SIGTERM
//! runtime.block_on(async {
//!     // Your application logic here
//! });
//! ```

#![deny(warnings)]

pub mod buffer;
pub mod cancellation;
pub mod compat;
pub mod config;
pub mod cpu;
pub mod executor;
pub mod fs;
pub mod grpc;
pub mod http;
pub mod hyper_rt;
pub mod io;
pub mod lease;
pub mod metrics;
pub mod multicore;
pub mod net;
pub mod quic;
pub mod signal;
pub mod sync;
pub mod task;
pub mod timer;
#[cfg(feature = "tls")]
pub mod tls;
pub mod waker;

pub use buffer::{Buffer, RentBuffer};
pub use executor::{Executor, Runtime};
pub use fs::AsyncFile;
pub use http::{
    EchoHandler, HttpConnection, HttpHandler, Method, Request, Response, StaticHandler, StatusCode,
};
pub use hyper_rt::{MinissHyperExecutor, MinissHyperTimer, MinissLocalHyperExecutor};
pub use io::{
    CompletionKind, DefaultEventLoopDriver, EventLoopDriver, IoContext, IoError, IoProvider,
    IoToken, NoopIoProvider, Op, ResourceBalanceSnapshot, SimulatedLoopDriver,
};
pub use lease::{
    DescriptorClosed, DescriptorInFlight, DescriptorLease, DescriptorOpen, DescriptorQuarantined,
    DescriptorState, Quarantined, RentLease, RentState, Returned, Submitted, Unsubmitted,
};
pub use metrics::{MetricsError, MetricsView};
pub use multicore::{
    join_global, shutdown_global_with_timeout, CoreMetricsSnapshot, MultiCoreRuntime,
    RuntimeMetrics, ShutdownOutcome, ShutdownPhase, Worker,
};
pub use net::{AsyncTcpListener, AsyncTcpStream, AsyncUdpSocket};
pub use quic::MinissQuicRuntime;
pub use task::{Task, TaskError, TaskResult};
pub use timer::{sleep, timeout, Entry, Interval, TimeoutError, TimerId, TimerWheel};

pub use futures::io::{AsyncRead, AsyncWrite};

pub use compat::{Compat, FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt};

/// Error types for the runtime
pub mod error {
    use thiserror::Error;

    #[derive(Error, Debug)]
    pub enum RuntimeError {
        #[error("Runtime not initialized")]
        NotInitialized,

        #[error("Task execution failed: {0}")]
        TaskFailed(String),

        #[error("IO operation failed: {0}")]
        IoFailed(#[from] std::io::Error),
    }

    pub type Result<T> = std::result::Result<T, RuntimeError>;
}

/// Convenience function to create a runtime and run a future
pub fn block_on<F>(future: F) -> F::Output
where
    F: std::future::Future,
{
    let runtime = MultiCoreRuntime::new(Some(1)).expect("Failed to create runtime"); // arch-audit: allow control-plane convenience wrapper
    runtime.block_on(future) // arch-audit: allow control-plane convenience wrapper
}
