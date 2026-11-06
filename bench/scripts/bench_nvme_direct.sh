#!/usr/bin/env bash
set -euo pipefail

# bench_nvme_direct.sh — NVMe 4KB Random Read Direct I/O (O_DIRECT) benchmark runner.
# Compares PhotonLibOS C++ io-perf against Rust miniss, monoio, tokio, std.

RESULTS_DIR="bench/results/boxd-nvme-direct-$(date +%Y%m%d)"
mkdir -p "$RESULTS_DIR"

DISK_FILE="/home/boxd/photon_io_test.bin"
DISK_SIZE=10737418240 # 10GB

echo "============================================================"
echo " NVMe 4KB Direct I/O (O_DIRECT) Benchmark"
echo " Target File: $DISK_FILE"
echo " Results Dir: $RESULTS_DIR"
echo "============================================================"

# Ensure test file exists
if [ ! -f "$DISK_FILE" ]; then
    echo "Creating 10GB test file at $DISK_FILE..."
    fallocate -l "$DISK_SIZE" "$DISK_FILE"
fi

# 1. Compile Rust benchmark binary in release mode
echo "==> Building file_io_bench (release with linux-bench)..."
(cd bench/runtime_comparison && cargo build --release --bin file_io_bench --features linux-bench)

# 2. Run Photon io-perf baseline across QD=[1, 8, 32, 64]
PHOTON_BIN="/home/boxd/photon-bins/io-perf"
if [ -x "$PHOTON_BIN" ]; then
    echo "==> Running Photon io-perf (4K Direct I/O)..."
    for qd in 1 8 32 64; do
        echo "--> Photon QD=$qd (5s)..."
        "$PHOTON_BIN" -disk_path "$DISK_FILE" -disk_size "$DISK_SIZE" -io_depth "$qd" -io_size 4096 > "$RESULTS_DIR/photon_qd${qd}.raw.txt" 2>&1 &
        PHOTON_PID=$!
        sleep 6
        kill -9 "$PHOTON_PID" 2>/dev/null || true
        wait "$PHOTON_PID" 2>/dev/null || true
    done
else
    echo "Warning: Photon binary not found at $PHOTON_BIN, skipping Photon run"
fi

# 3. Run Rust file_io_bench (std, tokio, miniss, monoio) with --direct
echo "==> Running Rust file_io_bench (std, tokio, miniss, monoio) with O_DIRECT..."
./bench/runtime_comparison/target/release/file_io_bench \
    --file-path "$DISK_FILE" \
    --direct \
    --op rand-read \
    --runtime all \
    --duration 5 2>&1 | tee "$RESULTS_DIR/rust_direct.raw.txt"

echo "============================================================"
echo " NVMe Direct I/O benchmark completed successfully."
echo " Results saved to $RESULTS_DIR"
echo "============================================================"
