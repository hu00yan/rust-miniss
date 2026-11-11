//! Pinning tests for the shard-local `rust_miniss::sync` surface (AGENTS.md
//! MUST #10).
//!
//! Every public promise of `src/sync.rs` has a named test here whose name
//! appears in that module's semantics mapping table. The tests are driven by
//! [`run_bounded`], a deterministic single-threaded poller:
//!
//! * a future that stays `Pending` **without a wake source** fails immediately
//!   with a message instead of hanging (no timeout to raise, no re-run);
//! * a future that needs more than `MAX_STEPS` polls fails the same way.
//!
//! That is deliberate: a promise that can only be verified by "wait and hope"
//! is not a pinned promise. No sockets, fds, threads, sleeps or wall clocks are
//! used here.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use static_assertions::assert_not_impl_any;

use rust_miniss::sync::mpsc;
use rust_miniss::sync::oneshot;
use rust_miniss::sync::watch;
use rust_miniss::sync::{
    Mutex, MutexGuard, Notify, RwLock, RwLockReadGuard, RwLockWriteGuard, Semaphore,
};

/// Upper bound on polls for one promise. Generous enough for every primitive
/// here (each resolves in a handful of polls) and small enough that a broken
/// promise fails in microseconds.
const MAX_STEPS: usize = 256;

/// Counts wakes delivered to one future. Test-only: nothing in `src/sync.rs`
/// uses atomics.
#[derive(Default)]
struct WakeCounter {
    count: AtomicUsize,
}

impl Wake for WakeCounter {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.count.fetch_add(1, Ordering::Relaxed);
    }
}

/// Drive `future` to completion with a bounded, wake-driven poll loop.
///
/// Panics — never hangs — when the future cannot make progress or exceeds the
/// poll budget, which is what makes every test below a *failing* pin.
fn run_bounded<F: Future>(future: F) -> F::Output {
    let counter = Arc::new(WakeCounter::default());
    let waker = Waker::from(Arc::clone(&counter));
    let mut cx = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    let mut polled = 0usize;

    loop {
        let before = counter.count.load(Ordering::Relaxed);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => {
                let after = counter.count.load(Ordering::Relaxed);
                if after == before {
                    panic!(
                        "future is pending with no wake source after {polled} poll(s): \
                         the promise under test is not redeemable"
                    );
                }
            }
        }
        polled += 1;
        assert!(
            polled <= MAX_STEPS,
            "future did not complete within {MAX_STEPS} polls: the promise under test is not \
             redeemable"
        );
    }
}

/// Poll a future exactly once with a no-op waker (to register interest).
fn poll_once<F: Future>(future: &mut Pin<Box<F>>) -> Poll<F::Output> {
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    future.as_mut().poll(&mut cx)
}

/// A future plus its own wake counter, so a test can assert "this waiter was
/// woken" and "that one was not" without a scheduler.
struct Probe<F: Future> {
    future: Pin<Box<F>>,
    counter: Arc<WakeCounter>,
}

impl<F: Future> Probe<F> {
    fn new(future: F) -> Self {
        Self {
            future: Box::pin(future),
            counter: Arc::new(WakeCounter::default()),
        }
    }

    fn poll(&mut self) -> Poll<F::Output> {
        let waker = Waker::from(Arc::clone(&self.counter));
        let mut cx = Context::from_waker(&waker);
        self.future.as_mut().poll(&mut cx)
    }

    fn wakes(&self) -> usize {
        self.counter.count.load(Ordering::Relaxed)
    }
}

// ─── Compile-time pin: every primitive is shard-local (!Send / !Sync) ───────

#[test]
fn sync_primitives_are_not_send_or_sync() {
    assert_not_impl_any!(oneshot::Sender<u8>: Send, Sync);
    assert_not_impl_any!(oneshot::Receiver<u8>: Send, Sync);
    assert_not_impl_any!(mpsc::Sender<u8>: Send, Sync);
    assert_not_impl_any!(mpsc::Receiver<u8>: Send, Sync);
    assert_not_impl_any!(watch::Sender<u8>: Send, Sync);
    assert_not_impl_any!(watch::Receiver<u8>: Send, Sync);
    assert_not_impl_any!(Notify: Send, Sync);
    assert_not_impl_any!(Semaphore: Send, Sync);
    assert_not_impl_any!(Mutex<u8>: Send, Sync);
    assert_not_impl_any!(RwLock<u8>: Send, Sync);
}

#[test]
fn mutex_guard_is_not_send() {
    assert_not_impl_any!(MutexGuard<'static, u8>: Send, Sync);
}

#[test]
fn rwlock_guards_are_not_send() {
    assert_not_impl_any!(RwLockReadGuard<'static, u8>: Send, Sync);
    assert_not_impl_any!(RwLockWriteGuard<'static, u8>: Send, Sync);
}

// ─── oneshot ────────────────────────────────────────────────────────────────

#[test]
fn oneshot_hands_off_exactly_one_value() {
    let (tx, rx) = oneshot::channel::<u32>();
    let sent = async move {
        assert!(tx.send(7).is_ok());
    };
    let received = async { assert_eq!(rx.await, Ok(7)) };
    run_bounded(async { futures::join!(sent, received) });
}

#[test]
fn oneshot_send_fails_after_receiver_dropped() {
    let (tx, rx) = oneshot::channel::<u32>();
    drop(rx);
    assert_eq!(tx.send(1), Err(1));
}

#[test]
fn oneshot_receiver_errors_when_sender_dropped() {
    let (tx, rx) = oneshot::channel::<u32>();
    drop(tx);
    assert!(run_bounded(rx).is_err());
}

#[test]
fn oneshot_receiver_close_discards() {
    let (tx, mut rx) = oneshot::channel::<u32>();
    rx.close();
    assert_eq!(tx.send(1), Err(1));
    assert!(rx.try_recv().is_err());
}

#[test]
fn oneshot_try_recv_reports_empty_then_value() {
    let (tx, mut rx) = oneshot::channel::<u32>();
    assert!(rx.try_recv().is_err());
    assert!(tx.send(9).is_ok());
    assert_eq!(rx.try_recv(), Ok(9));
}

#[test]
fn oneshot_sender_observes_receiver_close() {
    let (mut tx, rx) = oneshot::channel::<u32>();
    let closed = async move {
        std::future::poll_fn(|cx| tx.poll_closed(cx)).await;
    };
    let closer = async move {
        drop(rx);
    };
    run_bounded(async { futures::join!(closed, closer) });
}

// ─── mpsc (bounded) ─────────────────────────────────────────────────────────

#[test]
#[should_panic(expected = "capacity of at least 1")]
fn mpsc_zero_capacity_is_rejected() {
    let _ = mpsc::bounded::<u8>(0);
}

#[test]
fn mpsc_send_waits_for_capacity() {
    let (tx, mut rx) = mpsc::bounded::<u32>(1);
    let sender = async move {
        tx.send(1).await.unwrap();
        // Buffer is full: this send only completes once the receiver drains.
        tx.send(2).await.unwrap();
        tx.send(3).await.unwrap();
    };
    let receiver = async move {
        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(rx.recv().await, Some(2));
        assert_eq!(rx.recv().await, Some(3));
    };
    run_bounded(async { futures::join!(sender, receiver) });
}

#[test]
fn mpsc_recv_yields_values_then_none() {
    let (tx, mut rx) = mpsc::bounded::<u32>(2);
    run_bounded(tx.send(1)).unwrap();
    let second = tx.clone();
    run_bounded(second.send(2)).unwrap();
    assert_eq!(rx.try_recv(), Ok(1));
    drop(tx);
    drop(second);
    let drained = async move {
        assert_eq!(rx.recv().await, Some(2));
        assert_eq!(rx.recv().await, None);
    };
    run_bounded(drained);
}

#[test]
fn mpsc_close_rejects_further_sends() {
    let (tx, mut rx) = mpsc::bounded::<u32>(1);
    assert!(!tx.is_closed());
    rx.close();
    assert!(tx.is_closed());
    assert!(run_bounded(tx.send(1)).is_err());
}

// ─── watch ──────────────────────────────────────────────────────────────────

#[test]
fn watch_borrow_and_update_clears_change() {
    let (tx, rx) = watch::channel(1u32);
    assert!(!rx.has_changed());
    assert_eq!(*rx.borrow(), 1);
    tx.send(2).unwrap();
    assert!(rx.has_changed());
    assert_eq!(*rx.borrow_and_update(), 2);
    assert!(!rx.has_changed());
}

#[test]
fn watch_borrow_does_not_mark_seen() {
    let (tx, mut rx) = watch::channel(1u32);
    tx.send(2).unwrap();
    assert_eq!(*rx.borrow(), 2);
    // A plain borrow must not consume the change notification.
    assert!(rx.has_changed());
    run_bounded(async { rx.changed().await.unwrap() });
    assert!(!rx.has_changed());
}

#[test]
fn watch_send_fails_without_receivers() {
    let (tx, rx) = watch::channel(1u32);
    assert!(!tx.is_closed());
    drop(rx);
    assert!(tx.is_closed());
    assert_eq!(tx.send(2).map_err(|err| err.0), Err(2));
}

#[test]
fn watch_changed_wakes_on_send() {
    let (tx, mut rx) = watch::channel(0u32);
    // Register first, then send: the send itself must deliver the wake.
    let mut changed = Probe::new(rx.changed());
    assert!(changed.poll().is_pending());
    tx.send(5).unwrap();
    assert_eq!(changed.wakes(), 1);
    assert!(matches!(changed.poll(), Poll::Ready(Ok(()))));
    drop(changed);
    assert_eq!(*rx.borrow(), 5);
}

#[test]
fn watch_changed_errors_when_senders_dropped() {
    let (tx, mut rx) = watch::channel(0u32);
    let dropper = async move {
        drop(tx);
    };
    let receiver = async move {
        assert!(rx.changed().await.is_err());
    };
    run_bounded(async { futures::join!(dropper, receiver) });
}

#[test]
fn watch_subscribe_starts_seen() {
    let (tx, rx) = watch::channel(1u32);
    tx.send(2).unwrap();
    let late = tx.subscribe();
    assert!(!late.has_changed());
    assert_eq!(*late.borrow(), 2);
    assert_eq!(tx.receiver_count(), 2);
    drop(rx);
    assert_eq!(tx.receiver_count(), 1);
}

#[test]
#[should_panic(expected = "already borrowed")]
fn watch_send_while_borrowed_panics() {
    // Documented difference: tokio blocks (deadlocks on the same thread);
    // miniss fails fast. Keep borrows short.
    let (tx, rx) = watch::channel(1u32);
    let held = rx.borrow();
    let _ = tx.send(2);
    drop(held);
}

// ─── Notify ─────────────────────────────────────────────────────────────────

#[test]
fn notify_permit_is_stored_before_wait() {
    let notify = Notify::new();
    notify.notify_one();
    // The permit was stored, so a later await returns immediately.
    run_bounded(notify.notified());
    // ... and it is consumed exactly once.
    let mut second = Box::pin(notify.notified());
    assert!(poll_once(&mut second).is_pending());
}

#[test]
fn notify_wakes_one_waiter() {
    let notify = Notify::new();
    let mut first = Probe::new(notify.notified());
    let mut second = Probe::new(notify.notified());
    assert!(first.poll().is_pending());
    assert!(second.poll().is_pending());
    notify.notify_one();
    // Exactly one waiter is woken, and it completes when it polls again.
    assert_eq!(first.wakes(), 1);
    assert_eq!(second.wakes(), 0);
    assert!(matches!(first.poll(), Poll::Ready(())));
    assert!(second.poll().is_pending());
}

#[test]
fn notify_waiters_wakes_all_registered() {
    let notify = Notify::new();
    let mut first = Probe::new(notify.notified());
    let mut second = Probe::new(notify.notified());
    assert!(first.poll().is_pending());
    assert!(second.poll().is_pending());
    notify.notify_waiters();
    assert_eq!(first.wakes(), 1);
    assert_eq!(second.wakes(), 1);
    assert!(matches!(first.poll(), Poll::Ready(())));
    assert!(matches!(second.poll(), Poll::Ready(())));
    // `notify_waiters` stores no permit.
    let mut third = Probe::new(notify.notified());
    assert!(third.poll().is_pending());
}

#[test]
fn notify_dropped_waiter_hands_notification_off() {
    let notify = Notify::new();
    // A waiter is registered, woken, then dropped before it polls.
    let mut waiter = Probe::new(notify.notified());
    assert!(waiter.poll().is_pending());
    notify.notify_one();
    assert_eq!(waiter.wakes(), 1);
    drop(waiter);
    // The notification was handed off (stored as the permit here), so the next
    // waiter still sees it instead of blocking forever.
    let mut next = Probe::new(notify.notified());
    assert!(matches!(next.poll(), Poll::Ready(())));
}

// ─── Semaphore ──────────────────────────────────────────────────────────────

#[test]
fn semaphore_acquire_release_roundtrip() {
    let semaphore = Semaphore::new(2);
    assert_eq!(semaphore.available_permits(), 2);
    let first = run_bounded(semaphore.acquire()).unwrap();
    let second = run_bounded(semaphore.acquire()).unwrap();
    assert_eq!(semaphore.available_permits(), 0);
    drop(first);
    assert_eq!(semaphore.available_permits(), 1);
    drop(second);
    assert_eq!(semaphore.available_permits(), 2);
}

#[test]
fn semaphore_acquire_waits_until_add_permits() {
    let semaphore = Semaphore::new(0);
    let adder = async {
        semaphore.add_permits(1);
    };
    let acquirer = async {
        let permit = semaphore.acquire().await.unwrap();
        assert_eq!(semaphore.available_permits(), 0);
        drop(permit);
    };
    run_bounded(async { futures::join!(adder, acquirer) });
    assert_eq!(semaphore.available_permits(), 1);
}

#[test]
fn semaphore_try_acquire_reports_no_permits() {
    let semaphore = Semaphore::new(1);
    let permit = semaphore.try_acquire().unwrap();
    assert!(semaphore.try_acquire().is_err());
    drop(permit);
    assert!(semaphore.try_acquire().is_ok());
}

#[test]
fn semaphore_permit_releases_on_drop() {
    let semaphore = Semaphore::new(1);
    {
        let _permit = run_bounded(semaphore.acquire()).unwrap();
        assert_eq!(semaphore.available_permits(), 0);
    }
    assert_eq!(semaphore.available_permits(), 1);
}

#[test]
fn semaphore_close_fails_pending_acquire() {
    let semaphore = Semaphore::new(0);
    let closer = async {
        semaphore.close();
    };
    let acquirer = async {
        assert!(semaphore.acquire().await.is_err());
    };
    run_bounded(async { futures::join!(closer, acquirer) });
    assert!(semaphore.is_closed());
}

#[test]
fn semaphore_owned_permit_survives_handle_drop() {
    let semaphore = std::rc::Rc::new(Semaphore::new(1));
    let handle = std::rc::Rc::clone(&semaphore);
    let permit = run_bounded(handle.acquire_owned()).unwrap();
    // The owned permit keeps the semaphore alive on its own.
    drop(handle);
    assert_eq!(semaphore.available_permits(), 0);
    drop(permit);
    assert_eq!(semaphore.available_permits(), 1);
}

#[test]
fn semaphore_forget_does_not_return_permit() {
    let semaphore = Semaphore::new(1);
    let permit = run_bounded(semaphore.acquire()).unwrap();
    permit.forget();
    assert_eq!(semaphore.available_permits(), 0);
}

// ─── Mutex ──────────────────────────────────────────────────────────────────

#[test]
fn mutex_lock_is_exclusive() {
    let mutex = Mutex::new(1u32);
    {
        let mut guard = run_bounded(mutex.lock());
        *guard += 1;
        assert_eq!(*guard, 2);
        assert!(mutex.is_locked());
    }
    assert!(!mutex.is_locked());
    assert_eq!(*run_bounded(mutex.lock()), 2);
}

#[test]
fn mutex_lock_waits_for_unlock() {
    let mutex = Mutex::new(0u32);
    let holder = async {
        let mut guard = mutex.lock().await;
        *guard += 1;
    };
    let waiter = async {
        let guard = mutex.lock().await;
        assert_eq!(*guard, 1);
    };
    run_bounded(async { futures::join!(holder, waiter) });
    assert!(!mutex.is_locked());
}

#[test]
fn mutex_try_lock_reports_contention() {
    let mutex = Mutex::new(1u32);
    let guard = mutex.try_lock().expect("unlocked mutex must be lockable");
    assert!(mutex.try_lock().is_none());
    drop(guard);
    assert!(mutex.try_lock().is_some());
}

#[test]
fn mutex_unlock_wakes_waiter() {
    let mutex = Mutex::new(0u32);
    let held = mutex.try_lock().unwrap();
    // Register first, then unlock: the unlock itself must deliver the wake.
    let mut waiter = Probe::new(mutex.lock());
    assert!(waiter.poll().is_pending());
    assert_eq!(waiter.wakes(), 0);
    drop(held);
    assert_eq!(waiter.wakes(), 1);
    match waiter.poll() {
        Poll::Ready(guard) => assert_eq!(*guard, 0),
        Poll::Pending => panic!("mutex unlock did not wake the waiting task"),
    }
    assert!(!mutex.is_locked());
}

// ─── RwLock ─────────────────────────────────────────────────────────────────

#[test]
fn rwlock_readers_share_access() {
    let lock = RwLock::new(7u32);
    let first = run_bounded(lock.read());
    let second = run_bounded(lock.read());
    assert_eq!(*first, 7);
    assert_eq!(*second, 7);
    assert!(lock.try_write().is_none());
}

#[test]
fn rwlock_read_waits_for_writer() {
    let lock = RwLock::new(1u32);
    let mut writer = Probe::new(lock.write());
    let mut guard = match writer.poll() {
        Poll::Ready(guard) => guard,
        Poll::Pending => panic!("unlocked RwLock must grant write access immediately"),
    };
    *guard = 2;
    // Register the reader while the writer holds the lock.
    let mut reader = Probe::new(lock.read());
    assert!(reader.poll().is_pending());
    assert_eq!(reader.wakes(), 0);
    drop(guard);
    // Releasing the writer must wake the registered reader.
    assert_eq!(reader.wakes(), 1);
    {
        let polled = reader.poll();
        if let Poll::Ready(guard) = polled {
            assert_eq!(*guard, 2);
        } else {
            panic!("writer release did not wake the waiting reader");
        }
    }
    drop(reader);
}

#[test]
fn rwlock_write_is_exclusive() {
    let lock = RwLock::new(1u32);
    {
        let mut guard = run_bounded(lock.write());
        *guard = 5;
        assert!(lock.try_read().is_none());
        assert!(lock.try_write().is_none());
    }
    assert_eq!(*run_bounded(lock.read()), 5);
}

#[test]
fn rwlock_try_write_rejects_readers() {
    let lock = RwLock::new(1u32);
    let reader = lock.try_read().unwrap();
    assert!(lock.try_write().is_none());
    drop(reader);
    assert!(lock.try_write().is_some());
}

#[test]
fn rwlock_write_waits_for_readers() {
    let lock = RwLock::new(1u32);
    let reader = lock.try_read().unwrap();
    let mut writer = Probe::new(lock.write());
    assert!(writer.poll().is_pending());
    assert_eq!(writer.wakes(), 0);
    drop(reader);
    // Releasing the last reader must wake the registered writer.
    assert_eq!(writer.wakes(), 1);
    match writer.poll() {
        Poll::Ready(mut guard) => *guard = 2,
        Poll::Pending => panic!("last reader release did not wake the waiting writer"),
    }
    assert_eq!(*run_bounded(lock.read()), 2);
}
