# Architecture Exceptions

登记所有对 Architecture Contract（AGENTS.md）的例外。

| # | 文件:行 | 模式 | 理由 | 为何不在热路径 | 预期移除时间 | 审查人 |
|---|---------|------|------|--------------|-------------|-------|
| EX-001 | `src/lib.rs:block_on` | `Runtime::new` / `block_on` | Public convenience wrapper for top-level callers. | Not used by worker hot path; creates a runtime only when user explicitly calls the crate-level helper. | Replace with documented startup API before production release. | pending |
| EX-002 | `src/multicore.rs:MultiCoreRuntime::block_on` | `Runtime::new` / `block_on` | Compatibility wrapper for synchronous callers awaiting one future. | Not invoked by request handling unless user chooses this control-plane API; worker threads still create one backend at startup. | Converge with EX-001: remove when the documented startup API replaces the synchronous convenience. The former target `block_on_cpu` was deleted 2026-11-08 with the cross-core task-shipping retirement; no bounded core-dispatching replacement is planned. | pending |
| EX-003 | `src/multicore.rs:init_runtime` | `MultiCoreRuntime::new` | Explicit process-startup constructor for the global runtime facade. | Called by application initialization, before request handling; never from a worker hot path. | Replace global facade with an owned startup handle. | pending |
| EX-004 | ~~`src/grpc.rs:928`~~ | ~~`unsafe impl Send for ShardConcurrencyGuard`~~ | **已废除（2026-11-07）**：`ShardLocal<T>`（`src/grpc.rs`）以 thread-local registry + ThreadId 断言实现了无 `unsafe impl` 的 Send+Sync 句柄，本例外描述的模式已不存在。 | 不适用（代码已移除）。 | **已移除**，保留编号防止复用。 | 2026-11-07 review |
| EX-005 | ~~`src/grpc.rs:933`~~ | ~~`unsafe impl<S: Send> Send for ShardConcurrencyLimit<S>`~~ | **已废除（2026-11-07）**：同 EX-004，`ShardLocal<ShardLimitState>` 取代 `Rc<Cell<usize>>` + unsafe impl 方案；`src/grpc.rs` 现全文零 `unsafe`。 | 不适用（代码已移除）。 | **已移除**，保留编号防止复用。 | 2026-11-07 review |
| EX-006 | ~~`src/grpc.rs:1009`~~ | ~~`unsafe impl<T> Send for ShardBound<T>`~~ | **已废除（2026-11-07）**：`ShardBound<T>` 类型整体被 `ShardLocal<T>` 取代。 | 不适用（代码已移除）。 | **已移除**，保留编号防止复用。 | 2026-11-07 review |
| EX-007 | ~~`src/grpc.rs:1013`~~ | ~~`unsafe impl<T: Sync> Sync for ShardBound<T>`~~ | **已废除（2026-11-07）**：同 EX-006。 | 不适用（代码已移除）。 | **已移除**，保留编号防止复用。 | 2026-11-07 review |
| EX-008 | `src/grpc.rs:MinissGrpcServer::serve` 路径内的 `MultiCoreRuntime::new(None)` | `Runtime::new` / `Builder`（服务启动便利路径） | `Server::build` 未显式提供 runtime 时的启动便利构造；业主明确要求的 gRPC 门面功能。 | 仅在 server 启动（控制面）时执行一次，先于任何连接/请求处理；worker 线程仍各自在启动时创建唯一 backend。 | 与 EX-003 一并收敛为显式 startup API（调用方必须传入 runtime）。 | pending |
| EX-009 | `src/io/fixed_file.rs` / `src/io/fixed_buf.rs` 单元测试（`cargo test --lib`，Tier 1） | Tier 1 负清单“不得使用 fd”（AGENTS.md 2026-10-31 修订） | 注册表的中心性质（fd 号在注册期间不可被复用）只有真实 fd 可证；测试用 `libc::pipe` 制造无网络、无线程、无 sleep/时钟的确定性 fd。注：`scripts/check_tier1_negative_list.sh` 仅拦 socket/thread/sleep/runtime，与合同散文存在执法缝（已登记，不以脚本通过冒充合同合规）。 | 纯控制面测试，不在生产热路径；`just fast` 绿。 | 若 Tier 1 负清单扩到执法脚本，这些测试移入独立 Tier 2 target（需暴露测试可见性）。 | 2026-11-08 io_uring salvage |

## 模板

```yaml
exception_id: EX-008
file: src/grpc.rs
pattern: "MultiCoreRuntime::new(None)（Server::build 启动便利路径）"
reason: "gRPC 门面（业主要求的功能）在未显式提供 runtime 时于服务启动阶段构造一次；启动先于任何请求处理，属于进程初始化语义而非请求路径 runtime 创建"
why_not_hot_path: "每次 serve() 至多执行一次，先于 listener 绑定与 worker 启动；连接/请求路径零 runtime 创建"
expected_removal: "收敛为显式 startup API（要求调用方传入 MultiCoreRuntime），与 EX-003 同批"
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
