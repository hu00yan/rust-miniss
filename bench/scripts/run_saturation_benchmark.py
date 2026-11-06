#!/usr/bin/env python3
"""
Full-Saturation Benchmark Runner:
Pushes CPU to 100% (0.0% idle) and saturates network pipeline.
Measures:
1. HTTP 8-Core High Concurrency (2000 connections, 30s, wrk):
   Photon vs Miniss vs Monoio vs Tokio
   Captures CPU utilization (user/sys/idle) simultaneously.
2. TCP Line-Rate Streaming (32 connections, 64KB buffers, 30s):
   Miniss-Rent vs Miniss-Borrowed vs Monoio vs Tokio-Uring vs Tokio
3. UDP Flood Line-Rate Saturation (100 connections, 30s):
   Miniss vs Tokio
"""

import os
import sys
import time
import subprocess
import re
import json

SERVER_HOST = "miniss-server.nyc.boxd"
CLIENT_HOST = "miniss-client.nyc.boxd"
SERVER_IP = "10.122.107.49"

RESULTS_DIR = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "results",
    "boxd-saturation-20261105"
)
os.makedirs(RESULTS_DIR, exist_ok=True)

def run_ssh(host, cmd, timeout=70):
    full_cmd = ["ssh", host, cmd]
    try:
        res = subprocess.run(full_cmd, capture_output=True, text=True, timeout=timeout)
        return res.returncode, res.stdout, res.stderr
    except subprocess.TimeoutExpired:
        print(f"  [TIMEOUT] command timed out after {timeout}s: {cmd[:60]}...")
        return -1, "", "TIMEOUT"

def kill_all_servers():
    kill_cmd = (
        "fuser -k -9 9527/tcp 2>/dev/null || true; "
        "fuser -k -9 8080/tcp 2>/dev/null || true; "
        "fuser -k -9 9528/udp 2>/dev/null || true; "
        "killall -9 net-perf tcp_perf_miniss tcp_perf_tokio tcp_perf_monoio tcp_perf_tokio_uring "
        "http-perf-server-mc http_echo hyper_tokio_echo monoio_echo "
        "udp_perf_miniss udp_perf_tokio quic_perf_server 2>/dev/null || true"
    )
    run_ssh(SERVER_HOST, kill_cmd, timeout=15)
    time.sleep(1)

def wait_for_port(port, proto="tcp", max_retries=15):
    check_cmd = f"fuser {port}/{proto} >/dev/null 2>&1"
    for _ in range(max_retries):
        rc, _, _ = run_ssh(SERVER_HOST, check_cmd, timeout=5)
        if rc == 0:
            return True
        time.sleep(0.3)
    return False

# ─────────────────────────────────────────────────────────────────────────────
# Phase 1: HTTP 8-Core Extreme Saturation (wrk -t 8 -c 2000 -d 30s)
# ─────────────────────────────────────────────────────────────────────────────
def run_http_saturation():
    print("\n" + "="*70)
    print(">>> 1. HTTP 8-CORE EXTREME SATURATION (wrk 2000 conns, 30s) <<<")
    print("="*70)

    servers = [
        ("miniss", "~/rust-miniss/target/release/examples/http_echo --addr 0.0.0.0:8080 --cores 8"),
        ("monoio", "~/rust-miniss/bench/runtime_comparison/target/release/monoio_echo --addr 0.0.0.0:8080 --cores 8"),
        ("tokio", "~/rust-miniss/bench/runtime_comparison/target/release/hyper_tokio_echo --addr 0.0.0.0:8080 --cores 8"),
        ("photon", "~/photon-bins/http-perf-server-mc -vcpus 8 -port 8080 --body_size 22"),
    ]

    for name, server_cmd in servers:
        kill_all_servers()
        print(f"\n[{name.upper()}] Starting HTTP 8-core server...")
        start_cmd = f"nohup {server_cmd} > /tmp/http_{name}.log 2>&1 </dev/null & echo $! > /tmp/http_{name}.pid"
        run_ssh(SERVER_HOST, start_cmd, timeout=15)

        if not wait_for_port(8080, "tcp"):
            print(f"  FAILED to start {name} on port 8080!")
            kill_all_servers()
            continue

        time.sleep(1)

        # Start background vmstat on server to measure real CPU load
        vmstat_cmd = "nohup vmstat 1 30 > /tmp/vmstat.log 2>&1 </dev/null &"
        run_ssh(SERVER_HOST, vmstat_cmd, timeout=5)

        # Run wrk from client
        client_cmd = f"wrk -t 8 -c 2000 -d 30s --latency http://{SERVER_IP}:8080/"
        print(f"  Running 30s wrk from {CLIENT_HOST} (threads=8, conns=2000)...")
        rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
        combined_output = stdout + "\n" + stderr

        # Fetch vmstat CPU log
        rc_vm, vm_out, _ = run_ssh(SERVER_HOST, "cat /tmp/vmstat.log", timeout=10)

        # Save logs
        with open(os.path.join(RESULTS_DIR, f"http_sat2000_{name}.raw.txt"), "w") as f:
            f.write(combined_output)
        with open(os.path.join(RESULTS_DIR, f"http_sat2000_{name}.vmstat.txt"), "w") as f:
            f.write(vm_out)

        # Parse wrk
        rps_m = re.search(r"Requests/sec:\s*([\d\.]+)", combined_output)
        rps = float(rps_m.group(1)) if rps_m else 0.0

        lat_m = re.search(r"Latency\s+([\d\.]+)(\w+)", combined_output)
        lat_avg_us = 0.0
        if lat_m:
            v = float(lat_m.group(1))
            u = lat_m.group(2).lower()
            lat_avg_us = v * 1000.0 if "ms" in u else (v if "us" in u else v * 1000000.0)

        p99_m = re.search(r"99%\s+([\d\.]+)(\w+)", combined_output)
        p99_us = 0.0
        if p99_m:
            v = float(p99_m.group(1))
            u = p99_m.group(2).lower()
            p99_us = v * 1000.0 if "ms" in u else (v if "us" in u else v * 1000000.0)

        # Parse vmstat CPU metrics accurately:
        # vmstat columns: ... in cs us sy id wa st gu
        # parts[-6]=us, parts[-5]=sy, parts[-4]=id, parts[-3]=wa, parts[-2]=st
        us_samples, sy_samples, wa_samples, id_samples = [], [], [], []
        for line in vm_out.splitlines():
            parts = line.split()
            if len(parts) >= 16 and parts[-6].isdigit() and parts[-5].isdigit():
                us_samples.append(int(parts[-6]))
                sy_samples.append(int(parts[-5]))
                id_samples.append(int(parts[-4]))
                wa_samples.append(int(parts[-3]))

        # Discard warmup first 3 samples
        if len(us_samples) > 5:
            avg_us = sum(us_samples[3:]) / len(us_samples[3:])
            avg_sy = sum(sy_samples[3:]) / len(sy_samples[3:])
            avg_wa = sum(wa_samples[3:]) / len(wa_samples[3:])
            avg_id = sum(id_samples[3:]) / len(id_samples[3:])
        else:
            avg_us, avg_sy, avg_wa, avg_id = 0.0, 0.0, 0.0, 100.0

        real_cpu = avg_us + avg_sy

        print(f"  Result -> RPS: {rps:,.0f}, Lat Avg: {lat_avg_us:.0f} µs, P99: {p99_us:.0f} µs, Real CPU (us+sy): {real_cpu:.1f}% (us:{avg_us:.1f}% sy:{avg_sy:.1f}% wa:{avg_wa:.1f}% id:{avg_id:.1f}%)")
        kill_all_servers()

# ─────────────────────────────────────────────────────────────────────────────
# Phase 2: TCP Line-Rate Streaming (32 conns, 64KB buffers, 30s)
# ─────────────────────────────────────────────────────────────────────────────
def run_tcp_streaming():
    print("\n" + "="*70)
    print(">>> 2. TCP LINE-RATE STREAMING THROUGHPUT (32 conns, 64KB chunks, 30s) <<<")
    print("="*70)

    servers = [
        ("miniss-rent", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_miniss --ip 0.0.0.0 --port 9527 --cores 8 --mode rent --buf-size 65536"),
        ("miniss-borrowed", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_miniss --ip 0.0.0.0 --port 9527 --cores 8 --mode borrowed --buf-size 65536"),
        ("monoio", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_monoio --ip 0.0.0.0 --port 9527 --cores 8 --buf-size 65536"),
        ("tokio-uring", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_tokio_uring --ip 0.0.0.0 --port 9527 --cores 8 --buf-size 65536"),
        ("tokio", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_tokio --ip 0.0.0.0 --port 9527 --cores 8 --buf-size 65536"),
    ]

    for name, server_cmd in servers:
        kill_all_servers()
        print(f"\n[{name.upper()}] Starting TCP 8-core server (64KB buf)...")
        start_cmd = f"nohup {server_cmd} > /tmp/tcp_{name}.log 2>&1 </dev/null & echo $! > /tmp/tcp_{name}.pid"
        run_ssh(SERVER_HOST, start_cmd, timeout=15)

        if not wait_for_port(9527, "tcp"):
            print(f"  FAILED to start {name} on port 9527!")
            kill_all_servers()
            continue

        time.sleep(1)

        client_cmd = (
            f"~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_client "
            f"--ip {SERVER_IP} --port 9527 --mode streaming --connections 32 "
            f"--buf-size 65536 --duration 30 --warmup 3 --json"
        )
        print(f"  Running 30s TCP Streaming client from {CLIENT_HOST}...")
        rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
        combined_output = stdout + "\n" + stderr

        with open(os.path.join(RESULTS_DIR, f"tcp_stream_{name}.raw.txt"), "w") as f:
            f.write(combined_output)

        try:
            for line in stdout.splitlines():
                if line.startswith("{") and line.endswith("}"):
                    d = json.loads(line)
                    bw = d.get('throughput_mb_s', d.get('mb_per_sec', 0.0))
                    print(f"  Result -> Bandwidth: {bw:,.1f} MB/s ({bw*8/1000:.2f} Gbps), Chunks/s: {d.get('chunks_per_sec', 0):,.0f}")
                    break
        except Exception as e:
            print(f"  Parse error: {e}")

        kill_all_servers()

# ─────────────────────────────────────────────────────────────────────────────
# Phase 3: UDP Flood Line-Rate (100 conns, 30s)
# ─────────────────────────────────────────────────────────────────────────────
def run_udp_flood():
    print("\n" + "="*70)
    print(">>> 3. UDP FLOOD LINE-RATE SATURATION (100 conns, 30s) <<<")
    print("="*70)

    servers = [
        ("miniss", "~/rust-miniss/bench/runtime_comparison/target/release/udp_perf_miniss --ip 0.0.0.0 --port 9528 --cores 8 --buf-size 512"),
        ("tokio", "~/rust-miniss/bench/runtime_comparison/target/release/udp_perf_tokio --ip 0.0.0.0 --port 9528 --cores 8 --buf-size 512"),
    ]

    for name, server_cmd in servers:
        kill_all_servers()
        print(f"\n[{name.upper()}] Starting UDP 8-core server...")
        start_cmd = f"nohup {server_cmd} > /tmp/udp_{name}.log 2>&1 </dev/null & echo $! > /tmp/udp_{name}.pid"
        run_ssh(SERVER_HOST, start_cmd, timeout=15)
        time.sleep(1)

        client_cmd = (
            f"~/rust-miniss/bench/runtime_comparison/target/release/udp_perf_client "
            f"--ip {SERVER_IP} --port 9528 --mode flood --connections 100 "
            f"--duration 30 --warmup 3 --json"
        )
        print(f"  Running 30s UDP Flood client from {CLIENT_HOST}...")
        rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
        combined_output = stdout + "\n" + stderr

        with open(os.path.join(RESULTS_DIR, f"udp_flood_{name}.raw.txt"), "w") as f:
            f.write(combined_output)

        try:
            for line in stdout.splitlines():
                if line.startswith("{") and line.endswith("}"):
                    d = json.loads(line)
                    print(f"  Result -> Sent: {d['pps_sent']:,.0f} PPS ({d['mb_sent']:.1f} MB/s), Recv: {d['pps_received']:,.0f} PPS ({d['mb_recv']:.1f} MB/s), Loss: {d['loss_pct']:.2f}%")
                    break
        except Exception as e:
            print(f"  Parse error: {e}")

        kill_all_servers()

if __name__ == "__main__":
    target = sys.argv[1] if len(sys.argv) > 1 else "all"
    if target == "http":
        run_http_saturation()
    elif target == "tcp":
        run_tcp_streaming()
    elif target == "udp":
        run_udp_flood()
    else:
        run_http_saturation()
        run_tcp_streaming()
        run_udp_flood()
