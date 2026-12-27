# 总计划：Tokio 生态接口兼容 + 验证流水线修复

> 2026-11 调查结论。来源：全量代码库、`docs/review/defect-forensics-2026-10.md`、
> `docs/review/runtime-safety-findings.md`（#1–#65）、`docs/DECISION_LOG.md`、TODO.md、
> 近 50 次提交。执行分工：具体实现委托 DeepSeek v4.1（任务卡见 `tasks/`），
> 本线程只保留计划与高杠杆小改动。

## 问题一：还缺什么（相对 Tokio+hyper+tonic+tower+h3 的便利性）

### 已确认的活 bug
| 项 | 状态 | 出处 |
|---|---|---|
| #64 QUIC sim drain 残留（已有确定性 Schedule，单跑必现） | open | runtime-safety-findings.md:64 |
| #61 fatal-accept sibling-stop 无 pin（需 listener 故障注入 seam） | fixed（2026-12-27，from_std + serve_with_listeners） | findings:61 |
| #65 `cargo test --lib` 一次未复现失败 | fixed（2026-12-27，= #54 的 fd 号探针竞态） | findings:65 |
| AGENTS.md 遗留审计：CancelIoToken 半成品、IoRetirementMailbox 第二通道、每核三重唤醒 | fixed（2026-12-26/27：CancelIoToken 已接线、IoRetirementMailbox 并入统一 OwnerMailbox、三重唤醒登记为单概念） | AGENTS.md 修订注记 5 |
| `usize::MAX` 哨兵 → `Option<usize>` | **本次已修**（src/grpc.rs） | AGENTS.md 修订注记 5 |

### Tokio 生态兼容缺口（按使用频率排序）
1. **`tokio::sync` 全家**：oneshot / mpsc / watch / broadcast / Notify / Semaphore。
   tonic streaming、tower buffer/balance、几乎一切上层库都依赖。实现要点：
   shard-local 无锁版本（`Rc<RefCell>` + 本地 waker 队列），跨 shard 版本走
   既有 bounded-inbox 协议；**禁止**引入跨核共享可变状态（MUST #3）。
2. **gRPC client 端**：`tonic::transport` 硬绑 tokio reactor。当前只支持 server。
   路线：提供 `miniss::tokio` 门面，实现 `tokio::net::TcpStream` 语义的
   AsyncRead/AsyncWrite + `tokio::time` 重导出，使 tonic client 端走
   `hyper::client` + `MinissHyperExecutor`（hyper_rt.rs 已有雏形）。
3. **tokio::io traits 原生实现**：现在靠 `tokio_util::compat` 包一层（功能正确，
   零运行时成本），但要求用户手动 `.compat()`；在 `miniss::tokio::net` 类型上
   直接 impl `tokio::io::AsyncRead/AsyncWrite` 可去掉这一步。
4. **`tokio::task::spawn_blocking`**：按 MUST NOT #3 禁止阻塞热路径。折中：
   显式独立 blocking 线程池（控制面设施，不是热路径），API 形状与 tokio 一致。
5. **Unix domain socket / `tokio::fs` 广度**：fs 只有 AsyncFile 基础操作；
   UDS 未见。优先级低，最后做。
6. **h3/QUIC**：quinn 集成已有（`MinissQuicRuntime`），缺口是上面 #64 的 sim
   静止性 bug 与多连接压力矩阵（TODO.md 未勾选项）。

## 问题二：bug 为何反复出现 + 验证流水线为何抓不住

`docs/review/defect-forensics-2026-10.md` 已对 45 个缺陷做了根因分类，结论稳定：

1. **P3 记账/所有权不对称（8 例，主因）**：资源的获取与释放分散在不同函数、
   不同文件、不同 completion 路径，靠约定而非类型维持配对。lease/typestate
   收敛方向正确，但**没有一个活体 oracle** 在每次 drain/park 边界断言
   "释放数 == 获取数 − 在途数"。
2. **P1 兄弟路径漂移（8 例）**：多后端 × 多 completion 路径各自演化。
3. **P2 未编译/未测 cfg 组合（6 例）**：`just check-backends` 已补编译半边，
   运行半边（Linux-epoll CI 腿）仍缺。
4. **为什么 shuffle/shuttle 类模拟抓不住**：这批缺陷**不是数据竞争**，而是
   单线程逻辑/所有权协议错误（退出谓词不可满足、遗弃注册零所有者、
   generation 回绕）。Loom/shuttle 建模的是并发交错，对此类结构性盲。
5. **P5 测试环境假象（8 例）**：flaky 重跑、泄漏进程污染基线、5 秒样本撑
   5% 主张。

### 形式化方法的判断（2026-11-11 业主裁定更新：不依赖 Java）
- **首选 `stateright`**：Rust 原生模型检查库，把 lease 四不变量 + 跨线程放弃
  路由（MUST #9）与 shutdown quiescence 协议写成 Rust 状态机并穷举不变量，
  可直接进 `cargo test`，零 Java 零新语言。次选 **Kani**（AWS CBMC 有界模型
  检查，直接验证 Rust 代码）。原 TLA+/TLC 方案因 Java 依赖降级为备选（Quint
  同理，TS 依赖）。只建模协议，不给整个 runtime 建模。
- **Verus：不建议**。成本极高，且 io_uring FFI/unsafe 重灾区恰好是它最弱的
  地方；类型系统已承担大部分（typestate lease）。
- **Aeneas：不适合**。它只覆盖 Rust 的纯安全顺序子集（无 unsafe、无
  async/并发、内部可变性受限、无 FFI）——而本库反复出事的恰是
  async + unsafe + io_uring FFI，全在子集外；纯函数区域（timer wheel 算术）
  又不是缺陷所在。
- **madsim 移植：不建议**。madsim 的模型是接管全局 reactor 的确定性单机模拟，
  与 thread-per-core shard 架构在哲学上冲突（它没有"shard 所有权"概念，
  而 bug 恰恰长在 shard 所有权上）。现有 shuffle-sim 保留，但补 oracle。
- **typestate 扩大适用范围（业主提问，裁定：做）**：forensics 第 10 项试点——
  readiness arm 注册改为 RAII/typestate guard（submit 返回 guard，Drop 即
  cancel-and-record），让遗弃注册不可表示，结构性灭绝 D24/#43 类；payload op
  保留 completion 作用域 lease。见 tasks/readiness-typestate-pilot.yaml。
- **sync 原语复用（业主裁定）**：不自研，facade 包装 monoio 生态 `local-sync`
  （!Send、waker-only、thread-per-core 专用）；最小完备集 = oneshot /
  mpsc::bounded / watch / Notify / Semaphore / Mutex / RwLock。
- **compat 范围（业主裁定）**：保持最小——`miniss::tokio::net` 类型原生 impl
  tokio::io 两 trait 即收口，不追 tokio 全表面。
- **spawn_blocking（业主裁定）**：显式控制面阻塞池，tokio 形状 API，独立任务卡，
  永不进热路径。

### 验证流水线修复顺序（预防力÷成本，与 forensics 推荐一致）
1. **活体资源收支不变量**（最高杠杆）：每后端对 descriptor lease、
   pending_ops、fd 计数做获取/释放计数，drain/park 边界断言收支方程，
   shutdown 全零；并入 `RuntimeTerminationSnapshot`。把 #40/#43 类从
   flaky 挂死变成同秒确定性失败。
2. **`assert_quiescent!` 宏 + 进程 fd 计数差**，进 `test-regular`：
   每个构造 runtime 的测试的强制最后一行。
3. **恢复 Linux-epoll CI 腿**（`git show 678a207:.github/workflows/ci.yml` 原样复活）。
4. **TLA+ 规范**：lease 协议 + shutdown 协议（见上），TLC 进 nightly。
5. 双后端差分测试架、故障注入 seam 泛化、取消路径覆盖 gate（第二梯队）。

## 执行顺序（本计划落地批次）
- 批次 0（本线程已完成）：`usize::MAX` 哨兵 → `Option<usize>`（src/grpc.rs）。
- 批次 1（委托）：`tasks/quic-sim-drain-findings-64.yaml` — 修 #64，回归文件
  正式入 `tests/` 作留驻 pin。
- 批次 2（委托）：`tasks/live-balance-invariants.yaml` — 流水线修复 1+2。
- 批次 3（委托，分期）：`tasks/tokio-compat-surface.yaml` — `tokio::sync`
  shard-local 原语先行，再做 `miniss::tokio` 门面与 tonic client 腿。
- 批次 4（本线程已完成）：stateright 协议模型（lease + shutdown），人工主导。
- 批次 5：tasks/readiness-typestate-pilot.yaml — readiness arm RAII guard 试点。
- 批次 6：控制面 spawn_blocking 阻塞池（任务卡待立）。

## Architecture audit（本计划自身）
本计划及批次 0 改动不新增共享可变状态、锁、原子计数器、runtime 创建或
跨核流量；`Option<usize>` 替换哨兵是纯类型层改动。后续批次各自在任务卡中
登记架构审计与涌现概念。

## 批次 3 进度（`tasks/tokio-compat-surface.yaml`）

### Phase 1 — shard-local sync 原语：**已交付**

- 新增公开模块 `src/sync.rs`（`pub mod sync;` + crate root 再导出
  `Mutex` / `MutexGuard` / `Notify` / `RwLock` / `RwLockReadGuard` /
  `RwLockWriteGuard` / `Semaphore`）。
- 最小完备集：`sync::oneshot`、`sync::mpsc::bounded`（仅 bounded）、
  `sync::watch`、`Notify`、`Semaphore`、`Mutex`、`RwLock` —— 全部 `!Send`，
  跨 shard 通信明确**不**在本模块（有界 inbox / `CoreMessage::StartTask`
  配方 / SPMR 槽位）。
- 来源：`oneshot` / `mpsc::bounded` / `Semaphore` 是 `local-sync` 0.1.1 的
  facade（业主裁定：复用经过验证的 crate）；`watch` / `Notify` 手写
  （任务卡授权）；`Mutex` / `RwLock` 手写（**`local-sync` 0.1.1 并不提供
  这两个**，与任务卡假设不同，已在 `DECISION_LOG.md` 2026-11-11 行记录）。
- 语义映射表位置：`src/sync.rs` 里每个原语自己的 `# Semantics mapping`
  小节（tokio 语义 → miniss 语义 → 等待/阻塞差异 → pin 测试名）。
- Pin：`tests/sync_primitives.rs`（39 个测试 + 编译期 `!Send` 断言），
  由确定性有界 driver `run_bounded` / `Probe` 驱动 —— 承诺被删掉时**失败**
  （`rc=101`），不挂死、不依赖 timeout、不依赖多跑几次。

已知缺口（本相位刻意不做，留给 phase 2/3 的真实调用方立项）：
`mpsc::Sender::try_send` / `capacity()` / `len()`、`Semaphore::acquire_many`、
`watch::Sender::send_modify`、`watch::Sender::borrow`。若 tonic/tower 腿需要，
优先查 `local-sync` 上游能力，再决定是否在本模块补。

### Phase 2 — 原生 `tokio::io` impl（无门面 namespace）：**已交付（业主裁定改形）**

业主裁定（2026-11-11，见 `DECISION_LOG.md` 同日两条）：`miniss::tokio` 门面形态
被否决——work-stealing vs thread-per-core 决定用户代码永远不可能照抄，目标是
「少做底层工作、少操心」，不是照抄 tokio。因此本相位只做一件事：把 `tokio::io`
的两个 trait 原生实现在**自家类型**上。

- `src/compat.rs`：`impl tokio::io::AsyncRead/AsyncWrite for AsyncTcpStream`
  （孤儿规则：外部 trait + 本地类型）。`poll_read` 先
  `ReadBuf::initialize_unfilled()` 再委托 `futures::io` 借式读家族并
  `advance(filled)`；`poll_shutdown` = `poll_close` = `shutdown(SHUT_WR)`；
  `is_write_vectored() = true`。**没有** wrapper newtype，也**没有**
  `miniss::tokio` namespace；`time`/`task`/`sync` 用 miniss 原名
  （`timer::sleep` / `timer::timeout` / `MultiCoreRuntime::spawn_local` /
  `rust_miniss::sync`）。
- 监听器/UDP 不做适配器：`tokio::io` 没有 listener/datagram trait 可实现；原生
  `AsyncTcpListener::accept` 与 `AsyncUdpSocket::{recv_from, send_to}` 已是
  async fn 形状，且 `AsyncUdpSocket` 本就 `Send + Sync`。
- 语义映射表位置：`src/compat.rs` 模块文档（tokio trait 语义 → miniss 类型语义
  → 等待/阻塞差异 → pin 测试名）+「用 miniss 名字」对照表；`sync` 的表沿用
  `src/sync.rs`（单一真相源）。
- Pin：`tests/tokio_io_native.rs`（13 个测试，全部 loopback + `timer::timeout`
  上界，无 `#[ignore]`；`assert_not_impl_any!(AsyncTcpStream: Send, Sync)`、
  `assert_impl_all!(AsyncUdpSocket: Send, Sync)`、`Unpin` 与双 trait 实现用编译
  期断言钉住）。变异实验：`poll_read` 丢掉 `advance`（0.07s，两处失败）、
  `is_write_vectored` 说谎（0.07s 失败）、`poll_shutdown` 退化成 flush
  （10.1s 被 peer 读超时抓住失败）——全部失败，无一次挂死。
- 编译期连带修复：`tests/tokio_compat_tests.rs` 里未使用的 futures ext import
  与 tokio ext import 造成 E0034 二义，删掉未使用的那行（1 行，零行为变化），
  已登记进任务卡 `allowed_files`。

**为什么 `AsyncTcpStream` 无需适配器**：它的借式读写本来就是 poll 形状，impl
逐字段转发到既有 shard-local 机制（descriptor lease、borrowed read/write
适配器、shard waker），零装箱零分配、无 unsafe。**被删除的适配器**：门面里
listener 的 `AcceptState`（监听器移进 armed accept future 再取回）与 UDP 的
`Rc<AsyncUdpSocket>` + 每方向一个 `RefCell<Option<Pin<Box<dyn Future>>>>`——
没有调用方，只有假设的消费者（MUST NOT #10），而且 `Rc` 包装把本来
`Send + Sync` 的 `AsyncUdpSocket` 变窄了。

### Phase 3 — tonic client 腿：**已交付**

端到端跑通：tonic client（unary + server-streaming + client-streaming + bidi）
对着 `MinissGrpcServer` 在 loopback 上完成，**全程没有 tokio runtime**（测试在
worker shard 线程上直接断言 `tokio::runtime::Handle::try_current()` 为空）。

```text
tonic::client::Grpc<MinissGrpcTransport>            (src/grpc.rs)
  └── MinissGrpcTransport: GrpcService<BoxBody>
        └── hyper::client::conn::http2::{SendRequest, Connection}
              ├── executor: MinissLocalHyperExecutor   (spawn_local，可接 !Send)
              └── I/O:      AsyncTcpStream             (phase 2 的 hyper/tokio io impl)
```

- **`MinissLocalHyperExecutor`（`src/hyper_rt.rs`）是新的第二个 executor 类型，
  不是改 `MinissHyperExecutor`**：rustc 一致性不允许同一类型上同时存在
  `impl<F: Future + Send> Executor<F>` 与 `impl<F: Future> Executor<F>`，而
  hyper 的 h2 **client** 连接任务把 I/O 装在自己体内（server 的 per-stream 任务
  不持有 stream，所以服务端原来的 executor 够用），配上 `!Send` 的
  `AsyncTcpStream` 就是 `!Send`，`spawn_local` 是它唯一合法的家。
  读卖失败只记 error 日志，没有 fallback 传输通道（没有合法的去处，不能谎报）。
- **没有用到任何 `tonic::transport` 零件**：`Endpoint::connect_with_connector`
  要求 `C::Response: Read + Write + **Send**`、`C::Future: Send`，`!Send` 的
  shard-local stream 无法满足；`Channel` 还自带 Send+Sync 句柄与后台重连/均衡。
  只实现 `tonic::client::GrpcService` 一个 seam，hyper 传手的 bound 是
  `Read + Write + Unpin`（无 Send）。
- **URI 补全在这里做**：tonic 无 origin 路径（`Grpc::new`，也是生成代码
  `Client::new` 用的）留相对 URI，hyper h2 要 `:authority`，所以 transport 用自己
  dial 的 endpoint 补上 scheme+authority —— 生成代码 `EchoClient::new(transport)`
  不需要 `with_origin`。
- **connect 有界**：`timer::timeout` 包住「TCP connect + h2 handshake」，超时返
  `ConnectTimeout`，不用 `block_on`/`spawn_blocking`。transport 是 `Clone` 但
  **`!Send`**（与 `AsyncTcpStream` 同一个 `PhantomData<Rc<()>>` 标记）：连接任务
  存在创建它的 shard 上，在控制面调 `connect` 直接返回 `NotOnWorkerShard`，
  不假装可用。
- **服务端补了三种流式方法**才能有东西可调：`Echo` trait 的
  `echo_expand` / `echo_collect` / `echo_chat`（默认实现，老的 unary-only 实现
  照样编译），内部用的就是 tonic 生成代码那套
  `ServerStreamingService` / `ClientStreamingService` / `StreamingService` trait
  （本仓不做 `protoc` codegen，形状才是契约）。
- 语义映射表位置：`MinissGrpcTransport`（`src/grpc.rs`）与
  `MinissLocalHyperExecutor`（`src/hyper_rt.rs`）的文档注释；
  `docs/grpc-compatibility.md` 的「The client leg」节有一份汇总表。
- Pin：`tests/tonic_grpc_client.rs`（12 个测试，全部 loopback + 有界等待，无
  `#[ignore]`）：unary、三种流式、8 路并发共享一条连接、多核、客户端与服务端
  分属两个 runtime、控制面拒接、连接拒绝错误映射、连接超时、UNIMPLEMENTED
  状态映射、`!Send`/`Clone` 编译期断言。
- 变异实验（4 个全部**失败**，无一次挂死）：去掉连接任务的 `spawn_local` →
  0.03s 报 `poll_ready: channel closed`；去掉 connect 的 `timer::timeout` →
  20s 在会话上界失败（不是挂死）；去掉 URI 补全 → 0.03s 报 h2 protocol error；
  去掉服务端 `/EchoExpand` 分支 → 0.03s 报错；去掉 `NotOnWorkerShard` 前置检查 →
  0.02s 失败。
- 仍不在范围内（已在 `docs/grpc-compatibility.md` 明写）：
  `tonic::transport` 的 `Endpoint`/`Channel`/连接器、`tokio-rustls` 的
  gRPC-over-TLS、DNS、重试/对冲、负载均衡。

### 观察项（本相位发现，未处置）

- `tests/quic_shutdown_props.rs::guard_drop_reports_drain_outcome` 在一次完整
  `just check` 里失败过一次（`connection not accepted`，随后
  `drop-path drain outcome not published within the bound`，10.17s 触 bound），
  之后单跑 4 次、把本相位改动整体回退后单跑、以及第二次完整 `just check`
  均通过。本相位代码与 QUIC 路径无因果链接，故记为**负载敏感 flake，
  未复现、未处置**：按 MUST NOT #9 应由该用例归属批次写单跑确定性机制探针
  并留驻，而不是靠重跑或抬 timeout（本次既未抬 timeout 也未跳过）。
- **复发记录（2026-11-11，phase 2 改形批次的全量验证）：** 同一用例在完整
  `just test-regular` 中 **2/3 次失败**（10.16s / 10.15s 触 bound；先出现 core
  线程 `connection not accepted`，随后 drain outcome 未发布），单跑 3/3 通过。
  把本批次的两处源文件改动（`src/compat.rs`、`tests/tokio_compat_tests.rs`）
  stash 掉后同一全量跑 1 次通过——这条对照只能说明**不是本 diff 引入**，不能
  说明 flake 消失。结论：findings #66 记录的「一次性」不成立，该用例在**全量
  负载**下可复现。因果面核对：QUIC 走 `quinn::AsyncUdpSocket`（`src/quic.rs`
  自己的 `MinissUdpSocket`），不经过 `rust_miniss::net::AsyncTcpStream`，且
  `tokio_io_native` 二进制按字母序在 QUIC 用例之后运行。findings #66 需要一条
  附记，但 `docs/review/runtime-safety-findings.md` 不在本批次 allowed_files
  内，交由 findings 归属线程登记。
- **新观察（2026-11-11，同批次全量 `just test-regular` 首跑）：**
  `tests/metrics_aggregation.rs::aggregation_is_the_arithmetic_fold_of_every_shard`
  在 `tests/metrics_aggregation.rs:153` 失败一次（`left: 0, right: 4`：shard 1
  的 `miniss_tasks_spawned_total` 读到 0，而该 shard 的 4 个任务都已 ack）。
  单跑 6/6 通过，其后两次全量通过。同样不是本 diff 触发（metrics 路径未触碰，
  该二进制按字母序在 `tokio_io_native` 之前运行）。按 MUST NOT #9 需要归属
  批次写确定性单跑探针（候选方向：SPMR 槽位在任务 ack 与 exporter 读取之间的
  发布可见性，参见 findings #63），不得以「重跑通过」结案。


## 批次 4 进度（stateright 协议模型）：**已交付**

- `tests/stateright_models.rs`（`stateright-models` feature，默认不编译；
  `just model-check` = `cargo test --test stateright_models --features
  stateright-models --release -- --test-threads=1`，Tier 3，不进 `just fast`）。
- 两个协议模型：`LeaseModel`（lease.rs + readiness.rs 的四条不变量 + MUST #9
  跨线程放弃路由；设计开关 `tag_terminal` / `confirm_before_release` /
  `route_on_foreign_drop` / `count_route_failure`）与 `ShutdownModel`
  （finding #50 协议层：join 不得与在途 abandon 竞速；`join_flushes_routes` /
  `foreign_drop_routes`）。
- 设计配置 GREEN：lease 29 unique states / depth 9；shutdown 9 / depth 5。
  变异矩阵全部按名抓住：tag→I3、confirm→I2、count→I5、route→I4、
  join→S1、foreign_drop→S1。`just fast` rc=0（模型不在默认构建内）。
- 决策与推翻条件：`docs/DECISION_LOG.md` 2026-11-12 批次 4 条目。
