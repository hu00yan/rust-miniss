# eBPF 观测包（Linux / io_uring 优先）

业主裁定（2026-11-08）：验证环境 **Linux 优先，io_uring 是第一后端**；内核侧
证据用 eBPF 捕获——Rust 探针（`tests/*_probe.rs`）观测的是**构造出来的机制**，
eBPF 观测的是**真实运行中内核半边的行为**（提交/完成延迟、唤醒路径、opcode
分布），两者互补不可替代。

## 运行环境

OrbStack Ubuntu VM（`orb run -m ubuntu`，`scripts/lib/vm.sh` 统一封装路径与
执行），内核 7.x，仓库经 `/mnt/mac` 挂载。bpftrace 需 root（VM 内 `sudo`
免密）。缺前置时入口脚本会给出对应安装提示（如 `sudo apt-get install -y
bpftrace`）。

```bash
just obs-ebpf                        # 环境自检：orb/VM/bpftrace/sudo 前置 + 可用 io_uring tracepoint 列表
just obs-ebpf io_uring_enter.bt 10   # 在 VM 内 sudo 跑指定脚本 10 秒（timeout 到点收尾）
./scripts/ebpf/run.sh io_uring_enter.bt 10   # 等价直接调用（just 配方是一行转发）
```

脚本名按裸名解析到 `scripts/ebpf/` 下；也可传仓库相对或绝对路径。入口逻辑
（前置检查、路径解析、执行）在 `scripts/ebpf/run.sh`。

## 脚本与用途

| 脚本 | 捕获 | 回答什么问题 |
|---|---|---|
| `io_uring_enter.bt` | `io_uring_enter` 系统调用的延迟直方图 + 调用计数 | submit_and_wait/park 的真实内核等待时长（对照 P5 的 park 策略） |
| `shard_wake_latency.bt` | `miniss-core-*` 线程的唤醒→上 CPU 延迟直方图 + 睡眠时长分布 | 通知/park/唤醒路径的真实行为（准入 ACK、timer 路由唤醒都走这里） |
| `io_uring_opcode.bt` | 按 opcode 统计提交的 SQE（需内核 `io_uring:io_uring_submit_sqe` tracepoint） | I/O 操作分布；若 VM 内核未编入该 tracepoint，用 `just obs-ebpf` 的自检确认后跳过 |
| `io_uring_completion_timeline.bt <comm>` | 单个线程的 io_uring 提交 / arm-poll / task-work（normal 与 DEFER_TASKRUN local work）/ CQE 投递时间线（微秒时间戳 + 返回值） | 完成投递到底走哪条内核路径、CQE 何时入队；定位 DEFER_TASKRUN × multishot recv 的"看似丢完成"（实际是测试侧 pop 丢弃，见 `docs/review/runtime-safety-findings.md` 2026-12-25 条） |

## 与 Rust 探针的分工

- 机制已知、可在用户态构造 → Rust 探针（`tests/timer_residual_probe.rs`、
  `tests/spawn_delivery_probe.rs` 的形状：隔离机制 + 确定性前置 + 单次判定 + 留驻回归钉）。
- 机制未知、或证据在内核侧（syscall 时序、调度、opcode）→ 本目录的 eBPF 脚本。
- 疑难问题先 Rust 探针定位机制，再按需上 eBPF 验证内核行为；不要跳过构造直接
  "多跑几次看 eBPF 抓什么"。
