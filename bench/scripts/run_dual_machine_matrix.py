#!/usr/bin/env python3
"""
Dual-machine comprehensive benchmark runner between miniss-server and miniss-client.
Measures:
1. TCP Ping-Pong (30s, 100 conns, 512B):
   Photon, Miniss-Rent, Miniss-Borrowed, Monoio, Tokio-Uring, Tokio
2. TCP Streaming Throughput (30s, 100 conns, 64KB):
   Photon, Miniss-Rent, Miniss-Borrowed, Monoio, Tokio-Uring, Tokio
3. HTTP 22-byte Payload (30s, 100 conns & 1000 conns):
   Photon (--body_size 22), Miniss, Monoio, Tokio (Hyper)
4. UDP Ping-Pong & Flood (30s, 100 conns, 512B):
   Miniss (8-core reuseport) vs Tokio (8-core reuseport)
5. QUIC Stream & Churn (30s, 32 conns, 512B):
   Miniss (MinissQuicRuntime) vs Quinn-Tokio (TokioRuntime)
6. NVMe Storage Direct I/O (QD=1, 8, 32, 64):
   Photon io-perf vs Miniss vs Monoio vs Tokio

Supports execution by granular phases to prevent command timeout.
"""

import os
import sys
import time
import subprocess
import re
import csv
import json
from datetime import datetime

SERVER_HOST = "miniss-server.nyc.boxd"
CLIENT_HOST = "miniss-client.nyc.boxd"
SERVER_IP = "10.122.107.49"

RESULTS_DIR = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "results",
    f"boxd-dual-machine-30s-20261105"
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

def kill_server_ports():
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
# 1. TCP Benchmarks (Ping-Pong & Streaming)
# ─────────────────────────────────────────────────────────────────────────────
def run_tcp_benchmarks(core_counts, mode="pingpong"):
    print("\n" + "="*70)
    print(f">>> STARTING TCP {mode.upper()} MATRIX (30s) FOR CORES {core_counts} <<<")
    print("="*70)

    buf_size = 512 if mode == "pingpong" else 65536

    servers = [
        ("photon", lambda c: f"~/photon-bins/net-perf -vcpu_num {c} -port 9527"),
        ("miniss-rent", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_miniss --ip 0.0.0.0 --port 9527 --cores {c} --mode rent --buf-size {buf_size}"),
        ("miniss-borrowed", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_miniss --ip 0.0.0.0 --port 9527 --cores {c} --mode borrowed --buf-size {buf_size}"),
        ("monoio", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_monoio --ip 0.0.0.0 --port 9527 --cores {c} --buf-size {buf_size}"),
        ("tokio-uring", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_tokio_uring --ip 0.0.0.0 --port 9527 --cores {c} --buf-size {buf_size}"),
        ("tokio", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/tcp_perf_tokio --ip 0.0.0.0 --port 9527 --cores {c} --buf-size {buf_size}"),
    ]

    for c in core_counts:
        for name, cmd_gen in servers:
            kill_server_ports()
            server_cmd = cmd_gen(c)
            print(f"[{name.upper()}] Starting server ({mode}, cores={c})...")
            start_server = f"nohup {server_cmd} > /tmp/tcp_{name}.log 2>&1 </dev/null & echo $! > /tmp/tcp_{name}.pid"
            run_ssh(SERVER_HOST, start_server, timeout=15)

            if not wait_for_port(9527, "tcp"):
                print(f"  FAILED to start {name} on port 9527!")
                kill_server_ports()
                continue

            time.sleep(1)
            client_cmd = (
                f"~/photon-bins/net-perf -client -client_mode {mode} "
                f"-ip {SERVER_IP} -port 9527 -buf_size {buf_size} -client_connection_num 100 -time 30"
            )
            print(f"  Running 30s client from {CLIENT_HOST}...")
            rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
            combined_output = stdout + "\n" + stderr

            raw_path = os.path.join(RESULTS_DIR, f"tcp_{mode}_{name}_c{c}.raw.txt")
            with open(raw_path, "w") as f:
                f.write(combined_output)

            pattern = re.compile(r"qps:\s*(\d+),\s*bw:\s*(\d+)\s*MB/s,\s*latency:\s*(\d+)\s*us")
            matches = pattern.findall(combined_output)
            if matches:
                # Discard warmup first 3 seconds if >= 5 samples
                samples = matches[3:] if len(matches) >= 5 else matches
                avg_qps = sum(int(m[0]) for m in samples) / len(samples)
                avg_bw = sum(int(m[1]) for m in samples) / len(samples)
                avg_lat = sum(int(m[2]) for m in samples) / len(samples)
            else:
                avg_qps, avg_bw, avg_lat = 0.0, 0.0, 0.0

            print(f"  Result -> QPS: {avg_qps:,.0f}, BW: {avg_bw:.1f} MB/s, Latency: {avg_lat:.0f} µs")
            kill_server_ports()

# ─────────────────────────────────────────────────────────────────────────────
# 2. HTTP Matrix (30s, 22-byte body)
# ─────────────────────────────────────────────────────────────────────────────
def run_http_benchmarks(core_counts, conns=100):
    print("\n" + "="*70)
    print(f">>> STARTING HTTP 22-BYTE MATRIX (30s, conns={conns}) FOR CORES {core_counts} <<<")
    print("="*70)

    servers = [
        ("photon", lambda c: f"~/photon-bins/http-perf-server-mc -vcpus {c} -port 8080 --body_size 22"),
        ("miniss", lambda c: f"~/rust-miniss/target/release/examples/http_echo --addr 0.0.0.0:8080 --cores {c}"),
        ("tokio", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/hyper_tokio_echo --addr 0.0.0.0:8080 --cores {c}"),
        ("monoio", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/monoio_echo --addr 0.0.0.0:8080 --cores {c}"),
    ]

    for c in core_counts:
        for name, cmd_gen in servers:
            kill_server_ports()
            server_cmd = cmd_gen(c)
            print(f"[{name.upper()}] Starting HTTP server (cores={c}, body=22B)...")
            start_server = f"nohup {server_cmd} > /tmp/http_{name}.log 2>&1 </dev/null & echo $! > /tmp/http_{name}.pid"
            run_ssh(SERVER_HOST, start_server, timeout=15)

            if not wait_for_port(8080, "tcp"):
                print(f"  FAILED to start {name} on port 8080!")
                kill_server_ports()
                continue

            time.sleep(1)
            threads = min(c, 8)
            client_cmd = f"wrk -t {threads} -c {conns} -d 30s --latency http://{SERVER_IP}:8080/"
            print(f"  Running 30s wrk from {CLIENT_HOST} (threads={threads}, conns={conns})...")
            rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
            combined_output = stdout + "\n" + stderr

            suffix = f"_c{c}" if conns == 100 else f"_c{c}_conns{conns}"
            raw_path = os.path.join(RESULTS_DIR, f"http_{name}{suffix}.raw.txt")
            with open(raw_path, "w") as f:
                f.write(combined_output)

            rps_match = re.search(r"Requests/sec:\s*([\d\.]+)", combined_output)
            rps = float(rps_match.group(1)) if rps_match else 0.0

            lat_avg_match = re.search(r"Latency\s+([\d\.]+)(\w+)", combined_output)
            lat_avg_us = 0.0
            if lat_avg_match:
                val = float(lat_avg_match.group(1))
                unit = lat_avg_match.group(2).lower()
                lat_avg_us = val * 1000.0 if "ms" in unit else (val if "us" in unit else val * 1000000.0)

            p99_match = re.search(r"99%\s+([\d\.]+)(\w+)", combined_output)
            p99_us = 0.0
            if p99_match:
                val = float(p99_match.group(1))
                unit = p99_match.group(2).lower()
                p99_us = val * 1000.0 if "ms" in unit else (val if "us" in unit else val * 1000000.0)

            print(f"  Result -> RPS: {rps:,.0f}, Lat Avg: {lat_avg_us:.0f} µs, P99: {p99_us:.0f} µs")
            kill_server_ports()

# ─────────────────────────────────────────────────────────────────────────────
# 3. UDP Matrix (Ping-Pong & Flood)
# ─────────────────────────────────────────────────────────────────────────────
def run_udp_benchmarks(core_counts):
    print("\n" + "="*70)
    print(f">>> STARTING UDP MATRIX (30s) FOR CORES {core_counts} <<<")
    print("="*70)

    servers = [
        ("miniss", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/udp_perf_miniss --ip 0.0.0.0 --port 9528 --cores {c} --buf-size 512"),
        ("tokio", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/udp_perf_tokio --ip 0.0.0.0 --port 9528 --cores {c} --buf-size 512"),
    ]

    for c in core_counts:
        for name, cmd_gen in servers:
            for mode in ["pingpong", "flood"]:
                kill_server_ports()
                server_cmd = cmd_gen(c)
                print(f"[{name.upper()}] Starting UDP server ({mode}, cores={c})...")
                start_server = f"nohup {server_cmd} > /tmp/udp_{name}.log 2>&1 </dev/null & echo $! > /tmp/udp_{name}.pid"
                run_ssh(SERVER_HOST, start_server, timeout=15)
                time.sleep(1)

                client_cmd = (
                    f"~/rust-miniss/bench/runtime_comparison/target/release/udp_perf_client "
                    f"--ip {SERVER_IP} --port 9528 --mode {mode} --connections 100 "
                    f"--duration 30 --warmup 3 --json"
                )
                print(f"  Running 30s UDP client ({mode}) from {CLIENT_HOST}...")
                rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
                combined_output = stdout + "\n" + stderr

                raw_path = os.path.join(RESULTS_DIR, f"udp_{mode}_{name}_c{c}.raw.txt")
                with open(raw_path, "w") as f:
                    f.write(combined_output)

                try:
                    for line in stdout.splitlines():
                        if line.startswith("{") and line.endswith("}"):
                            d = json.loads(line)
                            if mode == "pingpong":
                                print(f"  Result -> Sent PPS: {d['pps_sent']:,.0f}, Recv PPS: {d['pps_received']:,.0f}, Avg Lat: {d['avg_us']:.0f}µs, P99: {d['p99_us']}µs, Loss: {d['loss_pct']:.2f}%")
                            else:
                                print(f"  Result -> Sent PPS: {d['pps_sent']:,.0f} ({d['mb_sent']:.1f} MB/s), Recv PPS: {d['pps_received']:,.0f} ({d['mb_recv']:.1f} MB/s), Loss: {d['loss_pct']:.2f}%")
                            break
                except Exception as e:
                    print(f"  Parse error: {e}")

                kill_server_ports()

# ─────────────────────────────────────────────────────────────────────────────
# 4. QUIC Matrix
# ─────────────────────────────────────────────────────────────────────────────
def run_quic_benchmarks(core_counts):
    print("\n" + "="*70)
    print(f">>> STARTING QUIC MATRIX (30s) FOR CORES {core_counts} <<<")
    print("="*70)

    servers = [
        ("miniss", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/quic_perf_server --runtime miniss --ip 0.0.0.0 --port 9528 --cores {c} --buf-size 512"),
        ("quinn-tokio", lambda c: f"~/rust-miniss/bench/runtime_comparison/target/release/quic_perf_server --runtime quinn-tokio --ip 0.0.0.0 --port 9528 --cores {c} --buf-size 512"),
    ]

    for c in core_counts:
        for name, cmd_gen in servers:
            kill_server_ports()
            server_cmd = cmd_gen(c)
            print(f"[{name.upper()}] Starting QUIC server (cores={c})...")
            start_server = f"nohup {server_cmd} > /tmp/quic_{name}.log 2>&1 </dev/null & echo $! > /tmp/quic_{name}.pid"
            run_ssh(SERVER_HOST, start_server, timeout=15)
            time.sleep(1)

            client_cmd = (
                f"~/rust-miniss/bench/runtime_comparison/target/release/quic_perf_client "
                f"--ip {SERVER_IP} --port 9528 --mode churn --connections 32 "
                # One client source port per server core so SO_REUSEPORT can
                # spread the flows instead of funneling them to one shard.
                f"--client-sockets {c} "
                f"--duration 30 --warmup 3 --json"
            )
            print(f"  Running 30s QUIC churn client from {CLIENT_HOST}...")
            rc, stdout, stderr = run_ssh(CLIENT_HOST, client_cmd, timeout=60)
            combined_output = stdout + "\n" + stderr

            raw_path = os.path.join(RESULTS_DIR, f"quic_churn_{name}_c{c}.raw.txt")
            with open(raw_path, "w") as f:
                f.write(combined_output)

            try:
                for line in stdout.splitlines():
                    if line.startswith("{") and line.endswith("}"):
                        d = json.loads(line)
                        print(f"  Result -> CPS: {d['cps']:,.0f}, Avg Lat: {d['avg_us']:.0f}µs, P99: {d['p99_us']}µs, Fails: {d['failures']}")
                        break
            except Exception as e:
                print(f"  Parse error: {e}")

            kill_server_ports()

# ─────────────────────────────────────────────────────────────────────────────
# 5. Summarize All Results
# ─────────────────────────────────────────────────────────────────────────────
def summarize():
    print("\n" + "="*70)
    print(">>> PARSING ALL 30-SECOND RAW RESULTS & GENERATING DETAILED CSV <<<")
    print("="*70)

    core_counts = [1, 2, 4, 8]
    tcp_runtimes = ["photon", "miniss-rent", "miniss-borrowed", "monoio", "tokio-uring", "tokio"]
    http_runtimes = ["photon", "miniss", "monoio", "tokio"]

    # 1. TCP Ping-Pong
    tcp_pp_results = []
    for c in core_counts:
        for name in tcp_runtimes:
            raw_path = os.path.join(RESULTS_DIR, f"tcp_pingpong_{name}_c{c}.raw.txt")
            if not os.path.exists(raw_path):
                continue
            with open(raw_path) as f:
                content = f.read()
            matches = re.findall(r"qps:\s*(\d+),\s*bw:\s*(\d+)\s*MB/s,\s*latency:\s*(\d+)\s*us", content)
            if matches:
                samples = matches[3:] if len(matches) >= 5 else matches
                avg_qps = sum(int(m[0]) for m in samples) / len(samples)
                avg_bw = sum(int(m[1]) for m in samples) / len(samples)
                avg_lat = sum(int(m[2]) for m in samples) / len(samples)
            else:
                avg_qps, avg_bw, avg_lat = 0.0, 0.0, 0.0
            tcp_pp_results.append({
                "cores": c,
                "server": name,
                "qps": avg_qps,
                "bw_mb": avg_bw,
                "latency_us": avg_lat,
            })

    if tcp_pp_results:
        pp_csv = os.path.join(RESULTS_DIR, "tcp_pingpong_summary.csv")
        with open(pp_csv, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["cores", "server", "qps", "bw_mb", "latency_us", "ratio_vs_photon"])
            for c in core_counts:
                c_rows = [r for r in tcp_pp_results if r["cores"] == c]
                photon_qps = next((r["qps"] for r in c_rows if r["server"] == "photon"), 1.0) or 1.0
                for r in c_rows:
                    ratio = r["qps"] / photon_qps
                    r["ratio"] = ratio
                    w.writerow([r["cores"], r["server"], f"{r['qps']:.1f}", f"{r['bw_mb']:.1f}", f"{r['latency_us']:.1f}", f"{ratio:.2f}"])

        print("\n--- TCP PING-PONG SUMMARY (30s, 100 conns, 512B) ---")
        print("| Cores | Server           | QPS        | Latency (µs) | Ratio vs Photon |")
        print("|-------|------------------|------------|--------------|-----------------|")
        for r in tcp_pp_results:
            print(f"| {r['cores']}     | {r['server']:<16} | {r['qps']:>10,.0f} | {r['latency_us']:>10.0f}µs | {r.get('ratio', 1.0):>13.2f}x |")

    # 2. TCP Streaming
    tcp_stream_results = []
    for c in core_counts:
        for name in tcp_runtimes:
            raw_path = os.path.join(RESULTS_DIR, f"tcp_streaming_{name}_c{c}.raw.txt")
            if not os.path.exists(raw_path):
                continue
            with open(raw_path) as f:
                content = f.read()
            matches = re.findall(r"qps:\s*(\d+),\s*bw:\s*(\d+)\s*MB/s,\s*latency:\s*(\d+)\s*us", content)
            if matches:
                samples = matches[3:] if len(matches) >= 5 else matches
                avg_qps = sum(int(m[0]) for m in samples) / len(samples)
                avg_bw = sum(int(m[1]) for m in samples) / len(samples)
                avg_lat = sum(int(m[2]) for m in samples) / len(samples)
            else:
                avg_qps, avg_bw, avg_lat = 0.0, 0.0, 0.0
            tcp_stream_results.append({
                "cores": c,
                "server": name,
                "qps": avg_qps,
                "bw_mb": avg_bw,
                "latency_us": avg_lat,
            })

    if tcp_stream_results:
        stream_csv = os.path.join(RESULTS_DIR, "tcp_streaming_summary.csv")
        with open(stream_csv, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["cores", "server", "qps", "bw_mb", "latency_us", "ratio_vs_photon"])
            for c in core_counts:
                c_rows = [r for r in tcp_stream_results if r["cores"] == c]
                photon_bw = next((r["bw_mb"] for r in c_rows if r["server"] == "photon"), 1.0) or 1.0
                for r in c_rows:
                    ratio = r["bw_mb"] / photon_bw
                    r["ratio"] = ratio
                    w.writerow([r["cores"], r["server"], f"{r['qps']:.1f}", f"{r['bw_mb']:.1f}", f"{r['latency_us']:.1f}", f"{ratio:.2f}"])

        print("\n--- TCP STREAMING SUMMARY (30s, 100 conns, 64KB) ---")
        print("| Cores | Server           | Bandwidth (MB/s) | QPS        | Ratio vs Photon |")
        print("|-------|------------------|------------------|------------|-----------------|")
        for r in tcp_stream_results:
            print(f"| {r['cores']}     | {r['server']:<16} | {r['bw_mb']:>14.1f} MB/s | {r['qps']:>10,.0f} | {r.get('ratio', 1.0):>13.2f}x |")

    # 3. HTTP 22-byte body
    http_results = []
    for c in core_counts:
        for name in http_runtimes:
            raw_path = os.path.join(RESULTS_DIR, f"http_{name}_c{c}.raw.txt")
            if not os.path.exists(raw_path):
                continue
            with open(raw_path) as f:
                content = f.read()

            rps_m = re.search(r"Requests/sec:\s*([\d\.]+)", content)
            rps = float(rps_m.group(1)) if rps_m else 0.0

            bw_m = re.search(r"Transfer/sec:\s*([\d\.]+)\s*(\w+)", content)
            bw_mb = 0.0
            if bw_m:
                v = float(bw_m.group(1))
                u = bw_m.group(2).lower()
                bw_mb = v if "mb" in u else (v/1024.0 if "kb" in u else v*1024.0)

            lat_m = re.search(r"Latency\s+([\d\.]+)(\w+)", content)
            lat_avg_us = 0.0
            if lat_m:
                v = float(lat_m.group(1))
                u = lat_m.group(2).lower()
                lat_avg_us = v * 1000.0 if "ms" in u else (v if "us" in u else v * 1000000.0)

            p99_m = re.search(r"99%\s+([\d\.]+)(\w+)", content)
            p99_us = 0.0
            if p99_m:
                v = float(p99_m.group(1))
                u = p99_m.group(2).lower()
                p99_us = v * 1000.0 if "ms" in u else (v if "us" in u else v * 1000000.0)

            http_results.append({
                "cores": c,
                "server": name,
                "rps": rps,
                "bw_mb": bw_mb,
                "lat_avg_us": lat_avg_us,
                "p99_us": p99_us,
            })

    if http_results:
        http_csv = os.path.join(RESULTS_DIR, "http_summary.csv")
        with open(http_csv, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["cores", "server", "rps", "bw_mb", "lat_avg_us", "p99_us", "ratio_vs_photon"])
            for c in core_counts:
                c_rows = [r for r in http_results if r["cores"] == c]
                photon_rps = next((r["rps"] for r in c_rows if r["server"] == "photon"), 1.0) or 1.0
                for r in c_rows:
                    ratio = r["rps"] / photon_rps
                    r["ratio"] = ratio
                    w.writerow([r["cores"], r["server"], f"{r['rps']:.1f}", f"{r['bw_mb']:.2f}", f"{r['lat_avg_us']:.1f}", f"{r['p99_us']:.1f}", f"{ratio:.2f}"])

        print("\n--- HTTP 22-BYTE SUMMARY (30s, 100 conns) ---")
        print("| Cores | Server  | RPS        | Latency Avg (µs) | P99 (µs)   | Ratio vs Photon |")
        print("|-------|---------|------------|------------------|------------|-----------------|")
        for r in http_results:
            print(f"| {r['cores']}     | {r['server']:<7} | {r['rps']:>10,.0f} | {r['lat_avg_us']:>14.0f}µs | {r['p99_us']:>8.0f}µs | {r.get('ratio', 1.0):>13.2f}x |")

if __name__ == "__main__":
    phase = sys.argv[1] if len(sys.argv) > 1 else "all"
    if phase == "tcp-pp-1-2":
        run_tcp_benchmarks([1, 2], mode="pingpong")
    elif phase == "tcp-pp-4":
        run_tcp_benchmarks([4], mode="pingpong")
    elif phase == "tcp-pp-8":
        run_tcp_benchmarks([8], mode="pingpong")
    elif phase == "tcp-stream-1-2":
        run_tcp_benchmarks([1, 2], mode="streaming")
    elif phase == "tcp-stream-4":
        run_tcp_benchmarks([4], mode="streaming")
    elif phase == "tcp-stream-8":
        run_tcp_benchmarks([8], mode="streaming")
    elif phase == "http-1-2":
        run_http_benchmarks([1, 2], conns=100)
    elif phase == "http-4":
        run_http_benchmarks([4], conns=100)
    elif phase == "http-8":
        run_http_benchmarks([8], conns=100)
        run_http_benchmarks([8], conns=1000)
    elif phase == "udp":
        run_udp_benchmarks([1, 2, 4, 8])
    elif phase == "quic":
        run_quic_benchmarks([1, 2, 4, 8])
    elif phase == "summarize":
        summarize()
    else:
        print(f"Unknown phase {phase}. Use tcp-pp-1-2, tcp-pp-4, tcp-pp-8, tcp-stream-1-2, tcp-stream-4, tcp-stream-8, http-1-2, http-4, http-8, udp, quic, summarize.")
