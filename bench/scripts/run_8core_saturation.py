#!/usr/bin/env python3
"""
8-Core Full Hardware Saturation Benchmark (Sender vs Receiver)
All tests run on 8 cores for 30 seconds.
Photon runs with native io_uring enabled!
"""

import os
import sys
import time
import subprocess
import re
import json

from datetime import datetime

SERVER_HOST = "miniss-server.nyc.boxd"
CLIENT_HOST = "miniss-client.nyc.boxd"
SERVER_IP = "10.122.107.49"

RESULTS_DIR = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "results",
    f"boxd-8core-saturation-{datetime.now().strftime('%Y%m%d')}"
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
        "sudo fuser -k -9 9527/tcp 2>/dev/null || true; "
        "sudo fuser -k -9 8080/tcp 2>/dev/null || true; "
        "sudo fuser -k -9 9528/udp 2>/dev/null || true; "
        "sudo killall -9 net-perf tcp_perf_miniss tcp_perf_tokio tcp_perf_monoio tcp_perf_tokio_uring "
        "http-perf-server-mc http_echo hyper_tokio_echo monoio_echo 2>/dev/null || true"
    )
    run_ssh(SERVER_HOST, kill_cmd, timeout=15)
    time.sleep(1)

def wait_for_port(port, proto="tcp", max_retries=15):
    check_cmd = f"sudo fuser {port}/{proto} >/dev/null 2>&1"
    for _ in range(max_retries):
        rc, _, _ = run_ssh(SERVER_HOST, check_cmd, timeout=5)
        if rc == 0:
            return True
        time.sleep(0.3)
    return False

# ─────────────────────────────────────────────────────────────────────────────
# 1. HTTP 8-Core Full Saturation with Pipelining (30s)
# ─────────────────────────────────────────────────────────────────────────────
def run_http_pipelining():
    print("\n" + "="*70)
    print(">>> 1. HTTP 8-CORE FULL SATURATION (wrk 500 conns, depth=8, 30s) <<<")
    print("="*70)

    servers = [
        ("photon", "/home/boxd/photon-bins/http-perf-server-mc -vcpus 8 -port 8080 --body_size 22"),
        ("miniss", "~/rust-miniss/target/release/examples/http_echo --addr 0.0.0.0:8080 --cores 8"),
        ("monoio", "~/rust-miniss/bench/runtime_comparison/target/release/monoio_echo --addr 0.0.0.0:8080 --cores 8"),
        ("tokio", "~/rust-miniss/bench/runtime_comparison/target/release/hyper_tokio_echo --addr 0.0.0.0:8080 --cores 8"),
    ]

    for name, server_cmd in servers:
        kill_all_servers()
        print(f"\n[{name.upper()}] Starting HTTP 8-core server...")
        start_cmd = f"nohup {server_cmd} > /tmp/http_{name}.log 2>&1 </dev/null &"
        run_ssh(SERVER_HOST, start_cmd, timeout=15)

        if not wait_for_port(8080, "tcp"):
            print(f"  FAILED to start {name} on port 8080!")
            kill_all_servers()
            continue

        time.sleep(1)

        # Start background vmstat to record server CPU
        run_ssh(SERVER_HOST, "nohup vmstat 1 30 > /tmp/vmstat.log 2>&1 </dev/null &", timeout=5)

        client_cmd = f"wrk -t 8 -c 500 -d 30s -s ~/pipeline8.lua --latency http://{SERVER_IP}:8080/"
        print(f"  Running 30s Pipelined wrk from {CLIENT_HOST} (threads=8, conns=500, pipeline=8)...")
        rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
        combined_output = stdout + "\n" + stderr

        rc_vm, vm_out, _ = run_ssh(SERVER_HOST, "cat /tmp/vmstat.log", timeout=10)

        with open(os.path.join(RESULTS_DIR, f"http_pipe8_{name}.raw.txt"), "w") as f:
            f.write(combined_output)
        with open(os.path.join(RESULTS_DIR, f"http_pipe8_{name}.vmstat.txt"), "w") as f:
            f.write(vm_out)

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
# 2. TCP 8-Core 1000-Connection High Concurrency Ping-Pong (30s)
# ─────────────────────────────────────────────────────────────────────────────
def run_tcp_1000conns():
    print("\n" + "="*70)
    print(">>> 2. TCP 8-CORE 1000-CONNS PING-PONG (Photon io_uring, 30s) <<<")
    print("="*70)

    servers = [
        ("photon-uring", "sudo bash -c 'ulimit -l unlimited && /home/boxd/photon-bins/net-perf -vcpu_num 8 -socket_type iouring -port 9527 -buf_size 512'"),
        ("miniss-rent", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_miniss --ip 0.0.0.0 --port 9527 --cores 8 --mode rent --buf-size 512"),
        ("miniss-borrowed", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_miniss --ip 0.0.0.0 --port 9527 --cores 8 --mode borrowed --buf-size 512"),
        ("monoio", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_monoio --ip 0.0.0.0 --port 9527 --cores 8 --buf-size 512"),
        ("tokio-uring", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_tokio_uring --ip 0.0.0.0 --port 9527 --cores 8 --buf-size 512"),
        ("tokio", "~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_tokio --ip 0.0.0.0 --port 9527 --cores 8 --buf-size 512"),
    ]

    for name, server_cmd in servers:
        kill_all_servers()
        print(f"\n[{name.upper()}] Starting TCP 8-core server (1000 conns test)...")
        start_cmd = f"nohup {server_cmd} > /tmp/tcp_{name}.log 2>&1 </dev/null &"
        run_ssh(SERVER_HOST, start_cmd, timeout=15)

        if not wait_for_port(9527, "tcp"):
            print(f"  FAILED to start {name} on port 9527!")
            kill_all_servers()
            continue

        time.sleep(1)

        client_cmd = (
            f"~/photon-bins/net-perf -client -client_mode pingpong "
            f"-ip {SERVER_IP} -port 9527 -buf_size 512 -client_connection_num 1000 -time 30"
        )
        print(f"  Running 30s 1000-conns client from {CLIENT_HOST}...")
        rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
        combined_output = stdout + "\n" + stderr

        with open(os.path.join(RESULTS_DIR, f"tcp_1000conns_{name}.raw.txt"), "w") as f:
            f.write(combined_output)

        pattern = re.compile(r"qps:\s*(\d+),\s*bw:\s*(\d+)\s*MB/s,\s*latency:\s*(\d+)\s*us")
        matches = pattern.findall(combined_output)
        if matches:
            samples = matches[3:] if len(matches) >= 5 else matches
            avg_qps = sum(int(m[0]) for m in samples) / len(samples)
            avg_bw = sum(int(m[1]) for m in samples) / len(samples)
            avg_lat = sum(int(m[2]) for m in samples) / len(samples)
        else:
            avg_qps, avg_bw, avg_lat = 0.0, 0.0, 0.0

        print(f"  Result -> QPS: {avg_qps:,.0f}, BW: {avg_bw:.1f} MB/s, Latency: {avg_lat:.0f} µs")
        kill_all_servers()

if __name__ == "__main__":
    target = sys.argv[1] if len(sys.argv) > 1 else "all"
    if target == "http":
        run_http_pipelining()
    elif target == "tcp":
        run_tcp_1000conns()
    else:
        run_http_pipelining()
        run_tcp_1000conns()
