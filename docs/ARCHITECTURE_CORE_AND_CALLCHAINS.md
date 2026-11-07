# Miniss 核心架构、调用链路与设计商榷备忘录

> 本文档整理于 `feat/scheme-c-rent-unification` 分支基线（已完成 Scheme C 统一租约收敛、UDP 描述符加固与文件 I/O 修复）。
> 记录主要结构体、I/O 控制流链路，并系统梳理当前架构中值得商榷的技术债与后续演进路线。

---

## 一、 核心结构体与所有权关系

```mermaid
classDiagram
    class Runtime {
        +LocalExecutor executor
        +IoState io_state
        +block_on()
        +spawn()
    }
    class CpuCore {
        +usize core_id
        +RefCell~IoState~ io_state
        +RefCell~TimerWheel~ timers
    }
    class TaskKey {
        +u16 runtime_generation
        +u16 shard
        +u16 slot
        +u16 generation
    }
    class Buffer {
        +ManuallyDrop~Vec~u8~~ inner
        +usize offset
        +usize max_publish_len
    }
    class RegisteredDescriptor {
        +Arc~OwnedFd~ fd
        +descriptor_lease()
    }
    class DescriptorLease {
        +Arc~OwnedFd~ fd
        +RawFd as_raw_fd()
    }
    class IoFuture {
        +IoToken token
        +TaskId task_id
        +bool completed
    }
    class UringBackend {
        +IoUring ring
        +Slab pending_ops
        +Vec descriptor_leases
    }
    class MioBackend {
        +Poll poll
        +ThreadPool thread_pool
        +Vec descriptor_leases
        +SyncSender completed_tx
    }

    Runtime --> CpuCore : TLS 绑定
    Runtime --> TaskKey : 调度标识
    RegisteredDescriptor --> DescriptorLease : 派生飞行期租约
    IoFuture --> UringBackend : Linux 提交
    IoFuture --> MioBackend : macOS/Fallback 提交
```

### 1. 任务与调度（Task & Waker）
* **[`TaskKey`](file:///Users/huyan00/mycode/rust-miniss/src/waker.rs#L29-L35)**:
  `64-bit` 复合结构：
  - `runtime_generation: u16`: 运行时世代号（全局递增，用于防止跨 Runtime 实例的任务混淆）；
  - `shard: u16`: 物理 CPU 核心 / Shard 编号；
  - `slot: u16`: 任务在 `TaskArena` 中的槽位索引；
  - `generation: u16`: 该槽位的复用世代号（防止 ABA）。
* **[`Task`](file:///Users/huyan00/mycode/rust-miniss/src/task.rs)** / **`TaskArena`**:
  单核本地的任务数组池。每个 Task 持有用户的顶层 `Future`。
* **`MinissWaker`**:
  将 `TaskId` 编码为标准 `std::task::Waker`，唤醒时将 `TaskId` 推入分片本地的 `ReadyQueue`（无锁 `ArrayQueue`）。

### 2. 内存与租约（Buffer & Lease）
* **[`Buffer`](file:///Users/huyan00/mycode/rust-miniss/src/buffer.rs#L20-L25)**:
  - `inner: ManuallyDrop<Vec<u8>>`: 物理连续内存；
  - `offset: usize`: 硬件对齐偏移（针对 Direct I/O 扇区/页对齐）；
  - `max_publish_len: usize`: 允许向上暴露的最大有效长度；
  - 析构时自动通过 `BUFFER_POOL` 回收到线程本地池（容量上限 256，单 Buffer 最大 64KB），零跨核争用。
* **[`RentBuffer`](file:///Users/huyan00/mycode/rust-miniss/src/buffer.rs#L31-L34)**:
  多态 Trait（`Into<Buffer> + From<Buffer>`），`Buffer`、`Vec<u8>`、`Box<[u8]>` 及 `RentLease<B, Unsubmitted>` 均实现了该 Trait。
* **[`DescriptorLease<State>`](file:///Users/huyan00/mycode/rust-miniss/src/lease.rs#L637-L642)**:
  - `RegisteredDescriptor` (`State = DescriptorOpen`): 顶层连接/文件句柄持有，表示空闲可提交；
  - `DescriptorLease` (`State = DescriptorInFlight`): 提交给驱动后由底层持有，内部持 `Arc<OwnedFd>`，即使上层 Socket 在读写中途被 Drop，底层的 OS 文件描述符依然保持开启，直到 CQE/完成事件返回才释放，彻底杜绝操作系统 FD 编号被内核立刻复用导致的 ABA 串门漏洞。

---

## 二、 核心控制流调用链（End-to-End Call Chains）

### 1. TCP 接收调用链（`read_rent`）

```mermaid
sequenceDiagram
    autonumber
    actor User as 用户协程
    participant Stream as AsyncTcpStream
    participant Backend as IoBackend (uring / mio)
    participant Future as IoFuture
    participant Kernel as OS Kernel / io_uring

    User->>Stream: read_rent(buffer: T)
    Note over Stream: 所有权转入（By-Value）
    alt Linux io_uring (Multishot Recv)
        Stream->>Backend: pop_multishot_recv_result(arm_token)
        alt 队列已有就绪 CQE 数据
            Backend-->>Stream: 返回已就绪 Buffer
            Stream-->>User: Ok((n, T::from(buf)))
        else 队列为空
            Stream->>Future: IoFuture::multishot_recv(arm_token)
            Future-->>User: Pending
            Kernel-->>Backend: 内核触发 CQE (MORE 标志)
            Backend->>Future: 唤醒任务 Waker
            User->>Future: re-poll -> 取出数据
            Stream-->>User: Ok((n, T::from(buf)))
        end
    else 普通单次 ReadRent / mio readiness
        Stream->>Stream: 非阻塞 try_read(fd, buffer)
        alt 立即成功 (EAGAIN 未命中)
            Stream-->>User: Ok((n, T::from(buffer)))
        else 遇到 WouldBlock
            Stream->>Backend: submit_with_descriptor(Op::ReadRent, desc_lease)
            Backend->>Kernel: 投递 RECV SQE 或 注册 epoll/kqueue Interest
            Stream->>Future: IoFuture::new(token)
            Future-->>User: Pending
            Kernel-->>Backend: CQE 返回 / 可读通知
            Backend->>Future: 存入 Completed 结果并 wake()
            User->>Future: poll -> Ok(CompletionKind::ReadRent)
            Stream-->>User: Ok((n, T::from(buffer)))
        end
    end
```

### 2. TCP 发送调用链（`write_rent`）
1. `User` 调用 `stream.write_rent(data: T)`。
2. **Fast Path**：首先在当前工作线程直接尝试同步非阻塞调用 `libc::write`（`try_write`）。绝大多数小包在此处即可直接写满套接字缓冲区并返回，耗时仅几纳秒，**完全不进驱动队列、不分配 SQE、不进事件循环**。
3. **Slow Path**（返回 `EAGAIN`）：
   - 打包成 `Op::WriteRent { fd, data: Buffer }`；
   - 提取 `self.descriptor_lease()`，调用 `submit_with_descriptor` 放入驱动；
   - 创建并 `await IoFuture::new(token)`；
   - 内核完成写操作后唤醒任务，驱动归还 `data: Buffer` 并包装回 `T`。

### 3. UDP 收发包调用链（`recv_from` / `send_to_rent`）
* **接收（`recv_from_rent`）**：
  1. 调用方传入 `buffer: T`；
  2. 生成 `Op::UdpRecv { fd, buffer: raw }`，并挂载 `self.descriptor_lease()`；
  3. Linux uring 路径下直接投递 `IORING_OP_RECVMSG`；mio 路径下注册 `READABLE` 事件；
  4. 完成后返回 `(bytes_read, SocketAddr, T)`。
* **发送（`send_to_rent`）**：
  1. 类似 TCP，持 `DescriptorLease` 提交 `Op::UdpSend { fd, data, addr }`；
  2. 保证了在高频并发丢包/重启场景下，UDP 描述符不会在 Future 被取消时被底层悬空释放。

### 4. 文件定位读写调用链（`read_at` / `write_rent_at`）

```mermaid
flowchart TD
    A["AsyncFile::read_rent_at(offset, buffer)"] --> B{"底层平台 / 驱动类型"}
    B -->|Linux io_uring| C["Op::ReadFile 构造"]
    C --> D["构建 IORING_OP_READV / READ_FIXED SQE"]
    D --> E["内核异步 I/O (无需辅助线程)"]
    E --> F["CQE 到达 -> 唤醒任务 -> 归还原 Buffer"]

    B -->|macOS / epoll| G["Op::ReadFile 提交至 mio"]
    G --> H["MioBackend 放入本地 thread_pool"]
    H --> I["工作线程 borrow_file(fd_copy)"]
    I --> J["buffer.prepare_for_safe_read()"]
    J --> K["libc::pread(fd, buffer + offset)"]
    K --> L["completed_tx.send(token, res) + waker.wake()"]
    L --> M["主线程 park/drain 收到事件 -> 唤醒用户任务"]
```

---

## 三、 架构设计深度商榷（Technical Debts & Debatable Points）

趁目前全局缓存与逻辑链路清晰，记录以下几个核心商榷点，作为后续架构减负的依据：

### 1. `TaskKey` 中 `runtime_generation: u16` 是否冗余？
* **现状**：
  `TaskKey` 占了完整的 64 位（4 个 `u16`），第 1 个 16 位是原子全局累加的 `runtime_generation`。
* **商榷理由**：
  - 根据 **Architecture Contract MUST #2**：“进程启动时每个物理核创建唯一确定的 local runtime，严禁在请求/连接处理路径动态创建 runtime”；
  - 在生产环境中，一个 Worker 进程在其生命周期内 **只初始化一次 Runtime**。
  - `runtime_generation` 的唯一作用是为了满足某些在单个线程内反复 `Runtime::new()` 然后 `drop()` 的单元测试，防止旧任务残留；
  - **结论**：在生产形态下，这 16 位是完全冗余的开销。未来可精简为 `(shard: u8, slot: u24, generation: u32)` 或更平整的 64 位位域，增加槽位数量与单槽位复用上限。

### 2. 独立隔离区（`SHARD_BUFFER_QUARANTINE`）是否是“平行概念”？
* **现状**：
  `lease.rs` 中设计了独立的 `SHARD_BUFFER_QUARANTINE`，其初衷是“一旦 Future 提前 Drop，把未完成的 Buffer 丢进隔离区，等 terminal CQE 到了再回收”。
* **商榷理由**：
  - 实际上，不管是 `io_uring` 还是 `mio`，驱动内部的 `pending_ops: Slab` 表在 CQE/任务完成前**本来就持有该 Buffer 的内存所有权**；
  - Future 丢弃时，驱动只需将该 Slot 标记为 `Discarded`，待内核完成时直接将 Buffer 退回 `BUFFER_POOL` 即可；
  - 外置一套平行隔离区池（还带 `confirm_terminal_token` 等未打通代码），属于抽象割裂，增加了双重簿记开销。
* **2026-11-07 更新（接入完成，割裂仍在）**：
  - “未打通”已解决：slot 释放点（`clear_slot`/`take_discarded`/`cancel_and_discard`
    的三个立即回收分支）调用 `confirm_terminal_token`，工作循环在每个 completion
    边界调用 `reclaim_*_quarantine`（空隔离区时零开销）；无 token 的被弃租约按
    文档约定只在 shutdown drain（`confirm_all_terminal`）释放。公开 API 用户
    在途丢弃 `RentLease`/带 token 的 `DescriptorLease` 不再永久泄漏。
  - “平行账本”批评依然成立：生产热路径的 Buffer 所有权走
    `Op → Slab → CompletionKind`，隔离区只服务公开 API 的 RentLease 纪律层。
    Phase 4 的合并提案保持不变——届时本条确认/回收接线应一并拆除。

### 3. 多层世代（Generational Token）的真正边界在哪里？
* **现状**：
  `IoToken`、`MioBackend` 的 slot 表、`TaskArena` 都实现了复杂的世代校验与 `u16::MAX` 耗尽退役机制。
* **商榷理由**：
  - 如果一个资源在物理上**“只要内核没返回完成就不允许回收 Slot”**，那么只要驱动严格执行该契约，该 Slot 就不可能在在途期间被分配给他人；
  - 只有在“外部持有过期 Token、延后发来 Waker/Cancel”时，世代校验才有防守价值。当前的部分实现层层设防，带来了不必要的比较指令开销。

### 4. mio 池完成的 O(n²) 排水（2026-11-07 登记）
* **现状**：
  `MioBackend::drain_pool_completions` 对每个线程池完成项做
  `descriptor_lease_tokens.iter().position(...)` 线性扫描（`src/io/mio_poll.rs`），
  n 个在途文件/flush 操作时排水为 O(n²)。
* **影响面**：
  仅 readiness fallback 后端（macOS/kqueue、无 io_uring 的 Linux）；数据面主路径
  （io_uring）不受影响。文件 I/O 深队列场景（QD 数百）下可观测。
* **收敛方向**：
  维护一张 shard-local `token_id → slot` 映射（与既有 `active_mio_slots` 同型），
  submit 时插入、recycle 时移除；或给 flush/file 轮次的 token 建立直接索引。

---

## 四、 路线图与后续规划（Roadmap）

为了保证生产严肃性，避免无休止的疲劳重构，制定如下推进节奏：

| 阶段 | 任务目标 | 核心准则 | 状态 |
| :--- | :--- | :--- | :--- |
| **Phase 1 (Done)** | 顺序 I/O 修复、UDP 描述符防 ABA 加固、消灭 `*_lease` 双轨 API，落地 Scheme C | 保持所有权安全，消除形式主义合规，全套门禁与混沌测试 100% 绿灯 | **已完成（`feat/scheme-c-rent-unification`）** |
| **Phase 2 (Next)** | 主线合并与版本封锁 | 将当前验证稳固的 Scheme C 分支变基合入 `main`，固化基线，不再做即兴修改 | **准备就绪** |
| **Phase 3** | Tokio 生态兼容层（Tonic / Tower 支持） | 引入适配层，使 Miniss 的无锁 thread-per-core 运行时能够无缝承载标准 Tonic gRPC 与 Tower 中间件生态 | **已落地（`src/grpc.rs`，零 unsafe impl，ShardLocal 桥接）** |
| **Phase 4 (Future)** | 架构减负（Slab Detention 纯单核真理模型） | 在独立分支推演，消除独立隔离池平行账本，简化 `TaskKey` 布局与多余版本号 | **留待后续** |
