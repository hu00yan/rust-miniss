//! Adversarial probes for the previously-unsound shard-local `Send` bridges.
//!
//! The old design asserted `Send` for non-`Send` shard-local state and skipped
//! the affinity assertion while unwinding, so safe code could move an
//! `Rc<RefCell<_>>` to another thread and race its refcount. The redesign stores
//! the value in a per-shard thread-local registry behind a genuine `Send` handle
//! ([`ShardLocal`]). These probes prove the hole is closed:
//!
//! - the handles are still `Send`/`Sync` (so Tonic/Hyper bounds are met), but
//! - accessing them from a foreign thread aborts safely, and
//! - dropping the handle never touches the non-`Send` value.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures::task::noop_waker;
use rust_miniss::grpc::{
    DefaultEcho, EchoServer, MinissGrpcServer, ShardConcurrencyLimit, ShardLocal,
};
use rust_miniss::net::AsyncTcpStream;
use rust_miniss::{MultiCoreRuntime, Runtime};

fn assert_send<T: Send>() {}
fn assert_sync<T: Sync>() {}

#[test]
fn shard_local_handle_is_send_but_foreign_access_aborts() {
    // The inner value is deliberately non-`Send` and non-`Sync`.
    assert_send::<ShardLocal<Rc<RefCell<Vec<u8>>>>>();
    assert_sync::<ShardLocal<Rc<RefCell<Vec<u8>>>>>();

    let local = ShardLocal::new(Rc::new(RefCell::new(vec![1u8, 2, 3])));
    assert_eq!(local.with(Rc::strong_count), 1);

    // Move a copy of the handle to a foreign thread and access it. This must
    // abort before the `Rc` is touched.
    let foreign = std::thread::spawn(move || {
        local.with(|rc| {
            // Unreachable: `with` asserts affinity first.
            let _ = rc;
        });
    });
    assert!(
        foreign.join().is_err(),
        "foreign-thread access must abort with a panic"
    );

    // The original handle still resolves on the owner and the refcount is
    // untouched: the foreign thread never cloned or dropped the `Rc`.
    assert_eq!(local.with(Rc::strong_count), 1);
    assert_eq!(*local.with(|rc| rc.borrow().clone()), vec![1u8, 2, 3]);
}

#[test]
fn shard_local_foreign_drop_does_not_touch_value() {
    let local = ShardLocal::new(Rc::new(RefCell::new(41u32)));

    // Dropping the handle on a foreign thread is safe (it never touches the Rc).
    std::thread::spawn(move || {
        let _moved = local;
    })
    .join()
    .unwrap();

    // Owner state is intact and still owned exactly once.
    assert_eq!(local.with(|rc| *rc.borrow()), 41);
    assert_eq!(local.with(Rc::strong_count), 1);
}

#[test]
fn shard_concurrency_limit_foreign_poll_ready_aborts() {
    assert_send::<ShardConcurrencyLimit<EchoServer<DefaultEcho>>>();

    use tower_service::Service;
    let mut svc = ShardConcurrencyLimit::new(EchoServer::new(DefaultEcho), 2);

    // Move the limiter *before* acquiring a permit so the foreign `poll_ready`
    // actually enters the shard-local registry path and must abort.
    let foreign = std::thread::spawn(move || {
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let _ = svc.poll_ready(&mut cx);
    });
    assert!(
        foreign.join().is_err(),
        "foreign-thread poll_ready must abort with a panic"
    );
}

#[test]
fn shard_concurrency_guard_foreign_drop_is_safe() {
    use tower_service::Service;
    let mut svc = ShardConcurrencyLimit::new(EchoServer::new(DefaultEcho), 2);
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(svc.poll_ready(&mut cx), Poll::Ready(Ok(()))));

    let req = http::Request::builder()
        .uri("/echo.Echo/Echo")
        .body(tonic::body::empty_body())
        .unwrap();
    let fut = svc.call(req);

    // The in-flight future (and its permit guard) is `Send`, but dropping it on a
    // foreign thread must not touch the owner's registry entry.
    std::thread::spawn(move || drop(fut)).join().unwrap();
}

// ---------------------------------------------------------------------------
// MinissGrpcServer lifecycle probes
// ---------------------------------------------------------------------------

struct ServerGuard {
    runtime: Arc<MultiCoreRuntime>,
    handle: Option<rust_miniss::grpc::MinissServerHandle>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.shutdown();
        }
        let _ = self.runtime.shutdown_with_timeout(Duration::from_secs(2));
        let _ = self.runtime.join();
    }
}

#[test]
fn port_zero_resolves_one_concrete_port_for_all_shards() {
    let cores = 2;
    let runtime = MultiCoreRuntime::new(Some(cores)).expect("runtime");
    let server = MinissGrpcServer::new(runtime.clone(), "127.0.0.1:0".parse().unwrap());
    let handle = server
        .serve(|| tonic::service::Routes::new(EchoServer::new(DefaultEcho)))
        .expect("server startup with port 0");
    let addr = handle.local_addr();
    assert_ne!(addr.port(), 0, "port 0 must be resolved to a concrete port");
    let _guard = ServerGuard {
        runtime: runtime.clone(),
        handle: Some(handle),
    };

    // The resolved address is actually reachable, so every shard joined the
    // same concrete port.
    let app = Runtime::new();
    app.block_on(async {
        let stream = AsyncTcpStream::connect(addr)
            .await
            .expect("connect to resolved port");
        drop(stream);
    });
    let _ = runtime.shutdown_with_timeout(Duration::from_secs(2));
}

#[test]
fn serve_reports_bind_failure_without_hanging() {
    let runtime = MultiCoreRuntime::new(Some(2)).expect("runtime");
    // Hold the port with a plain listener that did NOT set SO_REUSEPORT, so every
    // shard's `bind_reuse_port` fails. `serve` must signal stop, drain the started
    // shards, and return a bounded error rather than leaking listener tasks.
    let blocker = std::net::TcpListener::bind("127.0.0.1:0").expect("blocker");
    let addr = blocker.local_addr().expect("blocker addr");

    let server = MinissGrpcServer::new(runtime.clone(), addr);
    let start = std::time::Instant::now();
    let result = server.serve(|| tonic::service::Routes::new(EchoServer::new(DefaultEcho)));
    let elapsed = start.elapsed();

    assert!(result.is_err(), "binding an occupied port must fail");
    assert!(
        elapsed < Duration::from_secs(10),
        "serve must return a bounded error, took {elapsed:?}"
    );

    drop(blocker);
    let _ = runtime.shutdown_with_timeout(Duration::from_secs(2));
    let _ = runtime.join();
}
