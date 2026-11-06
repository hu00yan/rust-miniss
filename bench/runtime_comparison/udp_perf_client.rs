//! udp_perf_client — high-precision UDP benchmark loader.
//!
//! Supports:
//! - Ping-Pong mode: measures event loop round-trip latency (p50/p90/p99/p999) and QPS
//! - Flood mode: saturates throughput, measures PPS sent, PPS received, and packet loss %
//!
//! Features warmup discard (default 3s) for fair steady-state measurement.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BenchMode {
    PingPong,
    Flood,
}

struct LatencyHistogram {
    // 0 to 100,000 microseconds (0 to 100ms) with 1µs resolution
    // index 100,001 is overflow bucket
    buckets: Vec<AtomicU64>,
    sum_us: AtomicU64,
    min_us: AtomicU64,
    max_us: AtomicU64,
    count: AtomicU64,
}

impl LatencyHistogram {
    fn new() -> Self {
        let size = 100_002;
        let mut buckets = Vec::with_capacity(size);
        for _ in 0..size {
            buckets.push(AtomicU64::new(0));
        }
        Self {
            buckets,
            sum_us: AtomicU64::new(0),
            min_us: AtomicU64::new(u64::MAX),
            max_us: AtomicU64::new(0),
            count: AtomicU64::new(0),
        }
    }

    fn record(&self, us: u64) {
        let idx = (us as usize).min(self.buckets.len() - 1);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(us, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);

        let mut cur = self.min_us.load(Ordering::Relaxed);
        while us < cur {
            match self.min_us.compare_exchange_weak(cur, us, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }

        let mut cur = self.max_us.load(Ordering::Relaxed);
        while us > cur {
            match self.max_us.compare_exchange_weak(cur, us, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    fn reset(&self) {
        for bucket in &self.buckets {
            bucket.store(0, Ordering::Relaxed);
        }
        self.sum_us.store(0, Ordering::Relaxed);
        self.min_us.store(u64::MAX, Ordering::Relaxed);
        self.max_us.store(0, Ordering::Relaxed);
        self.count.store(0, Ordering::Relaxed);
    }

    fn percentiles(&self) -> (f64, u64, u64, u64, u64, u64, u64, u64) {
        let total = self.count.load(Ordering::Relaxed);
        if total == 0 {
            return (0.0, 0, 0, 0, 0, 0, 0, 0);
        }

        let avg = self.sum_us.load(Ordering::Relaxed) as f64 / total as f64;
        let min = self.min_us.load(Ordering::Relaxed);
        let max = self.max_us.load(Ordering::Relaxed);

        let p50_target = (total as f64 * 0.50) as u64;
        let p75_target = (total as f64 * 0.75) as u64;
        let p90_target = (total as f64 * 0.90) as u64;
        let p99_target = (total as f64 * 0.99) as u64;
        let p999_target = (total as f64 * 0.999) as u64;

        let mut cum = 0u64;
        let mut p50 = max;
        let mut p75 = max;
        let mut p90 = max;
        let mut p99 = max;
        let mut p999 = max;

        for (us, bucket) in self.buckets.iter().enumerate() {
            cum += bucket.load(Ordering::Relaxed);
            if p50 == max && cum >= p50_target {
                p50 = us as u64;
            }
            if p75 == max && cum >= p75_target {
                p75 = us as u64;
            }
            if p90 == max && cum >= p90_target {
                p90 = us as u64;
            }
            if p99 == max && cum >= p99_target {
                p99 = us as u64;
            }
            if p999 == max && cum >= p999_target {
                p999 = us as u64;
                break;
            }
        }

        (avg, min, p50, p75, p90, p99, p999, max)
    }
}

struct Config {
    mode: BenchMode,
    addr: SocketAddr,
    buf_size: usize,
    connections: usize,
    pps: u64,
    duration_secs: u64,
    warmup_secs: u64,
    json: bool,
    csv: bool,
}

fn parse_config() -> Config {
    let mut mode = BenchMode::PingPong;
    let mut ip = "127.0.0.1".to_string();
    let mut port = 9527u16;
    let mut buf_size = 512usize;
    let mut connections = 10usize;
    let mut pps = 0u64; // 0 = unlimited
    let mut duration_secs = 10u64;
    let mut warmup_secs = 3u64;
    let mut json = false;
    let mut csv = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mode" | "-client_mode" | "-m" => {
                if let Some(v) = args.next() {
                    match v.to_lowercase().as_str() {
                        "ping-pong" | "pingpong" => mode = BenchMode::PingPong,
                        "flood" => mode = BenchMode::Flood,
                        other => eprintln!("Unknown mode {other:?}, using ping-pong"),
                    }
                }
            }
            "--addr" | "-a" => {
                if let Some(v) = args.next() {
                    if let Ok(addr) = v.parse::<SocketAddr>() {
                        ip = addr.ip().to_string();
                        port = addr.port();
                    }
                }
            }
            "--port" | "-port" | "-p" => {
                if let Some(v) = args.next() {
                    port = v.parse().unwrap_or(port);
                }
            }
            "--ip" | "-ip" => {
                if let Some(v) = args.next() {
                    ip = v;
                }
            }
            "--buf-size" | "-buf_size" | "-b" => {
                if let Some(v) = args.next() {
                    buf_size = v.parse().unwrap_or(buf_size);
                }
            }
            "--connections" | "-client_connection_num" | "-c" => {
                if let Some(v) = args.next() {
                    connections = v.parse().unwrap_or(connections);
                }
            }
            "--pps" => {
                if let Some(v) = args.next() {
                    pps = v.parse().unwrap_or(0);
                }
            }
            "--duration" | "-duration" | "-d" => {
                if let Some(v) = args.next() {
                    duration_secs = v.parse().unwrap_or(duration_secs);
                }
            }
            "--warmup" | "-warmup" | "-w" => {
                if let Some(v) = args.next() {
                    warmup_secs = v.parse().unwrap_or(warmup_secs);
                }
            }
            "--json" => json = true,
            "--csv" => csv = true,
            _ => {}
        }
    }

    let addr_str = format!("{ip}:{port}");
    let addr: SocketAddr = addr_str.parse().expect("valid socket address");

    Config {
        mode,
        addr,
        buf_size: buf_size.clamp(16, 65507),
        connections: connections.max(1),
        pps,
        duration_secs: duration_secs.max(1),
        warmup_secs,
        json,
        csv,
    }
}

async fn run_ping_pong_worker(
    target: SocketAddr,
    buf_size: usize,
    stop: Arc<AtomicBool>,
    recording: Arc<AtomicBool>,
    hist: Arc<LatencyHistogram>,
    sent: Arc<AtomicU64>,
    received: Arc<AtomicU64>,
) {
    let bind_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let socket = match UdpSocket::bind(bind_addr).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("UDP client bind error: {e}");
            return;
        }
    };
    let _ = socket.connect(target).await;

    let send_buf = vec![0x7au8; buf_size];
    let mut recv_buf = vec![0u8; buf_size + 64];

    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        // Embed sequence/timestamp if needed, or simple roundtrip
        if socket.send(&send_buf).await.is_err() {
            continue;
        }
        if recording.load(Ordering::Relaxed) {
            sent.fetch_add(1, Ordering::Relaxed);
        }

        // Wait for response with timeout
        let read_future = socket.recv(&mut recv_buf);
        match tokio::time::timeout(Duration::from_millis(100), read_future).await {
            Ok(Ok(_n)) => {
                let elapsed_us = t0.elapsed().as_micros() as u64;
                if recording.load(Ordering::Relaxed) {
                    received.fetch_add(1, Ordering::Relaxed);
                    hist.record(elapsed_us);
                }
            }
            _ => {
                // Timeout or error: packet lost
            }
        }
    }
}

async fn run_flood_worker(
    target: SocketAddr,
    buf_size: usize,
    stop: Arc<AtomicBool>,
    recording: Arc<AtomicBool>,
    pps_per_worker: u64,
    sent: Arc<AtomicU64>,
    received: Arc<AtomicU64>,
) {
    let bind_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let socket = match UdpSocket::bind(bind_addr).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("UDP flood bind error: {e}");
            return;
        }
    };
    let _ = socket.connect(target).await;

    // Drain replies inline in the sender task with non-blocking `try_recv`
    // rather than on a separate `tokio::spawn`ed task. The sender's
    // `send().await` completes immediately while the send buffer has room, so
    // a spawned receiver on the same runtime can be starved indefinitely; the
    // kernel then drops the echo replies and the client reports fictitious
    // "loss". Draining synchronously keeps the receive buffer empty without
    // depending on scheduler fairness.
    let send_buf = vec![0x33u8; buf_size];
    let mut recv_buf = vec![0u8; buf_size + 64];
    let interval = if pps_per_worker > 0 {
        Some(Duration::from_nanos(1_000_000_000 / pps_per_worker))
    } else {
        None
    };

    while !stop.load(Ordering::Relaxed) {
        // Drain a bounded batch so a saturating server cannot stall sends.
        for _ in 0..256 {
            match socket.try_recv(&mut recv_buf) {
                Ok(_) => {
                    if recording.load(Ordering::Relaxed) {
                        received.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        if socket.send(&send_buf).await.is_ok() && recording.load(Ordering::Relaxed) {
            sent.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(dt) = interval {
            tokio::time::sleep(dt).await;
        }
    }

    // Final drain so packets already in the buffer are counted.
    while let Ok(_) = socket.try_recv(&mut recv_buf) {
        if recording.load(Ordering::Relaxed) {
            received.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[tokio::main]
async fn main() {
    let cfg = parse_config();

    if !cfg.json && !cfg.csv {
        println!("============================================================");
        println!(" udp_perf_client (PhotonLibOS-aligned UDP Benchmark Loader)");
        println!(" Target: {}", cfg.addr);
        println!(" Mode: {:?}", cfg.mode);
        println!(" Buffer Size: {} bytes", cfg.buf_size);
        println!(" Connections/Workers: {}", cfg.connections);
        println!(" Duration: {}s", cfg.duration_secs);
        println!(" Warmup: {}s", cfg.warmup_secs);
        println!("============================================================");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let recording = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicU64::new(0));
    let received = Arc::new(AtomicU64::new(0));

    match cfg.mode {
        BenchMode::PingPong => {
            let hist = Arc::new(LatencyHistogram::new());
            let mut handles = Vec::with_capacity(cfg.connections);

            for _ in 0..cfg.connections {
                let h = tokio::spawn(run_ping_pong_worker(
                    cfg.addr,
                    cfg.buf_size,
                    stop.clone(),
                    recording.clone(),
                    hist.clone(),
                    sent.clone(),
                    received.clone(),
                ));
                handles.push(h);
            }

            // Warmup
            if cfg.warmup_secs > 0 {
                tokio::time::sleep(Duration::from_secs(cfg.warmup_secs)).await;
            }
            // Start recording
            hist.reset();
            sent.store(0, Ordering::Relaxed);
            received.store(0, Ordering::Relaxed);
            recording.store(true, Ordering::Relaxed);

            let start = Instant::now();
            tokio::time::sleep(Duration::from_secs(cfg.duration_secs)).await;
            recording.store(false, Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);

            for h in handles {
                let _ = h.await;
            }
            let actual_duration = start.elapsed().as_secs_f64();

            let total_sent = sent.load(Ordering::Relaxed);
            let total_recv = received.load(Ordering::Relaxed);
            let pps_sent = total_sent as f64 / actual_duration;
            let pps_recv = total_recv as f64 / actual_duration;
            let loss_pct = if total_sent > 0 {
                ((total_sent.saturating_sub(total_recv)) as f64 / total_sent as f64) * 100.0
            } else {
                0.0
            };
            let (avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us) = hist.percentiles();

            if cfg.json {
                println!(
                    r#"{{"mode":"ping-pong","buf_size":{},"connections":{},"duration_s":{:.3},"sent":{},"received":{},"pps_sent":{:.2},"pps_received":{:.2},"loss_pct":{:.2},"avg_us":{:.2},"min_us":{},"p50_us":{},"p75_us":{},"p90_us":{},"p99_us":{},"p999_us":{},"max_us":{}}}"#,
                    cfg.buf_size, cfg.connections, actual_duration, total_sent, total_recv, pps_sent, pps_recv, loss_pct, avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us
                );
            } else if cfg.csv {
                println!(
                    "ping-pong,{},{},{:.3},{},{},{:.2},{:.2},{:.2},{:.2},{},{},{},{},{},{},{}",
                    cfg.buf_size, cfg.connections, actual_duration, total_sent, total_recv, pps_sent, pps_recv, loss_pct, avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us
                );
            } else {
                println!("\nBenchmark Results (UDP Ping-Pong Mode):");
                println!("  Duration:     {:.2}s", actual_duration);
                println!("  Packets Sent: {}", total_sent);
                println!("  Packets Recv: {}", total_recv);
                println!("  Loss:         {:.2}%", loss_pct);
                println!("  Throughput:   {:.2} sent PPS | {:.2} recv PPS", pps_sent, pps_recv);
                println!("  Latency (µs):");
                println!("    Min:  {:>8} µs", min_us);
                println!("    Avg:  {:>8.2} µs", avg_us);
                println!("    P50:  {:>8} µs", p50_us);
                println!("    P75:  {:>8} µs", p75_us);
                println!("    P90:  {:>8} µs", p90_us);
                println!("    P99:  {:>8} µs", p99_us);
                println!("    P99.9:{:>8} µs", p999_us);
                println!("    Max:  {:>8} µs", max_us);
            }
        }
        BenchMode::Flood => {
            let pps_per_worker = if cfg.pps > 0 {
                cfg.pps / cfg.connections as u64
            } else {
                0
            };
            let mut handles = Vec::with_capacity(cfg.connections);

            for _ in 0..cfg.connections {
                let h = tokio::spawn(run_flood_worker(
                    cfg.addr,
                    cfg.buf_size,
                    stop.clone(),
                    recording.clone(),
                    pps_per_worker,
                    sent.clone(),
                    received.clone(),
                ));
                handles.push(h);
            }

            if cfg.warmup_secs > 0 {
                tokio::time::sleep(Duration::from_secs(cfg.warmup_secs)).await;
            }

            sent.store(0, Ordering::Relaxed);
            received.store(0, Ordering::Relaxed);
            recording.store(true, Ordering::Relaxed);

            let start = Instant::now();
            tokio::time::sleep(Duration::from_secs(cfg.duration_secs)).await;
            recording.store(false, Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);

            for h in handles {
                let _ = h.await;
            }
            let actual_duration = start.elapsed().as_secs_f64();

            let total_sent = sent.load(Ordering::Relaxed);
            let total_recv = received.load(Ordering::Relaxed);
            let pps_sent = total_sent as f64 / actual_duration;
            let pps_recv = total_recv as f64 / actual_duration;
            let loss_pct = if total_sent > 0 {
                ((total_sent.saturating_sub(total_recv)) as f64 / total_sent as f64) * 100.0
            } else {
                0.0
            };
            let mb_sent = (total_sent * cfg.buf_size as u64) as f64 / (1024.0 * 1024.0 * actual_duration);
            let mb_recv = (total_recv * cfg.buf_size as u64) as f64 / (1024.0 * 1024.0 * actual_duration);

            if cfg.json {
                println!(
                    r#"{{"mode":"flood","buf_size":{},"connections":{},"duration_s":{:.3},"sent":{},"received":{},"pps_sent":{:.2},"pps_received":{:.2},"loss_pct":{:.2},"mb_sent":{:.2},"mb_recv":{:.2}}}"#,
                    cfg.buf_size, cfg.connections, actual_duration, total_sent, total_recv, pps_sent, pps_recv, loss_pct, mb_sent, mb_recv
                );
            } else if cfg.csv {
                println!(
                    "flood,{},{},{:.3},{},{},{:.2},{:.2},{:.2},{:.2},{:.2}",
                    cfg.buf_size, cfg.connections, actual_duration, total_sent, total_recv, pps_sent, pps_recv, loss_pct, mb_sent, mb_recv
                );
            } else {
                println!("\nBenchmark Results (UDP Flood Mode):");
                println!("  Duration:     {:.2}s", actual_duration);
                println!("  Packets Sent: {}", total_sent);
                println!("  Packets Recv: {}", total_recv);
                println!("  Loss:         {:.2}%", loss_pct);
                println!("  Throughput:   {:.2} sent PPS ({:.2} MB/s) | {:.2} recv PPS ({:.2} MB/s)", pps_sent, mb_sent, pps_recv, mb_recv);
            }
        }
    }
}
