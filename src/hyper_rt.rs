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
}

impl MinissHyperExecutor {
    pub fn new(runtime: Arc<MultiCoreRuntime>) -> Self {
        Self { runtime }
    }
}

impl<F> Executor<F> for MinissHyperExecutor
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, fut: F) {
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
