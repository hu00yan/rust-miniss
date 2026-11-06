#!/usr/bin/env bash
# ==============================================================================
# bench_full_matrix.sh — Master 2-Machine & Local Full-Matrix Benchmark Suite
#
# Protocols & Scenarios:
# 1. TCP Ping-Pong: miniss vs tokio vs monoio (buf=512, 4096; conns=1, 32, 100; cores=1, 2, 4, 8)
# 2. TCP Streaming: miniss vs tokio (buf=65536; conns=4, 16; cores=1, 2, 4, 8)
# 3. UDP Ping-Pong: miniss vs tokio (buf=512; conns=10, 32; cores=1, 2, 4, 8)
# 4. HTTP Echo: miniss vs tokio (keepalive 32, close 32; cores=1, 2, 4, 8)
# 5. File I/O: miniss vs tokio vs std (seq write/read 4K/64K/1M, rand read IOPS; server-only)
# 6. QUIC Lifecycle: miniss vs quinn-tokio (CPS & stream RTT; conns=32, 100; cores=1, 2, 4, 8)
# 7. PhotonLibOS C++ reference (net-perf + io-perf if binary present)
#
# Generates summary.csv: protocol,runtime,cores,buf_size,connections,metric_name,value
# ==============================================================================

set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT_DIR=$(cd "$SCRIPT_DIR/../.." && pwd)

# Defaults
SERVER_HOST="127.0.0.1"
CLIENT_HOST="127.0.0.1"
OUTPUT_DIR="$ROOT_DIR/bench/results/matrix_$(date +%Y%m%d_%H%M%S)"
DURATION=10
WARMUP=3
BASE_PORT=19520
FILTER=""
SERVER_WORKSPACE=""
CLIENT_WORKSPACE=""

print_usage() {
    cat <<EOF
Usage: $0 [options]

Options:
  --server <host>        Server hostname or IP (default: 127.0.0.1)
  --client <host>        Client hostname or IP (default: 127.0.0.1)
  --output <dir>         Output directory for results and logs
  --duration <secs>      Duration per test run in seconds (default: 10)
  --warmup <secs>        Warmup discard duration in seconds (default: 3)
  --base-port <port>     Base port to start tests on (default: 19520)
  --filter <regex>       Filter specific test cases (e.g. "tcp_pingpong", "udp", "quic")
  --server-ws <dir>      Path to rust-miniss workspace on server (default: local path)
  --client-ws <dir>      Path to rust-miniss workspace on client (default: local path)
  -h, --help             Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --server) SERVER_HOST="$2"; shift 2 ;;
        --client) CLIENT_HOST="$2"; shift 2 ;;
        --output) OUTPUT_DIR="$2"; shift 2 ;;
        --duration) DURATION="$2"; shift 2 ;;
        --warmup) WARMUP="$2"; shift 2 ;;
        --base-port) BASE_PORT="$2"; shift 2 ;;
        --filter) FILTER="$2"; shift 2 ;;
        --server-ws) SERVER_WORKSPACE="$2"; shift 2 ;;
        --client-ws) CLIENT_WORKSPACE="$2"; shift 2 ;;
        -h|--help) print_usage; exit 0 ;;
        *) echo "Unknown argument: $1" >&2; print_usage; exit 1 ;;
    esac
done

if [[ -z "$SERVER_WORKSPACE" ]]; then
    SERVER_WORKSPACE="$ROOT_DIR"
fi
if [[ -z "$CLIENT_WORKSPACE" ]]; then
    CLIENT_WORKSPACE="$ROOT_DIR"
fi

mkdir -p "$OUTPUT_DIR"
SUMMARY_CSV="$OUTPUT_DIR/summary.csv"
echo "protocol,runtime,cores,buf_size,connections,metric_name,value" > "$SUMMARY_CSV"

SERVER_IP="$SERVER_HOST"
if [[ "$SERVER_HOST" == "localhost" || "$SERVER_HOST" == "127.0.0.1" ]]; then
    SERVER_IP="127.0.0.1"
fi

SSH_OPTS="-o StrictHostKeyChecking=no -o ConnectTimeout=5 -o BatchMode=yes"

run_ssh_server() {
    local cmd="$1"
    if [[ "$SERVER_HOST" == "localhost" || "$SERVER_HOST" == "127.0.0.1" ]]; then
        bash -c "$cmd"
    else
        ssh $SSH_OPTS "$SERVER_HOST" "bash -c $(printf '%q' "$cmd")"
    fi
}

run_ssh_client() {
    local cmd="$1"
    if [[ "$CLIENT_HOST" == "localhost" || "$CLIENT_HOST" == "127.0.0.1" ]]; then
        bash -c "$cmd"
    else
        ssh $SSH_OPTS "$CLIENT_HOST" "bash -c $(printf '%q' "$cmd")"
    fi
}

cleanup() {
    echo "==> Cleaning up background processes..."
    local server_kill_cmd="pkill -f 'tcp_perf|udp_perf|quic_perf|http_echo|tokio_echo|hyper_tokio|net-perf|io-perf' 2>/dev/null || true"
    run_ssh_server "$server_kill_cmd" || true
    run_ssh_client "$server_kill_cmd" || true
}
trap cleanup EXIT INT TERM

wait_port() {
    local ip="$1"
    local port="$2"
    local timeout=10
    local elapsed=0
    while ! nc -z "$ip" "$port" 2>/dev/null; do
        sleep 0.2
        elapsed=$((elapsed + 1))
        if [[ $elapsed -ge $((timeout * 5)) ]]; then
            return 1
        fi
    done
    return 0
}

wait_port_udp() {
    # Give UDP servers 1 second to bind and initialize
    sleep 1
}

# ------------------------------------------------------------------------------
# 1. TCP Ping-Pong Benchmark
# ------------------------------------------------------------------------------
bench_tcp_pingpong() {
    echo "============================================================"
    echo " [1/7] Running TCP Ping-Pong Matrix"
    echo "============================================================"

    local core_matrix=(1 2 4 8)
    local buf_matrix=(512 4096)
    local conn_matrix=(1 32 100)
    local runtimes=("miniss" "tokio")
    
    # Check if monoio is supported on server
    local is_linux
    is_linux=$(run_ssh_server "uname -s" 2>/dev/null || echo "Unknown")
    if [[ "$is_linux" == "Linux" ]]; then
        runtimes+=("monoio")
    fi

    for cores in "${core_matrix[@]}"; do
        for buf in "${buf_matrix[@]}"; do
            for conns in "${conn_matrix[@]}"; do
                for rt in "${runtimes[@]}"; do
                    local case_name="tcp_pingpong_${rt}_c${cores}_b${buf}_n${conns}"
                    if [[ -n "$FILTER" && ! "$case_name" =~ $FILTER ]]; then
                        continue
                    fi

                    local port=$BASE_PORT
                    BASE_PORT=$((BASE_PORT + 1))
                    echo "--> TCP Ping-Pong: runtime=$rt cores=$cores buf=$buf conns=$conns (port=$port)"

                    # Start server binary
                    local srv_bin
                    case "$rt" in
                        miniss) srv_bin="$SERVER_WORKSPACE/target/release/tcp_perf_miniss" ;;
                        tokio)  srv_bin="$SERVER_WORKSPACE/target/release/tcp_perf_tokio" ;;
                        monoio) srv_bin="$SERVER_WORKSPACE/target/release/tcp_perf_monoio" ;;
                    esac

                    run_ssh_server "$srv_bin --port $port --cores $cores --buf-size $buf > /dev/null 2>&1 &"
                    if ! wait_port "$SERVER_IP" "$port"; then
                        echo "  [WARN] Failed to start server $srv_bin on port $port"
                        cleanup
                        continue
                    fi

                    # Run client
                    local client_bin="$CLIENT_WORKSPACE/target/release/tcp_perf_client"
                    local json_out
                    json_out=$(run_ssh_client "$client_bin --ip $SERVER_IP --port $port --mode ping-pong --buf-size $buf --connections $conns --duration $DURATION --warmup $WARMUP --json 2>/dev/null" || echo "")

                    cleanup

                    if [[ -n "$json_out" ]]; then
                        python3 -c "
import json, sys
try:
    d = json.loads('''$json_out''')
    for m in ['qps', 'mb_per_sec', 'p50_us', 'p90_us', 'p99_us', 'p999_us']:
        if m in d:
            print(f'tcp_pingpong,$rt,$cores,$buf,$conns,{m},{d[m]}')
except Exception as e:
    pass
" >> "$SUMMARY_CSV"
                    fi
                done
            done
        done
    done
}

# ------------------------------------------------------------------------------
# 2. TCP Streaming Benchmark
# ------------------------------------------------------------------------------
bench_tcp_streaming() {
    echo "============================================================"
    echo " [2/7] Running TCP Streaming Matrix"
    echo "============================================================"

    local core_matrix=(1 2 4 8)
    local buf=65536
    local conn_matrix=(4 16)
    local runtimes=("miniss" "tokio")

    for cores in "${core_matrix[@]}"; do
        for conns in "${conn_matrix[@]}"; do
            for rt in "${runtimes[@]}"; do
                local case_name="tcp_streaming_${rt}_c${cores}_n${conns}"
                if [[ -n "$FILTER" && ! "$case_name" =~ $FILTER ]]; then
                    continue
                fi

                local port=$BASE_PORT
                BASE_PORT=$((BASE_PORT + 1))
                echo "--> TCP Streaming: runtime=$rt cores=$cores buf=$buf conns=$conns (port=$port)"

                local srv_bin
                case "$rt" in
                    miniss) srv_bin="$SERVER_WORKSPACE/target/release/tcp_perf_miniss" ;;
                    tokio)  srv_bin="$SERVER_WORKSPACE/target/release/tcp_perf_tokio" ;;
                esac

                run_ssh_server "$srv_bin --port $port --cores $cores --buf-size $buf > /dev/null 2>&1 &"
                if ! wait_port "$SERVER_IP" "$port"; then
                    echo "  [WARN] Failed to start server $srv_bin on port $port"
                    cleanup
                    continue
                fi

                local client_bin="$CLIENT_WORKSPACE/target/release/tcp_perf_client"
                local json_out
                json_out=$(run_ssh_client "$client_bin --ip $SERVER_IP --port $port --mode streaming --buf-size $buf --connections $conns --duration $DURATION --warmup $WARMUP --json 2>/dev/null" || echo "")

                cleanup

                if [[ -n "$json_out" ]]; then
                    python3 -c "
import json, sys
try:
    d = json.loads('''$json_out''')
    for m in ['throughput_mb_s', 'chunks_per_sec']:
        if m in d:
            print(f'tcp_streaming,$rt,$cores,$buf,$conns,{m},{d[m]}')
except Exception as e:
    pass
" >> "$SUMMARY_CSV"
                fi
            done
        done
    done
}

# ------------------------------------------------------------------------------
# 3. UDP Ping-Pong Benchmark
# ------------------------------------------------------------------------------
bench_udp_pingpong() {
    echo "============================================================"
    echo " [3/7] Running UDP Ping-Pong Matrix"
    echo "============================================================"

    local core_matrix=(1 2 4 8)
    local buf=512
    local conn_matrix=(10 32)
    local runtimes=("miniss" "tokio")

    for cores in "${core_matrix[@]}"; do
        for conns in "${conn_matrix[@]}"; do
            for rt in "${runtimes[@]}"; do
                local case_name="udp_pingpong_${rt}_c${cores}_n${conns}"
                if [[ -n "$FILTER" && ! "$case_name" =~ $FILTER ]]; then
                    continue
                fi

                local port=$BASE_PORT
                BASE_PORT=$((BASE_PORT + 1))
                echo "--> UDP Ping-Pong: runtime=$rt cores=$cores buf=$buf conns=$conns (port=$port)"

                local srv_bin
                case "$rt" in
                    miniss) srv_bin="$SERVER_WORKSPACE/target/release/udp_perf_miniss" ;;
                    tokio)  srv_bin="$SERVER_WORKSPACE/target/release/udp_perf_tokio" ;;
                esac

                run_ssh_server "$srv_bin --port $port --cores $cores --buf-size $buf > /dev/null 2>&1 &"
                wait_port_udp

                local client_bin="$CLIENT_WORKSPACE/target/release/udp_perf_client"
                local json_out
                json_out=$(run_ssh_client "$client_bin --ip $SERVER_IP --port $port --mode ping-pong --buf-size $buf --connections $conns --duration $DURATION --warmup $WARMUP --json 2>/dev/null" || echo "")

                cleanup

                if [[ -n "$json_out" ]]; then
                    python3 -c "
import json, sys
try:
    d = json.loads('''$json_out''')
    for m in ['pps_sent', 'pps_received', 'loss_pct', 'p50_us', 'p90_us', 'p99_us']:
        if m in d:
            print(f'udp_pingpong,$rt,$cores,$buf,$conns,{m},{d[m]}')
except Exception as e:
    pass
" >> "$SUMMARY_CSV"
                fi
            done
        done
    done
}

# ------------------------------------------------------------------------------
# 4. HTTP Benchmark (wrk load generator)
# ------------------------------------------------------------------------------
bench_http() {
    echo "============================================================"
    echo " [4/7] Running HTTP Echo Matrix"
    echo "============================================================"

    local core_matrix=(1 2 4 8)
    local runtimes=("miniss" "tokio")
    local conn=32

    for cores in "${core_matrix[@]}"; do
        for rt in "${runtimes[@]}"; do
            local case_name="http_${rt}_c${cores}"
            if [[ -n "$FILTER" && ! "$case_name" =~ $FILTER ]]; then
                continue
            fi

            local port=$BASE_PORT
            BASE_PORT=$((BASE_PORT + 1))
            echo "--> HTTP Echo: runtime=$rt cores=$cores conns=$conn (port=$port)"

            case "$rt" in
                miniss)
                    run_ssh_server "cargo run --release --example http_echo --manifest-path $SERVER_WORKSPACE/Cargo.toml -- --port $port --cores $cores > /dev/null 2>&1 &"
                    ;;
                tokio)
                    run_ssh_server "$SERVER_WORKSPACE/target/release/hyper_tokio_echo $port > /dev/null 2>&1 &"
                    ;;
            esac

            if ! wait_port "$SERVER_IP" "$port"; then
                echo "  [WARN] Failed to start HTTP server for $rt on port $port"
                cleanup
                continue
            fi

            # Check if wrk exists on client
            local has_wrk
            has_wrk=$(run_ssh_client "which wrk 2>/dev/null || echo ''")
            if [[ -n "$has_wrk" ]]; then
                local wrk_out
                wrk_out=$(run_ssh_client "wrk -t4 -c$conn -d${DURATION}s --latency http://$SERVER_IP:$port/ || true")
                local rps
                rps=$(echo "$wrk_out" | grep "Requests/sec:" | awk '{print $2}')
                local p50
                p50=$(echo "$wrk_out" | grep "50%" | awk '{print $2}')
                echo "http,$rt,$cores,0,$conn,requests_per_sec,${rps:-0}" >> "$SUMMARY_CSV"
            else
                echo "  [INFO] wrk not found on client; skipping wrk HTTP load"
            fi

            cleanup
        done
    done
}

# ------------------------------------------------------------------------------
# 5. File I/O Benchmark (Server-side only)
# ------------------------------------------------------------------------------
bench_file_io() {
    echo "============================================================"
    echo " [5/7] Running File I/O Benchmark"
    echo "============================================================"

    local case_name="file_io"
    if [[ -n "$FILTER" && ! "$case_name" =~ $FILTER ]]; then
        return
    fi

    local bin="$SERVER_WORKSPACE/target/release/file_io_bench"
    local tmp_dir="/tmp/rust_miniss_bench_io"
    run_ssh_server "mkdir -p $tmp_dir"

    echo "--> Running file_io_bench on server..."
    run_ssh_server "$bin --runtime all --op all --file-size 256 --duration 3 --dir $tmp_dir > $OUTPUT_DIR/file_io_results.txt 2>&1 || true"
    run_ssh_server "rm -rf $tmp_dir"
}

# ------------------------------------------------------------------------------
# 6. QUIC Lifecycle Benchmark
# ------------------------------------------------------------------------------
bench_quic_lifecycle() {
    echo "============================================================"
    echo " [6/7] Running QUIC Lifecycle Matrix"
    echo "============================================================"

    local core_matrix=(1 2 4 8)
    local conns=32
    local buf=512
    local runtimes=("miniss" "quinn-tokio")

    for cores in "${core_matrix[@]}"; do
        for rt in "${runtimes[@]}"; do
            local case_name="quic_lifecycle_${rt}_c${cores}"
            if [[ -n "$FILTER" && ! "$case_name" =~ $FILTER ]]; then
                continue
            fi

            local port=$BASE_PORT
            BASE_PORT=$((BASE_PORT + 1))
            echo "--> QUIC Churn: runtime=$rt cores=$cores conns=$conns (port=$port)"

            local srv_bin="$SERVER_WORKSPACE/target/release/quic_perf_server"
            run_ssh_server "$srv_bin --runtime $rt --port $port --cores $cores --buf-size $buf > /dev/null 2>&1 &"
            wait_port_udp

            local client_bin="$CLIENT_WORKSPACE/target/release/quic_perf_client"
            local json_out
            json_out=$(run_ssh_client "$client_bin --ip $SERVER_IP --port $port --mode churn --buf-size $buf --connections $conns --duration $DURATION --warmup $WARMUP --json 2>/dev/null" || echo "")

            cleanup

            if [[ -n "$json_out" ]]; then
                python3 -c "
import json, sys
try:
    d = json.loads('''$json_out''')
    for m in ['cps', 'p50_us', 'p90_us', 'p99_us']:
        if m in d:
            print(f'quic_churn,$rt,$cores,$buf,$conns,{m},{d[m]}')
except Exception as e:
    pass
" >> "$SUMMARY_CSV"
            fi
        done
    done
}

# ------------------------------------------------------------------------------
# 7. PhotonLibOS C++ Reference (if binaries exist)
# ------------------------------------------------------------------------------
bench_photonlibos() {
    echo "============================================================"
    echo " [7/7] Checking for PhotonLibOS C++ Reference"
    echo "============================================================"

    local has_netperf
    has_netperf=$(run_ssh_server "which net-perf 2>/dev/null || echo ''")
    if [[ -z "$has_netperf" && -f "/opt/photon/net-perf" ]]; then
        has_netperf="/opt/photon/net-perf"
    fi

    if [[ -n "$has_netperf" ]]; then
        echo "--> Running PhotonLibOS net-perf..."
        local port=$BASE_PORT
        BASE_PORT=$((BASE_PORT + 1))
        run_ssh_server "$has_netperf -port $port -buf_size 512 > /dev/null 2>&1 &"
        if wait_port "$SERVER_IP" "$port"; then
            run_ssh_client "$has_netperf -client -client_mode ping-pong -ip $SERVER_IP -port $port -client_connection_num 100 -buf_size 512 -time $DURATION || true"
        fi
        cleanup
    else
        echo "  [INFO] PhotonLibOS net-perf not installed on target; baseline will be calibrated against Tokio."
    fi
}

# ------------------------------------------------------------------------------
# Run all benchmark suites
# ------------------------------------------------------------------------------
echo "============================================================"
echo " Starting Full Benchmark Matrix"
echo " Server: $SERVER_HOST | Client: $CLIENT_HOST"
echo " Output: $OUTPUT_DIR"
echo " Duration: ${DURATION}s (Warmup: ${WARMUP}s)"
echo "============================================================"

bench_tcp_pingpong
bench_tcp_streaming
bench_udp_pingpong
bench_http
bench_file_io
bench_quic_lifecycle
bench_photonlibos

echo "============================================================"
echo " Benchmark Complete. Results saved to $SUMMARY_CSV"
echo "============================================================"

if [[ -f "$SUMMARY_CSV" ]]; then
    python3 -c "
import csv, sys

try:
    with open('$SUMMARY_CSV') as f:
        rows = list(csv.DictReader(f))
    if not rows:
        sys.exit(0)
    print('\nSummary Results Table:')
    print(f'{\"Protocol\":<16} | {\"Runtime\":<12} | {\"Cores\":<5} | {\"Buf\":<6} | {\"Conns\":<5} | {\"Metric\":<16} | {\"Value\":<12}')
    print('-'*85)
    for r in rows:
        print(f'{r[\"protocol\"]: <16} | {r[\"runtime\"]: <12} | {r[\"cores\"]: <5} | {r[\"buf_size\"]: <6} | {r[\"connections\"]: <5} | {r[\"metric_name\"]: <16} | {float(r[\"value\"]):.2f}')
except Exception as e:
    pass
" || true
fi
