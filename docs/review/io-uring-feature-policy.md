# io_uring 特性开关的决策框架

> 2026-10-29。回答一个问题:**一个 io_uring 特性,是查资料就确定打开,还是必须轻量测试后再打开?**
> 结论先行:**资料定先验与排序,同机 A/B 定决策——两步都要,且已有一次反例证明只靠资料会翻车。**

## 为什么不能只靠资料

`DEFER_TASKRUN` 在文献里是"推荐模式"(arXiv 2512.04859 明确这么说),但我们的实测:
- OrbStack 内核 7.2.12:开启后吞吐 40 万 → 2.6-2.8 万(≈-94%),伴随超时;
- 另一台内核:`No suitable IO backend available`,setup 直接失败。

同一个 flag,资料说好,两台机器两种死法。原因:taskrun 语义依赖内核调度行为,
不同内核/虚拟化下表现完全不同。**任何 setup flag 的默认值都必须来自目标运行
环境的 A/B,资料只决定"值得花测试预算"的排序。**

## 两类特性,两条流程

### A 类:setup flag(不用写代码,只改 ring 创建参数)

流程:资料筛选 → `just bench-uring-flags` 同机配对 A/B(机制计数器齐全)→
默认值 + 失败回退。半天的测试量。

### B 类:需要实现代码的特性(multishot recv / buf_ring / fixed file / send_zc)

资料决定"做不做、先做谁"(收益先验 + 实现复杂度),实现时必须带 `MINISS_URING_*`
布尔开关(默认关),然后走 A 类的同一套 A/B 决定"是否进默认"。

## 现有证据与当前决策(2026-10)

| 特性 | 类型 | 资料先验 | 我们的实测 | 当前决策 |
|---|---|---|---|---|
| `COOP_TASKRUN` | A | — | +12.0% RPS / p99 6.70→5.24ms(2026-07);生产默认 A/B 配对中位 +3.34% | **默认开**,失败自动回退 |
| `SINGLE_ISSUER` | A | — | 比 COOP 差(+8.3% vs +12.0%) | 关;仅作 DEFER_TASKRUN 的前置再评估 |
| `DEFER_TASKRUN` | A | arXiv:推荐模式 | OrbStack 上 -94%;另一内核 setup 失败 | **开关保留,默认关**;在干净内核(gcloud 6.18+)重测后重定 |
| `SQPOLL` | A | arXiv:单线程存储 +32%,但 ~30µs 唤醒延迟 | OrbStack 800 连接 p99 优于 baseline,尾延迟仍不及 monoio/compio | **开关保留,不是拒绝**——见下方重新定性 |
| multishot recv | B | arXiv:小消息下最高效 | 未实现 | **下一个实现目标**,对标 compio `sys/op/multishot/iour.rs` |
| provided buf_ring | B | 注册类对存储 +11%(固定 buffer 单独 4-6%) | 未实现 | multishot recv 之后;对标 compio `sys/buffer_pool/iour.rs`(5.19+ 硬要求) |
| fixed file | B | 单独 4-6% | 未实现 | 低优先;若做,buf_ring 一起(共享注册路径) |
| `SEND_ZC` | B | 小消息(<1KiB)下比普通 send 更差 | 未实现 | **搁置**;22 字节 echo 负载明确吃亏 |

## SQPOLL 重新定性(2026-10-29,用户决定)

此前记录把 SQPOLL 当作"拒绝"是不准确的。正确定性是:**已实现、有布尔开关
(`MINISS_URING_SQPOLL`)、未在目标类硬件上验证**。关键约束是内核收割线程容量:
每个开启 SQPOLL 的 ring 占一个专属内核线程,10 核机器开 10 个 ring 就要用掉
全部核的一半预算,继续开会性能暴跌——这是"用一部分换另一部分"的交换,不是
纯收益。解决路径(未实现):`IORING_SETUP_ATTACH_WQ`(内核 5.6+)可让多个
ring 共享一个 SQPOLL 线程池,大核数机器上若启用 SQPOLL 应连它一起评估。

## B 类特性的内核源码定论(2026-10-29,torvalds/master io_uring/net.c + kbuf.c)

不依赖跑分,内核实现直接给出三个确定结论:

1. **multishot recv 与 provided buffer ring 是一个原子特性,不可拆分。**
   `io_recvmsg_prep()` 对 `IORING_RECV_MULTISHOT` 强制要求
   `REQ_F_BUFFER_SELECT`,否则 prep 阶段直接 `-EINVAL`——没有 buf ring,
   multishot recv 无法存在。实现顺序从"先 recv 后 buf_ring"改为
   **单分支原子交付**(`feat/multishot-recv-buf-ring`)。
2. **机制收益确定:每请求对 op 数 2 → ~1。** 单发 recv 每次完整走
   submit → io_recv → CQE;multishot 在 `io_recv()` 内 `retry_multishot`
   循环:每轮从 buffer group 重新选 buffer、`io_req_post_cqe()` 直接
   post CQE,不重走 SQE 提交(arm 一次收 N 次)。echo 场景每请求对
   原本 1 recv + 1 send 两个 op,recv 并入长驻 arm 后 ≈1.x 个。
   端到端 RPS/p99 增益取决于 op 开销占比,这一层必须真机 A/B——但
   eBPF 计数(io_uring_submit_sqe tracepoint 按 opcode 计数)可以先于
   任何性能数字验证"op 减半"确实发生。
3. **buf ring 选择成本 O(1) 零分配**:`io_ring_buffer_select()` 是掩码
   索引弹出 + acquire 读生产者尾,无内核分配(legacy ProvideBuffers 是
   链表 + 每 buffer kmalloc);`IOU_PBUF_RING_INC`(6.14+)支持部分消费,
   小请求不再整块占用 4KiB buffer——正对 22 字节 echo 负载的内存放大问题。
4. **术语修正**:此前文档把两类注册混称"registered buffer"。我们的 recv
   路径需要的是 **PBUF_RING(provided buffer ring,5.19+)**;而
   `IORING_REGISTER_BUFFERS`(REGISTERED 固定数据 buffer,READ_FIXED/
   WRITE_FIXED,5.1+)是另一个东西,arXiv 的"+11% 存储"是后者的数据,
   与 recv 路径无关,引用时要分开。recvzc 存在但强制 multishot 且依赖
   网卡 zcrx 基础设施(`io_zcrx_ifq`),不适用,维持搁置。

## setup flag 的内核级冲突矩阵(2026-10-29 起由代码强制;2026-10-31 起由
## src/io/uring_features.rs 的 CONSTRAINT_TABLE 取代——SQPOLL⊕COOP 为本次
## 新核实出的内核 -EINVAL 对,"内核清除 SQPOLL ring 的 SINGLE_ISSUER"更正为
## 非约束,见下方"三态特性开关"一节)

"全打开"在 io_uring 是不可能的——部分 flag 互斥,内核直接拒绝整个 ring。
`src/io/uring.rs` 的 `resolve_taskrun_flags()` 现在持有这张表,非法组合自动
落到最近合法子集并 warn,而不是起不来或静默错配:

| 组合 | 内核语义 | 运行时处理 |
|---|---|---|
| COOP_TASKRUN + DEFER_TASKRUN | 互斥(两种 taskrun 模式) | DEFER 胜出,自动去 COOP |
| DEFER_TASKRUN 无 SINGLE_ISSUER | EINVAL(硬性前置) | 自动补 SINGLE_ISSUER |
| SQPOLL + DEFER_TASKRUN | 内核拒绝 | 忽略 DEFER,warn,SQPOLL 照跑 |
| 其余组合 | 自由组合 | 一开关一实验 |

`just bench-uring-flags` 的默认 flagset 已包含 `defer_pair`(SINGLE_ISSUER+
DEFER_TASKRUN)这一合法组合;gcloud 干净内核上的重测结果将决定 DEFER 是否
进默认(OrbStack 数据不作数,见下节)。

## Photon 案例:生产级 C++ 代码库的默认层级(2026-10-31,源码核实 HEAD 5641e27)

PhotonLibOS(字节跳动,io_uring 里程最长的生产代码库之一)的默认集回答了
"该开什么"的问题——它的层级不是对 io_uring 的热情,而是**对用户的一道纪律**:

- **io_uring 本身双重门控**(构建 flag + 显式 init),**epoll 仍是默认引擎**;
- **自动开启的只有两类**:内核版本门控、省 syscall、语义不可见——
  COOP_TASKRUN(≥5.19 自动)与 fixed-file 注册(≥5.5 自动,稀疏表 10000);
- **一切改变时序或线程行为的都是显式 opt-in**:SQPOLL(flag,SQ_AFF 被硬禁,
  COOP 冲突见其 issue #803)、IOPOLL、send_zc(独立 socket flavor);
- **DEFER_TASKRUN 从不请求**——代码里只作为 EINVAL 时剥离的对象出现,
  与我们的 -94% 实测互证;
- **registered buffers 与 buffer ring 完全缺席**;multishot 只用于不可能
  有害的 poll/eventfd;issue #784 维护者理由:psync recv + uring poll
  已达 memcpy 速度,"completion 路径上加任何东西都是先付成本后谈收益";
- **EINVAL 回退阶梯 + 版本探针处处皆是**(pre-5.15 wait bug、COOP×SQPOLL
  冲突 el8 6.4.12 等,每个都有代码注释引用内核提交)。

**竞品生态事实**:除 monoio/glommio/compio(io_uring-first)外,主流生态
默认不用 io_uring——Go 2019 年起拒绝(golang/go#31908),asio 实验性 opt-in,
netty 4.2 毕业但 epoll 仍是默认,libuv 因 100% CPU bug 默认关闭文件 io_uring
(libuv#4044),Python 核心缺席。"全打开"的生产先例不存在。

**对 miniss 的映射:现有姿态与 Photon 层级几乎逐条吻合**(COOP 默认开 ✓、
SQPOLL/DEFER opt-in ✓、send_zc 搁置 ✓、回退阶梯 ✓、multishot recv+buf_ring
默认关 ✓)。唯一的新增候选:**fixed-file 注册**(Photon 自动开,我们未实现)
——收益中等、实现中等,列为低优先候选;不改变现有默认集。

## 生态共识:八个运行时的默认集(2026-10-31,第二半调研,含 kimojio 源码核实)

 Photon 之外,补齐 kimojio(Azure,2025-11,架构上与 miniss 最近的兄弟)/
glommio / tokio-uring / ntex-neon(已归档)/ libxev 的源码级核实:

- **共识默认集惊人保守**:全部八个运行时的默认 = 纯 opcode + 零或近零
  setup flag + 阻塞 submit_and_wait。7/8 默认无 SQPOLL、无 DEFER_TASKRUN;
  6/8 无 COOP_TASKRUN;5/8 无 registered buffers;**没有任何运行时把
  buf ring / multishot recv / SEND_ZC 作为默认**。
- **"全打开"不存在,而且结构性不可能**:COOP/DEFER 互斥,DEFER 要求
  SINGLE_ISSUER 且与 SQPOLL 冲突,内核对 SQPOLL ring 清除 SINGLE_ISSUER。
  实测上限 = 一种 taskrun 模式 **或** SQPOLL **或** IOPOLL,三者不叠加。
- **内核风险史支持保守默认**:2023-2026 的每一波稳定树修复——DEFER 停顿
  (6.7.x/6.8.x + liburing #1645 无界 taskwork 积压)、multishot recv 的
  buffer 回收回归(6.1.y 至 6.13)、PBUF_RING 生命周期/ENOBUFS、SEND_ZC
  通知/生命周期(6.9-6.12 滴灌式修复)、SQPOLL parking/sharing/teardown——
  **恰好落在生产运行时全部 opt-in 或缺席的那部分特性集里**;零 flag 纯
  opcode 默认集几乎没有回归史。
- **分歧由负载解释而非口味**:glommio 与 kimojio 都常备一条 IOPOLL 副环,
  因为它们是存储导向(可假设 NVMe poll 队列)——纯网络运行时无人这么做。
  kimojio 的用户态 BusyPoll(默认 **Never**,即阻塞)与 libxev 的拒绝
  IORING_TIMEOUT_UPDATE(压低内核地板)是同一权衡的两个方向:可预测延迟。
  libxev 是全调研中最明确"为压内核地板而拒绝特性"的案例。
- **Apache Iggy**(2026-02 生产迁移博客)选 compio 用纯 opcode +
  IOSQE_IO_LINK、零 flag,并称 registered buffers 对普通人是"够不着的天花板"
  ——又一例生产 thread-per-core 的保守姿态;glommio 被其评为
  "unmaintained, too opinionated"(最后发版 2024-03,无官方声明)。

**对 miniss 默认集的最终定论**:现有姿态(COOP 默认开 + 其余全 opt-in)
已获八运行时共识背书——COOP 比其中 6/8 激进,但有自有实测(+12%/+3.34%)
且语义不可见,保留。multishot recv + buf_ring 维持默认关(共识如此,且
内核风险史里 multishot recv 回归贯穿 6.1.y→6.13,在目标内核 A/B 前不进
默认)。#46 修复方向获得 kimojio 佐证:其 BusyPoll 默认 Never = 默认阻塞,
忙轮询是显式选项——与本运行时的自适应阻塞方案同构。

## 三态特性开关(2026-10-31,业主批准)

业主定调:**"他可以选择关掉我们默认开启的特性,然后开启我们默认关闭的
特性。我们只需要做好检测,像有些矛盾的特性不能同时开这些,然后返回一个
恰当的失败信息。"** 据此,每个 io_uring 特性获得一个运行时三态开关
`MINISS_URING_<FEATURE>=auto|on|off`(ring 构造期生效,不是编译期门控):

- `auto`(默认)= 文档化默认 + 文档化回退,永不因 setup 失败;
- `on` = 无条件请求;内核不支持时**响亮失败**(版本可读 → 结构化错误;
  版本不可读 → 让 setup 的内核错误直接传播),绝不静默降级;
- `off` = 永不请求。

每一条 auto 决议(默认展开、冲突让位、前置提升、配对提升)都被记录并在
构造时经 `tracing::info!` 逐条浮出——**行为永远不静默偏离 flags-as-asked**。
非法取值(如 `MINISS_URING_SQPOLL=banana`)按 `MINISS_IO_BACKEND` 未知后端
的先例**启动即 panic**,报文含变量名、坏值与合法拼写。

### 开关清单与四档支持层级

| 特性 | 开关 | 内核门槛 | 默认 | 层级(沿用既定词汇) |
|---|---|---|---|---|
| `COOP_TASKRUN` | `MINISS_URING_COOP_TASKRUN` | 5.19+ | **auto→on**,失败回退 | 默认开(2026-07-12 实测) |
| `DEFER_TASKRUN` | `MINISS_URING_DEFER_TASKRUN` | 6.1+ | auto→off | 开关保留,未验证(待干净内核重测) |
| `SINGLE_ISSUER` | `MINISS_URING_SINGLE_ISSUER` | 6.0+ | auto→off | 默认关(仅作 DEFER 前置再评估) |
| `SQPOLL` | `MINISS_URING_SQPOLL` | 5.1+ | auto→off | 开关保留,未验证(非拒绝,2026-10-29 重新定性) |
| multishot recv + buf_ring(一个原子对) | `MINISS_URING_MULTISHOT_RECV` | 6.0+(对内 5.19+) | auto→off | 默认关(八运行时共识 + 内核回归史) |
| provided buf_ring 单独注册 | `MINISS_URING_BUF_RING`(遗留二进制拼写,保留) | 5.19+ | off | 遗留兼容,配对由 multishot 开关覆盖 |
| fixed files | `MINISS_URING_FIXED_FILES` | 5.1+ | auto→off | 能力已实现,opt-in(待同机 A/B 才可提升默认) |
| fixed buffers | `MINISS_URING_FIXED_BUFFERS` | 5.1+ | auto→off | 能力已实现,opt-in(待同机 A/B 才可提升默认) |

**遗留拼写兼容**:`=1`/`=0` 在所有开关上继续有效(1=on,0=off);
`MINISS_URING_NO_COOP_TASKRUN`(旧 COOP 退出)在新开关无显式意见
(auto/未设)时映射为 `off`。一处文档化的语义修正:旧检查只看"是否设置",
所以 `MINISS_URING_DEFER_TASKRUN=0` 旧含义是"开";现在 `0`=off
(文档化的 `=1` 用法不变)。空值视同未设置(与 `MINISS_IO_BACKEND` 约定一致)。

**多后端无关性**:这些开关是 io_uring setup flag;epoll/kqueue 后端既不
应用也不校验(构造成功,debug 级 trace 注记一次)。开关只在
`UringBackend::new` 的环境路径读取;`new_with_options` 是纯显式构造,
无环境读取。

**实现状态(2026-11-10 更新)**:`fixed files` 与 `fixed buffers` 已实现并保持
opt-in,见本文末"资源注册类特性"一节;业主当前口径是**运行时必须支持
io_uring 的全部特性**,支持不等于默认开。`SEND_ZC` 随后以 per-op opt-in API
落地(`Op::SendZc`,见 DECISION_LOG 2026-11-07 行);仍缺席的只有 recvzc
(强制 multishot 且依赖网卡 zcrx 基础设施)与 accept/open 的 direct
descriptors(需改造 net 层完成类型)。

### 内核级约束表(表驱动,`src/io/uring_features.rs` CONSTRAINT_TABLE)

决议函数只有一条:`resolve_uring_flags(request)`,由一张约束表驱动;
表的行 = 约束 + 逐字内核依据,判定优先级 = 声明顺序。**显式 on + 显式 on
跨内核拒绝对 = 构造期结构化冲突错误**(报文含:请求的开关、约束原文、
双方最低内核版本);一侧为 auto 时 auto 让位并记录。

| 组合 | 内核语义(2026-10-31 核实 v6.1 + master `io_uring/io_uring.c`) | 决议 |
|---|---|---|
| COOP_TASKRUN + DEFER_TASKRUN | **内核并不拒绝该原始对**(两版内核均无此检查);io_uring_setup(2) 定性为两种 taskrun 模式、DEFER 完全覆盖 COOP | 运行时强制互斥:双显式→冲突错误;auto 让位并记录 |
| DEFER_TASKRUN 无 SINGLE_ISSUER | `-EINVAL`(硬性前置,setup(2) 明文) | auto 提升 SINGLE_ISSUER 并记录;显式 off 撞显式 on → 冲突错误 |
| SQPOLL + DEFER_TASKRUN | `-EINVAL`:`io_uring_sanitise_params()`"IPI related flags don't make sense with SQPOLL" | 双显式→冲突错误;auto 让位并记录 |
| SQPOLL + COOP_TASKRUN | 同上 `-EINVAL`(**本次核实新发现的约束**) | 双显式→冲突错误;auto 让位并记录 |
| SQPOLL + SINGLE_ISSUER | **核实为非约束**:内核既不拒绝也不清除(SQPOLL 线程天然是唯一提交者);此前"内核清除 SINGLE_ISSUER"的记录有误,更正 | 不编码规则;冗余记录一次,两个 flag 照传 |
| MULTISHOT_RECV 无 buf_ring | 实现内原子对(内核 prep 阶段 `IORING_RECV_MULTISHOT` 强制 `REQ_F_BUFFER_SELECT`) | 构造前自动提升 buf_ring 并记录;永不对用户表现为冲突 |

注:`MINISS_URING_MULTISHOT_RECV=on` 在 buf ring 注册失败时响亮失败
(对不可拆分);`MINISS_URING_BUF_RING=1` 单独注册失败沿用既定的
降级+warn(注册失败无法可靠区分"内核太旧"与其他原因)。

**行为修正(证据驱动)**:旧构造路径在 SQPOLL 分支发送
COOP+SQPOLL——6.1+ 内核对这对返回 `-EINVAL`,然后静默回退到普通 ring。
即旧代码里 `MINISS_URING_SQPOLL` 配默认 COOP **从未真正启用过 SQPOLL**。
决议器把 auto COOP 让位给 SQPOLL(记录),SQPOLL 才第一次真正生效。
`just bench-uring-flags` 的 `sqpoll` flagset 在此修正之后的数字才算数。

### 拒绝项(与 DECISION_LOG 同步)

- **编译期门控(cfg)**:特性属于 ring 构造参数,同一二进制必须能对同一
  内核换开关做 A/B;cfg 门控需要重新编译,把"试一个 flag"变成"重建一次",
  与 `just bench-uring-flags` 的同机配对方法学直接冲突。
- **静默 auto 决议不浮出**:旧路径的三处静默(SQPOLL⊕COOP 回退普通
  ring、SQPOLL⊕DEFER warn、multishot 降级单发)是这次要杀掉的东西;
  每条 auto 决议必须可观测。
- **发明未核实的内核约束**:SQPOLL×SINGLE_ISSUER 按 man page 与内核源码
  核实为非约束,不编码;COOP⊕DEFER 保留为运行时互斥但注释如实标注
  "内核接受原始对,运行时为语义诚实而强制"。



## 资源注册类特性:已实现但 opt-in(2026-11-06 业主指示;2026-11-10 重落地)

三个 shard-local 资源注册特性已经完整实现并保留开关,但**默认关闭
(`auto → off`)**。业主 2026-11-06 明确指示:只有同机 A/B 证明这些特性
只改善、不回退之后,才允许把 `auto` 默认提升为开;在此之前只交付能力与
正确性,不主张默认收益。`default_on()` 只对 `COOP_TASKRUN` 返回真。
业主当前口径:**运行时必须支持 io_uring 的全部特性**——实现齐备是要求,
默认值仍由测量决定。

它们全部带 `auto` 回退:内核或注册 syscall 拒绝时按
`ResolutionAction::Degraded` 记录(替换该特性的 `Defaulted` 记录并在构造
日志里 warn)并关闭该特性,绝不因 `auto` 构造失败;显式 `on` 仍然响亮失败。
开关沿用同一三态解析器(`MINISS_URING_<FEATURE>=auto|on|off`),
`CONSTRAINT_TABLE` 未新增任何行——三者之间不存在内核级互斥/前置约束
(2^7 显式矩阵 + 3^7 三态矩阵覆盖)。

| 特性 | 开关 | 内核门槛 | 默认 | 提升条件 | 实现 |
|---|---|---|---|---|---|
| multishot recv + provided buffer ring | `MINISS_URING_MULTISHOT_RECV` | 6.0+(环 5.19+) | auto→off | `just bench-uring-flags` 同机 A/B 证明不回退 | `IORING_REGISTER_PBUF_RING` + `IORING_RECV_MULTISHOT` |
| fixed files | `MINISS_URING_FIXED_FILES` | 5.1+ | auto→off | 同上 | `IORING_REGISTER_FILES` 稀疏表 + `IOSQE_FIXED_FILE` |
| fixed buffers | `MINISS_URING_FIXED_BUFFERS` | 5.1+ | auto→off | 同上 | `IORING_REGISTER_BUFFERS` + `READ_FIXED`/`WRITE_FIXED` |

### fixed files 设计要点(`src/io/fixed_file.rs` + `src/io/uring.rs`)

- **shard-local 有界表**:构造期一次 `register_files([-1; N])`;之后每个新 fd
  用 `register_files_update` 安装(`register_files` 会等待 ring idle,
  `register_files_update` 不会,所以热路径只用后者)。容量
  `MINISS_URING_FIXED_FILES_MAX`(默认 1024)。
- **generation/refcount 安全槽**:句柄携带槽 generation,`release`/`rollback`
  对过期/重复句柄无操作;只有 refs==0 的槽可被 `evict_idle` 回收,故在途
  SQE 引用的索引永不被重指向。
- **短 update = 失败**:`register_files_update` 返回实际安装的 entry 数,单 fd
  安装要求恰好 1;短更新回滚表槽并回退普通 fd 路径(否则表会声称一个内核
  并未安装的 fd)。
- **fd 号不被复用**:表槽持有 `Arc<OwnedFd>`(`DescriptorLease::
  shared_owned_fd`),注册期间 fd 号一直分配着,因此以 fd 号为键是安全的;
  代价是隔离区回收要等表槽退役才真正 close(见 DECISION_LOG 推翻条件)。
- **只对持久 lease 生效**:仅 `submit_with_descriptor`(net 层持有
  `RegisteredDescriptor`)走 fixed 路径;`submit` 的逐操作 `dup` 无稳定身份,
  保持普通 fd 表。
- **`Op::Close` 永不走 fixed 索引**:对 fixed 索引做 close 会让内核顺带清掉该
  表项,而我们的表仍认为它已安装(后续 `acquire_existing` 会给出一个内核已清空
  的索引)。所以 close 前先 `evict_fd` + `register_files_update(index, [-1])`
  退役注册,再走普通 fd 路径关闭。识别键是**operation 的 lease fd**:只有
  `submit_with_descriptor` 的持久租约才是注册身份;plain `submit` 每条操作
  都有独立的 `dup`,匹配不到任何注册(退役什么也不做,交给下面那条路)。
- **退役只有两条路**:表满压力下的 idle eviction(`evict_idle`,只回收 refs==0
  的槽),以及 ring 析构。压满时退役一个 idle 槽 —— 内核表项先清,再 drop
  该槽持有的 `Arc`;若它已是最后一个引用,fd 就在此刻关闭一次(不会二次 close)。
  即"注册缓存的容量 = 该 shard 上被钉住的 fd 上限"
  (`MINISS_URING_FIXED_FILES_MAX`,默认 1024),这是本特性的显式代价。
- **`FileTarget` 单一分支**:`Fd` 与 `Fixed` 的 SQE 构造在一处,offset/flags/
  长度等字段不可能漂移;特性关闭时每个提交都是 `FileTarget::Normal`,发出的
  SQE 与特性引入前完全一致。

### fixed buffers 设计要点(`src/io/fixed_buf.rs`)

- 构造期一次性 `register_buffers`;池内 `Vec<u8>` 的堆地址在后端生命周期内
  不变,正是注册契约。几何 `MINISS_URING_FIXED_BUF_COUNT` /
  `MINISS_URING_FIXED_BUF_SIZE`(默认 128 × 4 KiB)。
- 每个 `Op::ReadFile`/`Op::WriteFile` 租一个索引;池空或长度超出 buffer 大小时
  回退普通 `READ`/`WRITE`。索引在 terminal CQE 统一释放(release 只归还索引,
  不动字节,故完成解码仍能读池内数据)。
- `READ_FIXED` 完成后把池内数据拷进调用者 `Buffer`(先校验池区域与
  `read_window`,再拷贝,再走 `publish_read_len`);`WRITE_FIXED` 先把调用者
  数据拷进池。即显式开启会在文件路径增加一次拷贝,收益是免除每 I/O 的页 pin。
  同机 A/B 未证明净收益前该特性维持默认关;本实现只保证能力与正确性。

### 未实现:direct descriptors

未实现 accept/open 的 direct descriptor(`IORING_FILE_INDEX_ALLOC` /
`DestinationSlot`)。原因:runtime 的 accept 完成值是
`CompletionKind::Accept { fd: OwnedFd }`,而 direct descriptor 是索引而非 fd;
改造需要新增完成类型并改动 net 层所有权,超出本范围。当前 accept 仍回退
普通 fd 表,fixed files 通过已注册 fd 表服务后续 SQE。

### Linux 验证

macOS 上整个 backend 与所有资源注册测试被 cfg 掉,无法验证。Linux(内核
6.12+)上运行:

```sh
just uring-resource-features     # 等价于 scripts/verify_io_uring_resource_features.sh
```

它证明:(1) 默认集合保持 opt-in 关闭且每条 auto 默认都被记录;(2) 显式
`FIXED_BUFFERS=on` 构造真正注册并以 `WRITE_FIXED`/`READ_FIXED` 完成文件往返;
(3) 持久 `DescriptorLease` 装表并以 `IOSQE_FIXED_FILE` 读回;(4) `Op::Close`
退役其表项;(5) 资源特性关闭时单发路径不变。纯表与解析器在任意平台由
`cargo test --lib fixed_file`、`cargo test --lib fixed_buf`、
`cargo test --lib uring_features` 覆盖。

已知风险(未在能构造 ring 的内核上运行验证):显式开启后每个后端多出一次
1024 槽文件表注册与 128×4KiB buffer 注册;固定 buffer 的额外拷贝可能回退
小文件吞吐。这些正是同机 A/B 的输入,也是默认保持关闭的原因,不能凭资料
定论(见本文首节)。

## 硬件前提

任何性能决策的测试环境必须是干净内核:
- **可用**:`gcloud cloud-shell ssh --authorize-session`(内核 6.18.55+,已验证
  跨核唤醒 38µs;但注意 Cloud Shell 实例仅 2 核,吞吐基准数字偏小);
- **禁止作为性能依据**:OrbStack VM(内核 7.2.12 的跨 vCPU 唤醒 7-300ms,
  见 `docs/review/runtime-safety-findings.md` #44 之后的 wake-probe 记录),
  只用于正确性验证。
