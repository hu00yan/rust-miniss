use rust_miniss::multicore::{global_runtime, init_runtime, shutdown_global_with_timeout};
use std::time::Duration;

#[test]
fn global_runtime_shutdown_joins_all_workers() {
    init_runtime(Some(1)).expect("global runtime init");
    global_runtime()
        .expect("global runtime")
        .start_on(0, || async {})
        .expect("global task delivery");
    shutdown_global_with_timeout(Duration::from_secs(1)).expect("global worker join");
}
