use super::TimerId;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

/// A future that completes once the specified duration has elapsed.
pub struct SleepFuture {
    deadline: Instant,
    timer_id: Option<TimerId>,
    registered_waker: Option<Waker>,
    fallback_triggered: bool,
    /// Thread whose wheel holds the registered entry (`timer_id`), captured at
    /// registration. Cancel must happen there — or be routed there.
    origin_thread: Option<ThreadId>,
    /// Shard (`current_core_id`) that held the wheel at registration, when the
    /// runtime context names one. Production binds one shard per worker thread,
    /// so this matches `origin_thread`; the deterministic multi-shard simulator
    /// runs several shards on one thread and uses this to tell a same-thread
    /// foreign drop from an owner-shard drop.
    origin_core: Option<usize>,
    /// Cross-thread cancel route to the origin shard, captured alongside the
    /// registration. Used by `drop` when the future dies on another thread.
    origin_outbox: Option<crate::cpu::TimerCancelOutbox>,
}

impl std::fmt::Debug for SleepFuture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Manual impl: the outbox closure is not Debug; report its presence.
        f.debug_struct("SleepFuture")
            .field("deadline", &self.deadline)
            .field("timer_id", &self.timer_id)
            .field("registered_waker", &self.registered_waker)
            .field("fallback_triggered", &self.fallback_triggered)
            .field("origin_thread", &self.origin_thread)
            .field("origin_core", &self.origin_core)
            .field("origin_outbox", &self.origin_outbox.is_some())
            .finish()
    }
}

impl SleepFuture {
    pub fn new(duration: Duration) -> Self {
        Self {
            deadline: crate::clock::now() + duration,
            timer_id: None,
            registered_waker: None,
            fallback_triggered: false,
            origin_thread: None,
            origin_core: None,
            origin_outbox: None,
        }
    }

    /// Whether this future is currently running on the shard that owns its
    /// timer entry. Production keeps one shard per thread, so the thread check
    /// alone decides; the simulator runs several shards on one thread and the
    /// captured core id identifies the owner turn.
    fn is_owned_here(&self) -> bool {
        if self.origin_thread != Some(std::thread::current().id()) {
            return false;
        }
        match (self.origin_core, crate::cpu::current_core_id()) {
            (Some(origin), Some(current)) => origin == current,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => true,
        }
    }

    fn cancel_registration(&mut self) {
        if let Some(id) = self.timer_id.take() {
            if self.is_owned_here() {
                crate::cpu::cancel_timer_waker(id);
            } else if let Some(outbox) = &self.origin_outbox {
                outbox(id);
            }
        }
    }

    fn poll_inner(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        // SleepFuture is Send: foreign repoll must release the old registration
        // through its owner, even when the caller reuses the exact same waker.
        if self.timer_id.is_some() && !self.is_owned_here() {
            self.cancel_registration();
            self.registered_waker = None;
        }
        if crate::clock::now() >= self.deadline {
            self.cancel_registration();
            return Poll::Ready(());
        }

        let waker = cx.waker();
        let needs_reschedule = match &self.registered_waker {
            Some(existing) => !existing.will_wake(waker),
            None => true,
        };

        if needs_reschedule {
            self.cancel_registration();

            let cached_waker = waker.clone();
            if let Some(id) = crate::cpu::register_timer_waker(self.deadline, &cached_waker) {
                self.timer_id = Some(id);
                self.registered_waker = Some(cached_waker);
                // Remember where the entry lives so `drop` can reach it even
                // if this future is moved and dropped on another thread (the
                // wheel is only reachable from the owning thread).
                self.origin_thread = Some(std::thread::current().id());
                self.origin_core = crate::cpu::current_core_id();
                self.origin_outbox = crate::cpu::timer_cancel_outbox();
            } else {
                self.registered_waker = Some(cached_waker.clone());
                if !self.fallback_triggered {
                    self.fallback_triggered = true;
                    let deadline = self.deadline;
                    let waker_clone = cached_waker;
                    std::thread::spawn(move || {
                        let now = crate::clock::now();
                        if deadline > now {
                            std::thread::sleep(deadline - now);
                        }
                        waker_clone.wake();
                    });
                }
            }
        }

        Poll::Pending
    }
}

impl Drop for SleepFuture {
    fn drop(&mut self) {
        self.cancel_registration();
    }
}

impl Future for SleepFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: SleepFuture never moves its internal fields after pinning.
        let this = self.get_mut();
        this.poll_inner(cx)
    }
}
