# 混沌套件（Linux/io_uring 腿）

业主裁定（2026-11-08）：eBPF/内核级手段构造混沌工程。落地分两层——

## 故障注入原语

| 原语 | 工具 | 能注入什么 | 状态 |
|---|---|---|---|
| **网络损伤** | `tc netem`（lo） | delay/抖动/丢包/reorder/partition——与 sim 腿 `SimFaultSchedule` 语义对齐 | ✅ 实测可用（需 sudo） |
| **shard 冻结** | busy-spin poll（用户态） | 单核事件循环停止处理 inbox/timers/shutdown 长达任意时长 | ✅ `tests/chaos_shard_freeze.rs` |
| **单线程冻结** | ptrace SEIZE/INTERRUPT（SIGSTOP 是进程级，冻不了单线程） | 真冻结一个 worker 线程 | 📋 待做 |
| **syscall 拒绝/延迟** | BPF LSM / BPF_MODIFY_RETURN（需要 libbpf C 组件；bpftrace 只能观察不能注入） | io_uring_enter 返回 EINTR/partial、fd 操作失败 | 📋 待做 |
| **CPU 饥饿** | cgroup v2 `cpu.max` / taskset | shard 被节流、核间竞争 | 📋 待做 |
| **EINTR 风暴** | 信号轰炸 | syscall 提前返回 | 📋 待做 |

## Oracle 设计原则（实验 A 的教训）

混沌条件下**禁止用固定时间 bound 当断言**（netem 10ms 下 drain 10.49s 完成，
固定 bound 必红）。混沌 oracle 只有两件事：

1. **事件最终完成**（有界等待的 bound 按"正常 bound × 混沌因子"参数化）；
2. **事后账本清零**（`termination_snapshot`：timer=0、pending_ops=0、
   leases_held=0——QuiescenceGuard 的断言族）。

任何在混沌中出现的"固定 bound 失败但事件最终完成"应理解为 bound 参数问题；
固定 bound 失败且事件**不**完成才是缺陷。

## 运行

```bash
just chaos-netem            # netem 10ms + 1% loss 下的 QUIC 关停/生命周期腿
just chaos-netem 1ms 0%     # 自定义损伤参数（delay loss）
just chaos-freeze           # 5s shard 冻结探针（交付语义 + 有界关停 + 账本清零）

# 等价直接调用（just 配方是一行转发）：
./scripts/chaos/netem.sh 10ms 1% [测试名过滤词...]   # netem 生命周期在此脚本；qdisc 由 trap 保证清理（测试失败/Ctrl-C 也会移除）
./scripts/chaos/run_freeze.sh
```

前置（VM 运行、VM 内 tc/sudo 免密）由 `scripts/lib/vm.sh` 统一检查，缺失时
给出可执行的修复提示；VM 路径映射与 cargo 调度也在该文件，不在配方里内联。

## 已发现的混沌产出

- finding #52：`guard_drop_reports_drain_outcome` 的固定 bound 在真实网络
  损伤下被顶破（drain 最终完成，非泄漏）→ oracle 原则确立。
- finding #53：`MultiCoreRuntime::join` 无有界变体——shard 被冻结时
  `shutdown_with_timeout` 有界返回但 `join` 无界等待（`tests/
  chaos_shard_freeze.rs` 确定性构造）。修复方向：`join_with_timeout`。
