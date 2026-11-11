use crate::multicore::MultiCoreRuntime;
use crate::timer::SleepFuture;
use hyper::rt::{Executor, Sleep, Timer};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct MinissHyperExecutor {
    runtime: Arc<MultiCoreRuntime>,
    // Server-internal supervision: completion ownership follows Hyper child
    // futures; closing the connection's cancel sender drops those futures.
    scope: Option<(
        tokio::sync::watch::Sender<()>,
        tokio::sync::watch::Receiver<()>,
    )>,
}

impl MinissHyperExecutor {
    pub fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self {
            runtime,
            scope: None,
        }
    }

    pub(crate) fn scoped(
        runtime: Arc<MultiCoreRuntime>,
        done: tokio::sync::watch::Sender<()>,
        cancel: tokio::sync::watch::Receiver<()>,
    ) -> Self {
        Self {
            runtime,
            scope: Some((done, cancel)),
        }
    }
}

/// Wraps a Hyper child future under a connection cancel scope: the child holds
/// the `done` sender clone for its whole lifetime (`_done`), so the server's
/// completion watch stays open until the child future is actually dropped.
/// Closing the connection's `cancel` sender drops the child at its next poll.
///
/// This is the P2 completion mechanism ("watch closes only after all server
/// futures drop"); the seam exists so the mechanism can be pinned directly —
/// see `tests::scoped_child_holds_completion_until_cancelled`.
async fn supervised_child<F>(
    scope: Option<(
        tokio::sync::watch::Sender<()>,
        tokio::sync::watch::Receiver<()>,
    )>,
    fut: F,
) where
    F: Future<Output = ()>,
{
    if let Some((done, mut cancel)) = scope {
        let _done = done;
        tokio::select! {
            biased;
            _ = cancel.changed() => {}
            _ = fut => {}
        }
    } else {
        fut.await;
    }
}

impl<F> Executor<F> for MinissHyperExecutor
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, fut: F) {
        let fut = supervised_child(self.scope.clone(), fut);
        // Called from the shard that owns the connection. Cross-core task
        // shipping is retired: `spawn_local` keeps the future shard-affine.
        if crate::cpu::current_core_id().is_some() {
            if let Err(e) = self.runtime.spawn_local(fut) {
                tracing::warn!(
                    error = %e,
                    "hyper local task admission queue exhausted; shedding load"
                );
            }
            return;
        }
        // Not on a worker shard (hyper driven from `block_on` on the main
        // thread, or from a foreign runtime such as Tokio): shipping the
        // already-built future is the adapter seam's whole job.
        // `spawn_detached` wraps it in a construction recipe and keeps the
        // bounded-inbox backpressure (queue-full still sheds load) without
        // any blocking wait.
        //
        // Architecture audit: no shared state, locks, atomics, runtime
        // creation, blocking calls, or unbounded queues added.
        if let Err(e) = self.runtime.spawn_detached(fut) {
            tracing::warn!(
                error = %e,
                "hyper background task spawn failed; shedding load"
            );
        }
    }
}

/// Executor for Hyper connection futures that hold **`!Send` I/O**.
///
/// [`MinissHyperExecutor`] implements `Executor<F>` only for `F: Send`, because
/// Hyper's *server* per-stream task (`H2Stream`) does not own the stream — only
/// the service future does. Hyper's HTTP/2 **client** connection task is
/// different: `H2ClientFuture` carries the connection I/O (`T`) inside it, so
/// with a shard-local `AsyncTcpStream` (`!Send`) the whole task is `!Send` and
/// no `Send` executor can accept it. Rust coherence forbids adding a second,
/// overlapping `Executor<F>` impl to one type, so the `!Send` case gets this
/// distinct executor rather than a relaxed `MinissHyperExecutor`.
///
/// Everything is admitted with [`MultiCoreRuntime::spawn_local`]: the future was
/// built on the shard that owns the stream, is polled on that shard, and never
/// crosses a core boundary. No shared state, lock, atomic, runtime creation or
/// cross-core traffic is added. Used by [`crate::grpc::MinissGrpcTransport`].
///
/// | Source semantics | miniss semantics | Blocking/wait difference | Pin |
/// | --- | --- | --- | --- |
/// | `hyper::rt::Executor::execute` runs a child task on the runtime | `spawn_local` on the shard that built the future | Never blocks; admission is a bounded local queue push | `tonic_client_unary_echo_runs_without_a_tokio_runtime` (a refused shard admission would leave the RPC unanswered) |
#[derive(Clone, Debug)]
pub struct MinissLocalHyperExecutor {
    runtime: Arc<MultiCoreRuntime>,
}

impl MinissLocalHyperExecutor {
    pub fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self { runtime }
    }
}

impl<F> Executor<F> for MinissLocalHyperExecutor
where
    F: Future<Output = ()> + 'static,
{
    fn execute(&self, fut: F) {
        // A `!Send` future has exactly one legal home: the shard that built it.
        // There is no fallback transport (shipping it would move a future that
        // may hold the connection's `Rc`-shaped state across cores), so an
        // admission failure must be loud instead of silently dropping the task.
        if let Err(e) = self.runtime.spawn_local(fut) {
            tracing::error!(
                error = %e,
                "hyper local (non-Send) child task admission failed; the owning request will not \
                 make progress"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MinissHyperTimer;

impl Timer for MinissHyperTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Sleep>> {
        Box::pin(SleepFuture::new(duration))
    }

    fn sleep_until(&self, deadline: Instant) -> Pin<Box<dyn Sleep>> {
        Box::pin(SleepFuture::new(
            deadline.saturating_duration_since(Instant::now()),
        ))
    }

    fn reset(&self, sleep: &mut Pin<Box<dyn Sleep>>, new_deadline: Instant) {
        *sleep = self.sleep_until(new_deadline);
    }
}

impl Sleep for SleepFuture {}

#[cfg(test)]
mod tests {
    use super::supervised_child;
    use std::cell::Cell;
    use std::future::Future;
    use std::rc::Rc;
    use std::task::{Context, Poll};

    struct DropFlag(Rc<Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    /// Pin for the P2 completion mechanism: a supervised child holds the done
    /// watch open for its whole lifetime — even after every external sender
    /// drops — and releases it only when the child future is actually dropped.
    /// Mutation-proof (MiMo R2 standard): removing the `_done` hold or the
    /// cancel path from `supervised_child` makes this test FAIL, not hang.
    /// No socket/fd/thread/sleep/clock: manual polling with a noop waker.
    #[test]
    fn scoped_child_holds_completion_until_cancelled() {
        let (done_tx, mut done_rx) = tokio::sync::watch::channel(());
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(());
        let dropped = Rc::new(Cell::new(false));
        let child_fut = {
            let dropped = DropFlag(dropped.clone());
            async move {
                let _dropped = dropped;
                std::future::pending::<()>().await
            }
        };
        let mut child = Box::pin(supervised_child(
            Some((done_tx.clone(), cancel_rx)),
            child_fut,
        ));
        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        assert!(child.as_mut().poll(&mut cx).is_pending());
        // Connection guard gone: only the child's own `_done` keeps the watch open.
        drop(done_tx);
        let mut closed = Box::pin(done_rx.changed());
        assert!(
            closed.as_mut().poll(&mut cx).is_pending(),
            "completion watch closed while a supervised child future was still alive"
        );
        assert!(!dropped.get(), "child future dropped before cancellation");

        // Connection exit: closing the cancel sender drops the child; the
        // child's drop precedes the watch close (select drops `fut` before the
        // block tail drops `_done`).
        drop(cancel_tx);
        assert!(child.as_mut().poll(&mut cx).is_ready());
        assert!(dropped.get(), "child future survived cancellation");
        assert!(
            matches!(closed.as_mut().poll(&mut cx), Poll::Ready(Err(_))),
            "completion watch did not close after the child dropped"
        );
    }
}
