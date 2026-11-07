#!/usr/bin/env python3
"""
Definitive, interleaved HTTP benchmark suite across:
- miniss
- monoio
- tokio
- compio

Phase 1: Warmup & CPU Saturation Verification (with quick mpstat check)
Phase 2: Full Monitoring Teardown (ZERO background monitoring during measurement)
Phase 3: Official 30s Measured Runs with Order-Swapped Interleaving:
  - Round 1: miniss -> monoio -> tokio -> compio
  - Round 2: compio -> tokio -> monoio -> miniss
"""

import subprocess
import time
import re
import sys
import json

SERVER_SSH = "boxd@miniss-server.nyc.boxd.sh"
CLIENT_SSH = "boxd@miniss-client.nyc.boxd.sh"
SERVER_IP = "10.122.107.49"
PORT = 8080

RUNTIMES = {
    "miniss": {
        "bin": "~/rust-miniss/target/release/examples/http_echo",
    },
    "monoio": {
        "bin": "~/rust-miniss/bench/runtime_comparison/target/release/monoio_echo",
    },
    "tokio": {
        "bin": "~/rust-miniss/bench/runtime_comparison/target/release/tokio_echo",
    },
    "compio": {
        "bin": "~/rust-miniss/bench/runtime_comparison/target/release/compio_echo",
    },
}

def ssh(host, cmd, timeout=90):
    full_cmd = ["ssh", "-o", "StrictHostKeyChecking=no", "-o", "ConnectTimeout=10", host, cmd]
    res = subprocess.run(full_cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=timeout)
    return res.returncode, res.stdout, res.stderr

def kill_servers():
    ssh(SERVER_SSH, "killall -9 http_echo monoio_echo tokio_echo compio_echo mpstat vmstat 2>/dev/null || true")
    ssh(CLIENT_SSH, "killall -9 wrk 2>/dev/null || true")
    time.sleep(1)

def wait_for_server():
    for _ in range(30):
        rc, out, _ = ssh(SERVER_SSH, f"ss -ltn 'sport = :{PORT}' | grep ':{PORT}'")
        if rc == 0 and f":{PORT}" in out:
            return True
        time.sleep(0.2)
    return False

def parse_wrk_output(output):
    """
    Parse wrk output:
    Requests/sec: 340342.63
    Latency     7.75ms
    99%        22.85ms
    """
    rps_match = re.search(r"Requests/sec:\s+([\d\.]+)", output)
    rps = float(rps_match.group(1)) if rps_match else 0.0

    avg_lat_match = re.search(r"Latency\s+([\d\.]+)(us|ms|s)", output)
    avg_lat_ms = 0.0
    if avg_lat_match:
        val = float(avg_lat_match.group(1))
        unit = avg_lat_match.group(2)
        if unit == "us": avg_lat_ms = val / 1000.0
        elif unit == "ms": avg_lat_ms = val
        elif unit == "s": avg_lat_ms = val * 1000.0

    p99_match = re.search(r"99%\s+([\d\.]+)(us|ms|s)", output)
    p99_ms = 0.0
    if p99_match:
        val = float(p99_match.group(1))
        unit = p99_match.group(2)
        if unit == "us": p99_ms = val / 1000.0
        elif unit == "ms": p99_ms = val
        elif unit == "s": p99_ms = val * 1000.0

    return rps, avg_lat_ms, p99_ms

def run_single_core_round(rt_name):
    """
    Scenario B: 1-Core Duel.
    Server: 1 core.
    Client: 8 threads, 1000 connections.
    """
    kill_servers()
    rt = RUNTIMES[rt_name]
    start_cmd = f"nohup {rt['bin']} --addr 0.0.0.0:{PORT} --cores 1 > /tmp/server_{rt_name}.log 2>&1 </dev/null &"
    ssh(SERVER_SSH, start_cmd)
    if not wait_for_server():
        print(f"FAILED to start {rt_name} on 1 core!")
        return None

    # Warmup 3s
    ssh(CLIENT_SSH, f"wrk -t 8 -c 1000 -d 3s -s /home/boxd/pipeline8.lua http://{SERVER_IP}:{PORT}/")
    time.sleep(1)

    # Official 30s run (ZERO monitoring)
    print(f"    Running 30s measured test for {rt_name} (1 core, 1000 conns)...")
    cmd = f"wrk -t 8 -c 1000 -d 30s -s /home/boxd/pipeline8.lua --latency http://{SERVER_IP}:{PORT}/"
    rc, stdout, stderr = ssh(CLIENT_SSH, cmd, timeout=45)
    kill_servers()
    time.sleep(1)

    rps, avg_lat, p99_lat = parse_wrk_output(stdout)
    print(f"    -> {rt_name} (1-core): {rps:,.0f} RPS | Avg: {avg_lat:.2f}ms | P99: {p99_lat:.2f}ms")
    return {"rps": rps, "avg_lat": avg_lat, "p99_lat": p99_lat}

def run_multi_core_round(rt_name, conns=4000):
    """
    Scenario A: 8-Core Full Saturation.
    Server: 8 cores.
    Client: 4 parallel wrk processes (each 2 threads, conns//4 connections = 1000 conns).
    """
    kill_servers()
    rt = RUNTIMES[rt_name]
    start_cmd = f"nohup {rt['bin']} --addr 0.0.0.0:{PORT} --cores 8 > /tmp/server_{rt_name}.log 2>&1 </dev/null &"
    ssh(SERVER_SSH, start_cmd)
    if not wait_for_server():
        print(f"FAILED to start {rt_name} on 8 cores!")
        return None

    # Warmup 3s with 1 wrk
    ssh(CLIENT_SSH, f"wrk -t 8 -c 1000 -d 3s -s /home/boxd/pipeline8.lua http://{SERVER_IP}:{PORT}/")
    time.sleep(1)

    # 4 parallel wrk processes pinned across client cores
    # 4 * 1000 = 4,000 connections
    conns_per_proc = conns // 4
    client_cmd = f"""
    rm -f /tmp/wrk_*.log
    taskset -c 0,1 wrk -t 2 -c {conns_per_proc} -d 30s -s /home/boxd/pipeline8.lua --latency http://{SERVER_IP}:{PORT}/ > /tmp/wrk_0.log 2>&1 &
    taskset -c 2,3 wrk -t 2 -c {conns_per_proc} -d 30s -s /home/boxd/pipeline8.lua --latency http://{SERVER_IP}:{PORT}/ > /tmp/wrk_1.log 2>&1 &
    taskset -c 4,5 wrk -t 2 -c {conns_per_proc} -d 30s -s /home/boxd/pipeline8.lua --latency http://{SERVER_IP}:{PORT}/ > /tmp/wrk_2.log 2>&1 &
    taskset -c 6,7 wrk -t 2 -c {conns_per_proc} -d 30s -s /home/boxd/pipeline8.lua --latency http://{SERVER_IP}:{PORT}/ > /tmp/wrk_3.log 2>&1 &
    wait
    """
    print(f"    Running 30s measured test for {rt_name} (8 cores, 4x wrk, total {conns} conns)...")
    rc, stdout, stderr = ssh(CLIENT_SSH, client_cmd, timeout=50)

    # Collect and aggregate 4 wrk outputs
    rc, combined_logs, _ = ssh(CLIENT_SSH, "cat /tmp/wrk_0.log /tmp/wrk_1.log /tmp/wrk_2.log /tmp/wrk_3.log")
    kill_servers()
    time.sleep(1)

    # Sum RPS, average latencies
    total_rps = 0.0
    lats = []
    p99s = []
    for block in combined_logs.split("Running 30s test"):
        if not block.strip(): continue
        rps, avg_lat, p99 = parse_wrk_output("Running 30s test" + block)
        if rps > 0:
            total_rps += rps
            lats.append(avg_lat)
            p99s.append(p99)

    avg_lat = sum(lats)/len(lats) if lats else 0.0
    p99_lat = max(p99s) if p99s else 0.0

    print(f"    -> {rt_name} (8-core): {total_rps:,.0f} RPS | Avg: {avg_lat:.2f}ms | P99: {p99_lat:.2f}ms")
    return {"rps": total_rps, "avg_lat": avg_lat, "p99_lat": p99_lat}

def main():
    print("="*70)
    print("DEFINITIVE HTTP BENCHMARK SUITE")
    print("Runtimes: miniss, monoio, tokio, compio")
    print("="*70)

    # ─────────────────────────────────────────────────────────────────────────
    # Calibration Check: Verify 100% CPU Saturation
    # ─────────────────────────────────────────────────────────────────────────
    print("\n[Phase 1] Calibrating & Verifying CPU Saturation...")
    kill_servers()
    # Test Miniss on 1-core to verify 1-core hits 100%
    ssh(SERVER_SSH, f"nohup {RUNTIMES['miniss']['bin']} --addr 0.0.0.0:{PORT} --cores 1 > /tmp/calib.log 2>&1 </dev/null &")
    wait_for_server()
    # Start background mpstat for 4 seconds during load
    ssh(SERVER_SSH, "nohup mpstat 1 4 > /tmp/mpstat_1core.log 2>&1 </dev/null &")
    ssh(CLIENT_SSH, f"wrk -t 8 -c 1000 -d 5s -s /home/boxd/pipeline8.lua http://{SERVER_IP}:{PORT}/")
    time.sleep(1)
    rc, mp_1c, _ = ssh(SERVER_SSH, "cat /tmp/mpstat_1core.log | tail -n 2")
    print("  1-Core Calibration Server CPU Status:")
    print(" ", mp_1c.strip())

    # Test Miniss on 8-core with 4,000 conns to verify 8-core saturation
    kill_servers()
    ssh(SERVER_SSH, f"nohup {RUNTIMES['miniss']['bin']} --addr 0.0.0.0:{PORT} --cores 8 > /tmp/calib8.log 2>&1 </dev/null &")
    wait_for_server()
    ssh(SERVER_SSH, "nohup mpstat 1 4 > /tmp/mpstat_8core.log 2>&1 </dev/null &")
    # Launch 4 wrk processes for 5 seconds
    calib_cmd = f"""
    taskset -c 0,1 wrk -t 2 -c 1000 -d 5s -s /home/boxd/pipeline8.lua http://{SERVER_IP}:{PORT}/ > /dev/null 2>&1 &
    taskset -c 2,3 wrk -t 2 -c 1000 -d 5s -s /home/boxd/pipeline8.lua http://{SERVER_IP}:{PORT}/ > /dev/null 2>&1 &
    taskset -c 4,5 wrk -t 2 -c 1000 -d 5s -s /home/boxd/pipeline8.lua http://{SERVER_IP}:{PORT}/ > /dev/null 2>&1 &
    taskset -c 6,7 wrk -t 2 -c 1000 -d 5s -s /home/boxd/pipeline8.lua http://{SERVER_IP}:{PORT}/ > /dev/null 2>&1 &
    wait
    """
    ssh(CLIENT_SSH, calib_cmd)
    time.sleep(1)
    rc, mp_8c, _ = ssh(SERVER_SSH, "cat /tmp/mpstat_8core.log | tail -n 2")
    print("  8-Core Calibration Server CPU Status (4,000 conns):")
    print(" ", mp_8c.strip())

    # TEARDOWN ALL MONITORING
    kill_servers()
    print("\n[Phase 2] All monitoring killed and torn down. Entering pure measurement window.")

    # ─────────────────────────────────────────────────────────────────────────
    # SCENARIO B: 1-Core Duel (2 rounds, order swapped)
    # ─────────────────────────────────────────────────────────────────────────
    print("\n" + "="*70)
    print("SCENARIO B: 1-CORE DUEL (Client 8 cores, 1000 conns -> Server 1 core)")
    print("="*70)
    order_r1 = ["miniss", "monoio", "tokio", "compio"]
    order_r2 = ["compio", "tokio", "monoio", "miniss"]

    results_1c = {name: [] for name in order_r1}

    print("\n-- Round 1 (Forward Order) --")
    for name in order_r1:
        res = run_single_core_round(name)
        if res: results_1c[name].append(res)

    print("\n-- Round 2 (Reverse Order) --")
    for name in order_r2:
        res = run_single_core_round(name)
        if res: results_1c[name].append(res)

    # ─────────────────────────────────────────────────────────────────────────
    # SCENARIO A: 8-Core Full Saturation (2 rounds, order swapped, 4,000 conns)
    # ─────────────────────────────────────────────────────────────────────────
    print("\n" + "="*70)
    print("SCENARIO A: 8-CORE FULL SATURATION (Client 4x wrk, 4000 conns -> Server 8 cores)")
    print("="*70)
    results_8c = {name: [] for name in order_r1}

    print("\n-- Round 1 (Forward Order) --")
    for name in order_r1:
        res = run_multi_core_round(name, conns=4000)
        if res: results_8c[name].append(res)

    print("\n-- Round 2 (Reverse Order) --")
    for name in order_r2:
        res = run_multi_core_round(name, conns=4000)
        if res: results_8c[name].append(res)

    kill_servers()

    # ─────────────────────────────────────────────────────────────────────────
    # Summary Output
    # ─────────────────────────────────────────────────────────────────────────
    print("\n" + "="*70)
    print("DEFINITIVE RESULTS SUMMARY (Averaged across 2 order-swapped rounds)")
    print("="*70)

    print("\n[Scenario B: 1-Core Duel]")
    print(f"{'Runtime':<10} | {'RPS (Mean)':>12} | {'Avg Latency':>12} | {'P99 Latency':>12}")
    print("-" * 55)
    summary_1c = {}
    for name in ["miniss", "monoio", "tokio", "compio"]:
        runs = results_1c[name]
        if runs:
            mean_rps = sum(r["rps"] for r in runs) / len(runs)
            mean_avg_lat = sum(r["avg_lat"] for r in runs) / len(runs)
            mean_p99_lat = sum(r["p99_lat"] for r in runs) / len(runs)
            summary_1c[name] = {"rps": mean_rps, "avg_lat": mean_avg_lat, "p99_lat": mean_p99_lat}
            print(f"{name:<10} | {mean_rps:>12,.0f} | {mean_avg_lat:>10.2f} ms | {mean_p99_lat:>10.2f} ms")

    print("\n[Scenario A: 8-Core Saturation (4,000 conns)]")
    print(f"{'Runtime':<10} | {'RPS (Mean)':>12} | {'Avg Latency':>12} | {'P99 Latency':>12}")
    print("-" * 55)
    summary_8c = {}
    for name in ["miniss", "monoio", "tokio", "compio"]:
        runs = results_8c[name]
        if runs:
            mean_rps = sum(r["rps"] for r in runs) / len(runs)
            mean_avg_lat = sum(r["avg_lat"] for r in runs) / len(runs)
            mean_p99_lat = sum(r["p99_lat"] for r in runs) / len(runs)
            summary_8c[name] = {"rps": mean_rps, "avg_lat": mean_avg_lat, "p99_lat": mean_p99_lat}
            print(f"{name:<10} | {mean_rps:>12,.0f} | {mean_avg_lat:>10.2f} ms | {mean_p99_lat:>10.2f} ms")

    # Save to json for report generation
    with open("/tmp/definitive_http_results.json", "w") as f:
        json.dump({"scenario_1c": summary_1c, "scenario_8c": summary_8c}, f, indent=2)

if __name__ == "__main__":
    main()
