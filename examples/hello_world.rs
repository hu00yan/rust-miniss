//! Hello World for rust-miniss — the "smallest correct program" tour.
//!
//! This example is the entry point of `docs/TUTORIAL.md`. It shows the four
//! things a miniss program has to get right, in the order you meet them:
//!
//! 1. **One runtime, created at startup.** `MultiCoreRuntime::new` is called
//!    once in `main` and never inside a task, handler, or connection. (Compare
//!    Tokio, where `#[tokio::main]` does the same thing once — the difference
//!    is what gets built: one single-threaded executor per physical core, with
//!    no work stealing.)
//! 2. **`block_on` is a control-plane tool.** It drives a future on the calling
//!    thread and is how `main` waits for a result. Worker shards never call it.
//! 3. **Cross-shard work is a construction recipe.** `start_on(core, factory)`
//!    ships a `Send` factory to that core; the future it builds is created and
//!    polled only there, so it may hold `!Send` shard-local state.
//! 4. **Shared mutable state is shard-local and lock-free.** Inside one shard,
//!    `Rc<RefCell<T>>` plus a bounded channel for completion is the whole
//!    synchronization story (`src/sync.rs`, "Choosing a sharing tool").
//!
//! Run it with `cargo run --example hello_world`; it exits on its own.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use crossbeam::channel::{bounded, Receiver, Sender};
use rust_miniss::sync::mpsc;
use rust_miniss::MultiCoreRuntime;

/// Bounded wait for anything the control plane asks a shard to report back.
const BOUND: Duration = Duration::from_secs(5);

fn main() {
    println!("rust-miniss Hello World Example");

    // ── 1. The runtime is created exactly once, at startup ──────────────────
    let runtime = MultiCoreRuntime::new(Some(1)).unwrap();

    // ── 2. `block_on` runs a future on the calling (control-plane) thread ───
    println!("\n--- Example 1: Simple async block ---");
    let result = runtime.block_on(async {
        println!("Hello from async block!");
        42
    });
    println!("Result: {result}");

    println!("\n--- Example 2: Chained operations ---");
    let result = runtime.block_on(async {
        let x = async {
            println!("Computing first value...");
            10
        }
        .await;

        let y = async {
            println!("Computing second value...");
            20
        }
        .await;

        println!("Adding {x} + {y} = {}", x + y);
        x + y
    });
    println!("Final result: {result}");

    // ── 3. Work on a worker shard is admitted with `start_on` ───────────────
    //
    // The factory is `Send`; the future it builds runs on core 0 and may hold
    // `!Send` state. The result comes back over a bounded control-plane
    // channel, so `main` waits a bounded time instead of guessing.
    println!("\n--- Example 3: Task on a worker shard ---");
    let (done_tx, done_rx): (Sender<String>, Receiver<String>) = bounded(1);
    let shard_runtime = runtime.clone();
    runtime
        .start_on(0, move || async move {
            // Running on core 0: `spawn_local` below succeeds here and would
            // be refused on the control-plane thread, which is how the runtime
            // keeps work shard-affine.
            println!("Task is running on a worker shard");

            // ── 4. Shared mutable state without locks ──────────────────────
            //
            // `Rc<RefCell<u64>>` is `!Send`: the compiler states the rule that
            // this counter can only ever be touched by this shard's thread. No
            // `Arc`, no `Mutex`, no atomic — nothing to contend on.
            let counter = Rc::new(RefCell::new(0u64));
            let (task_done_tx, mut task_done_rx) = mpsc::bounded::<()>(4);
            for _ in 0..4 {
                let counter = Rc::clone(&counter);
                let task_done_tx = task_done_tx.clone();
                shard_runtime
                    .spawn_local(async move {
                        for _ in 0..25 {
                            // Short borrow, never held across an `.await`.
                            *counter.borrow_mut() += 1;
                        }
                        let _ = task_done_tx.send(()).await;
                    })
                    .expect("spawn_local admits on the shard that owns the task");
            }
            // Deterministic join: count four completions, do not sleep.
            for _ in 0..4 {
                let _ = task_done_rx.recv().await;
            }
            let total = *counter.borrow();
            let _ = done_tx.send(format!("4 tasks on one shard counted {total}"));
        })
        .unwrap();
    match done_rx.recv_timeout(BOUND) {
        Ok(summary) => println!("{summary}"),
        Err(error) => eprintln!("shard task did not report within {BOUND:?}: {error}"),
    }

    println!("\nAll examples completed successfully!");

    // ── Bounded, orderly teardown ──────────────────────────────────────────
    runtime.shutdown_with_timeout(BOUND).unwrap();
    runtime.join_with_timeout(BOUND).unwrap();
}
