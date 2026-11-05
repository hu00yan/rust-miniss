# Architecture Exceptions

登记所有对 Architecture Contract（AGENTS.md）的例外。

| # | 文件:行 | 模式 | 理由 | 为何不在热路径 | 预期移除时间 | 审查人 |
|---|---------|------|------|--------------|-------------|-------|
| EX-001 | `src/lib.rs:block_on` | `Runtime::new` / `block_on` | Public convenience wrapper for top-level callers. | Not used by worker hot path; creates a runtime only when user explicitly calls the crate-level helper. | Replace with documented startup API before production release. | pending |
| EX-002 | `src/multicore.rs:MultiCoreRuntime::block_on` | `Runtime::new` / `block_on` | Compatibility wrapper for synchronous callers awaiting one future. | Not invoked by request handling unless user chooses this control-plane API; worker threads still create one backend at startup. | Replace with bounded core-dispatching `block_on_cpu` implementation. | pending |
| EX-003 | `src/multicore.rs:init_runtime` | `MultiCoreRuntime::new` | Explicit process-startup constructor for the global runtime facade. | Called by application initialization, before request handling; never from a worker hot path. | Replace global facade with an owned startup handle. | pending |
| EX-004 | `src/grpc.rs:928` | `unsafe impl Send for ShardConcurrencyGuard` | In-flight request concurrency guard strictly confined to the local worker shard; asserts thread affinity on drop. Implements `Send` to satisfy third-party Tower/Tonic future trait bounds. | Zero cross-core atomics or locks; execution and drop remain strictly shard-local. | Permanent thread-per-core architectural bridge for third-party `Send` bounds. | pending |
| EX-005 | `src/grpc.rs:933` | `unsafe impl<S: Send> Send for ShardConcurrencyLimit<S>` | Shard-local concurrency limiter built with zero atomics via `Rc<Cell<usize>>`. Implements `Send` to compose into Tower/Tonic service stacks while asserting thread affinity on `clone` and `drop`. | All mutable state is shard-local; operations assert worker thread ID, eliminating cross-core contention. | Permanent thread-per-core architectural bridge for third-party `Send` bounds. | pending |
| EX-006 | `src/grpc.rs:1009` | `unsafe impl<T> Send for ShardBound<T>` | Thread-affinity wrapper bridging shard-local state (e.g. `Rc<RefCell<T>>`) to third-party async frameworks requiring `Send`. Runtime asserts owning worker thread ID on access and drop. | Confined to owning worker core; asserts thread affinity without cross-core locks or atomics. | Permanent thread-per-core architectural bridge for third-party `Send` bounds. | pending |
| EX-007 | `src/grpc.rs:1013` | `unsafe impl<T: Sync> Sync for ShardBound<T>` | Bridges shard-local read-only or thread-safe state to Tower/Tonic `Sync` bounds conditionally when `T: Sync`. Safe Rust cannot share non-Sync inner types. | Conditional on `T: Sync`; introduces zero synchronization or locks in hot path. | Permanent thread-per-core architectural bridge for third-party `Sync` bounds. | pending |

## 模板

```yaml
exception_id: EX-004
file: src/grpc.rs:928
pattern: "unsafe impl Send for ShardConcurrencyGuard"
reason: "ShardConcurrencyGuard 管理分片本地并发许可，生命周期严格限制在本地工作线程并在 Drop 时断言线程亲和性；实现 Send 仅为满足 Tower/Tonic 请求 Future 的 Send 约束"
why_not_hot_path: "无跨核原子操作或锁，Drop 和计数器操作完全在分片本地单线程执行"
expected_removal: "永久保留（Thread-per-core 对接第三方 Send trait bound 桥梁）"
reviewer: "pending"
```

```yaml
exception_id: EX-005
file: src/grpc.rs:933
pattern: "unsafe impl<S: Send> Send for ShardConcurrencyLimit<S>"
reason: "ShardConcurrencyLimit 使用 Rc<Cell<usize>> 实现无原子操作的分片本地并发限制中间件，clone/drop 断言本地线程亲和性；实现 Send 仅为满足 Tower Service 栈要求"
why_not_hot_path: "所有可变状态均为分片局部，跨核零竞争"
expected_removal: "永久保留（Thread-per-core 对接第三方 Send trait bound 桥梁）"
reviewer: "pending"
```

```yaml
exception_id: EX-006
file: src/grpc.rs:1009
pattern: "unsafe impl<T> Send for ShardBound<T>"
reason: "ShardBound<T> 封装分片本地数据并在 get/get_mut/clone/drop 时严格断言所属 worker 线程 ID，实现 Send 以对接第三方异步框架（Tonic/Hyper）强制的 Send 约束"
why_not_hot_path: "纯单线程分片访问，运行时亲和性检查，无跨核锁与原子同步"
expected_removal: "永久保留（Thread-per-core 对接第三方 Send trait bound 桥梁）"
reviewer: "pending"
```

```yaml
exception_id: EX-007
file: src/grpc.rs:1013
pattern: "unsafe impl<T: Sync> Sync for ShardBound<T>"
reason: "仅当内部类型 T 满足 Sync 时才为 ShardBound<T> 实现 Sync，保证安全 Rust 无法跨线程共享非 Sync 类型，同时满足 Tower 服务引用的 Sync 约束"
why_not_hot_path: "基于 T: Sync 条件特化，无额外跨核锁或原子竞争"
expected_removal: "永久保留（Thread-per-core 对接第三方 Sync trait bound 桥梁）"
reviewer: "pending"
```

```yaml
exception_id: EX-001
file: src/example.rs:42
pattern: "std::sync::Mutex"
reason: "仅用于 JoinHandle，控制面一次性操作，不在请求路径内"
why_not_hot_path: "JoinHandle 只在 task 创建/结束时接触"
expected_removal: "加入跨核消息传递后移除"
reviewer: "pending"
```
