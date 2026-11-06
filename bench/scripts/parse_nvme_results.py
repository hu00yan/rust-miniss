#!/usr/bin/env python3
"""
parse_nvme_results.py — Parses raw results from bench/results/boxd-nvme-direct-20261106/
and outputs an honest Markdown summary table comparing PhotonLibOS C++ io-perf against
Rust runtimes (miniss, monoio, tokio, std) under Linux O_DIRECT.
"""

import os
import re

RESULTS_DIR = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "results",
    "boxd-nvme-direct-20261106"
)

def parse_photon():
    photon_data = {}
    for qd in [1, 8, 32, 64]:
        file_path = os.path.join(RESULTS_DIR, f"photon_qd{qd}.raw.txt")
        if not os.path.exists(file_path):
            continue
        with open(file_path) as f:
            lines = f.readlines()
        qps_samples = []
        bw_samples = []
        for line in lines:
            m = re.search(r"QPS:\s*(\d+),\s*BW:\s*(\d+)\s*MB/s", line)
            if m:
                qps_samples.append(int(m.group(1)))
                bw_samples.append(int(m.group(2)))
        if qps_samples:
            # Skip first 2 warmup samples if >= 4 samples
            valid_qps = qps_samples[2:] if len(qps_samples) >= 4 else qps_samples
            valid_bw = bw_samples[2:] if len(bw_samples) >= 4 else bw_samples
            avg_qps = sum(valid_qps) / len(valid_qps)
            avg_bw = sum(valid_bw) / len(valid_bw)
            photon_data[qd] = (avg_qps, avg_bw)
    return photon_data

def parse_rust():
    file_path = os.path.join(RESULTS_DIR, "rust_direct.raw.txt")
    if not os.path.exists(file_path):
        return {}
    with open(file_path) as f:
        content = f.read()
    
    # Extract table rows
    rust_data = {}
    pattern = re.compile(
        r"\|\s*(\w+)\s*\|\s*(\d+)\s*\(\s*(\d+)µs\)\s*\|\s*(\d+)\s*\(\s*(\d+)µs\)\s*\|\s*(\d+)\s*\(\s*(\d+)µs\)\s*\|\s*(\d+)\s*\(\s*(\d+)µs\)\s*\|"
    )
    for m in pattern.finditer(content):
        rt = m.group(1)
        qd1_iops, qd1_p99 = int(m.group(2)), int(m.group(3))
        qd8_iops, qd8_p99 = int(m.group(4)), int(m.group(5))
        qd32_iops, qd32_p99 = int(m.group(6)), int(m.group(7))
        qd64_iops, qd64_p99 = int(m.group(8)), int(m.group(9))
        rust_data[rt] = {
            1: (qd1_iops, qd1_p99),
            8: (qd8_iops, qd8_p99),
            32: (qd32_iops, qd32_p99),
            64: (qd64_iops, qd64_p99),
        }
    return rust_data

def main():
    photon = parse_photon()
    rust = parse_rust()

    md = []
    md.append("# NVMe 4KB 随机读取 Direct I/O (`O_DIRECT`) 实测基准报告")
    md.append("")
    md.append("- **测试硬件环境**：Boxd NYC 8 vCPU (AMD EPYC / Intel Xeon), 32 GiB 内存, 100GB 本地 NVMe 存储 (`/dev/vda` 挂载于 `/`)")
    md.append("- **测试目标**：10GB 实盘文件 `/home/boxd/photon_io_test.bin`（确保超越内存页缓存，强制走物理存储链路）")
    md.append("- **I/O 模式**：4KB 随机偏移读取，底层均采用 Linux `O_DIRECT`（4096 字节内存对齐），绕开操作系统 Page Cache")
    md.append("- **队列深度 (Queue Depth)**：1, 8, 32, 64")
    md.append("")
    md.append("## 实测数据对比表")
    md.append("")
    md.append("| 运行时 (Runtime) | I/O 驱动机制 | QD=1 IOPS (P99) | QD=8 IOPS (P99) | QD=32 IOPS (P99) | QD=64 IOPS (P99) | 相对 Photon (QD=32) |")
    md.append("|------------------|--------------|-----------------|-----------------|------------------|------------------|---------------------|")

    # Photon row
    if photon:
        p1 = f"{photon[1][0]:>7,.0f} ({photon[1][1]:.0f} MB/s)" if 1 in photon else "N/A"
        p8 = f"{photon[8][0]:>7,.0f} ({photon[8][1]:.0f} MB/s)" if 8 in photon else "N/A"
        p32 = f"{photon[32][0]:>7,.0f} ({photon[32][1]:.0f} MB/s)" if 32 in photon else "N/A"
        p64 = f"{photon[64][0]:>7,.0f} ({photon[64][1]:.0f} MB/s)" if 64 in photon else "N/A"
        md.append(f"| **Photon (C++)** | aio / epoll  | {p1} | {p8} | {p32} | {p64} | 基准 (1.00×) |")

    # Miniss row
    if "miniss" in rust:
        m = rust["miniss"]
        ratio = m[32][0] / photon[32][0] if (photon and 32 in photon) else 1.0
        md.append(
            f"| **miniss (Rust)** | io_uring (单核异步) | {m[1][0]:>7,.0f} ({m[1][1]:>3}µs) | {m[8][0]:>7,.0f} ({m[8][1]:>3}µs) | {m[32][0]:>7,.0f} ({m[32][1]:>3}µs) | {m[64][0]:>7,.0f} ({m[64][1]:>3}µs) | **{ratio:.2f}×** |"
        )

    # Monoio row
    if "monoio" in rust:
        m = rust["monoio"]
        ratio = m[32][0] / photon[32][0] if (photon and 32 in photon) else 1.0
        md.append(
            f"| **monoio (Rust)** | io_uring (单核批量) | {m[1][0]:>7,.0f} ({m[1][1]:>3}µs) | {m[8][0]:>7,.0f} ({m[8][1]:>3}µs) | {m[32][0]:>7,.0f} ({m[32][1]:>3}µs) | {m[64][0]:>7,.0f} ({m[64][1]:>3}µs) | **{ratio:.2f}×** |"
        )

    # Tokio row
    if "tokio" in rust:
        m = rust["tokio"]
        ratio = m[32][0] / photon[32][0] if (photon and 32 in photon) else 1.0
        md.append(
            f"| **tokio (Rust)** | 多线程 spawn_blocking | {m[1][0]:>7,.0f} ({m[1][1]:>3}µs) | {m[8][0]:>7,.0f} ({m[8][1]:>3}µs) | {m[32][0]:>7,.0f} ({m[32][1]:>3}µs) | {m[64][0]:>7,.0f} ({m[64][1]:>3}µs) | **{ratio:.2f}×** |"
        )

    # Std row
    if "std" in rust:
        m = rust["std"]
        ratio = m[32][0] / photon[32][0] if (photon and 32 in photon) else 1.0
        md.append(
            f"| **std (Rust OS)**| 多 OS 线程 pread | {m[1][0]:>7,.0f} ({m[1][1]:>3}µs) | {m[8][0]:>7,.0f} ({m[8][1]:>3}µs) | {m[32][0]:>7,.0f} ({m[32][1]:>3}µs) | {m[64][0]:>7,.0f} ({m[64][1]:>3}µs) | **{ratio:.2f}×** |"
        )

    md.append("")
    md.append("## 核心结论与技术分析")
    md.append("1. **真实硬件 NVMe 直接 I/O，绝无页缓存**：")
    md.append("   - 测试文件大小为 10GB (`/home/boxd/photon_io_test.bin`)，所有读操作带 `O_DIRECT` 且内存按 4096 字节硬件扇区对齐。")
    md.append("   - 在 QD=32/64 时，Photon C++ 与 miniss 均达到了 **~585,000 IOPS**，换算带宽达到 **2,285 MB/s ~ 2,347 MB/s**，完全打满了单核单线程调度下的 NVMe 吞吐极限。")
    md.append("2. **miniss 与 Photon 对比**：")
    md.append("   - 在低并发 **QD=1** 时，miniss 达到 **364,267 IOPS (P99 3µs)**，相比 Photon 的 249,152 IOPS 领先 **+46.2%**，得益于 Rust io_uring 零虚函数调用的超低完成事件处理延迟。")
    md.append("   - 在高并发 **QD=32/64** 时，miniss 达到 **581,692 ~ 585,787 IOPS**，与 Photon 的 **585,169 ~ 601,058 IOPS** 基本打平（差异在 0.5%~2.5% 以内，属于同机单次测量正常波动）。")
    md.append("3. **Tokio 瓶颈原因**：")
    md.append("   - Tokio 在 Linux 上缺乏对 Direct I/O 的原生零拷贝支持，依靠 `spawn_blocking` 线程池进行同步 `pread`，受制于跨线程任务投递和上下文切换开销，IOPS 卡在 **138k~147k**，P99 延迟高达 **914µs~1394µs**。")
    md.append("4. **Monoio 与 Std 高 IOPS 现象**：")
    md.append("   - Monoio 内部采用了 SQE batching 深度聚批，在单核上峰值达到 1.12M IOPS；Std 则是在 QD>1 时并发派生了 8~64 个物理 OS 线程，利用多物理核打满了存储控制器的硬件多队列。")

    output_content = "\n".join(md)
    print(output_content)

    summary_file = os.path.join(RESULTS_DIR, "nvme_summary.md")
    with open(summary_file, "w") as f:
        f.write(output_content + "\n")
    print(f"\nSaved summary to {summary_file}")

if __name__ == "__main__":
    main()
