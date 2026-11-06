//! tcp_perf_client — high-precision load generator for TCP echo benchmarks.
//!
//! Aligned with PhotonLibOS `net-perf` methodology:
//! Supports Ping-Pong mode (event loop roundtrip latency & QPS) and
//! Streaming mode (high-throughput pipeline/streaming saturation).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BenchMode {
    PingPong,
    Streaming,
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

        // Update min
        let mut cur = self.min_us.load(Ordering::Relaxed);
        while us < cur {
            match self.min_us.compare_exchange_weak(cur, us, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }

        // Update max
        let mut cur = self.max_us.load(Ordering::Relaxed);
        while us > cur {
            match self.max_us.compare_exchange_weak(cur, us, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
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

    fn reset(&self) {
        for bucket in &self.buckets {
            bucket.store(0, Ordering::Relaxed);
        }
        self.sum_us.store(0, Ordering::Relaxed);
        self.min_us.store(u64::MAX, Ordering::Relaxed);
        self.max_us.store(0, Ordering::Relaxed);
        self.count.store(0, Ordering::Relaxed);
    }
}

async fn run_ping_pong_worker(
    addr: SocketAddr,
    buf_size: usize,
    stop: Arc<AtomicBool>,
    hist: Arc<LatencyHistogram>,
    successes: Arc<AtomicU64>,
    failures: Arc<AtomicU64>,
) {
    let mut stream = match TcpStream::connect(addr).await {
        Ok(s) => s,
        Err(_) => {
            failures.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let _ = stream.set_nodelay(true);

    let send_buf = vec![0x5au8; buf_size];
    let mut recv_buf = vec![0u8; buf_size];

    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        if stream.write_all(&send_buf).await.is_err() {
            failures.fetch_add(1, Ordering::Relaxed);
            break;
        }
        if stream.read_exact(&mut recv_buf).await.is_err() {
            failures.fetch_add(1, Ordering::Relaxed);
            break;
        }
        let elapsed_us = t0.elapsed().as_micros() as u64;
        hist.record(elapsed_us);
        successes.fetch_add(1, Ordering::Relaxed);
    }
}

async fn run_streaming_worker(
    addr: SocketAddr,
    buf_size: usize,
    stop: Arc<AtomicBool>,
    total_bytes: Arc<AtomicU64>,
    failures: Arc<AtomicU64>,
) {
    let stream = match TcpStream::connect(addr).await {
        Ok(s) => s,
        Err(_) => {
            failures.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let _ = stream.set_nodelay(true);
    let (mut reader, mut writer) = stream.into_split();

    let stop_writer = stop.clone();
    let write_task = tokio::spawn(async move {
        let send_buf = vec![0x42u8; buf_size];
        while !stop_writer.load(Ordering::Relaxed) {
            if writer.write_all(&send_buf).await.is_err() {
                break;
            }
        }
    });

    let mut recv_buf = vec![0u8; buf_size];
    while !stop.load(Ordering::Relaxed) {
        match reader.read(&mut recv_buf).await {
            Ok(0) | Err(_) => {
                failures.fetch_add(1, Ordering::Relaxed);
                break;
            }
            Ok(n) => {
                total_bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }

    write_task.abort();
    let _ = write_task.await;
}

struct Config {
    mode: BenchMode,
    addr: SocketAddr,
    buf_size: usize,
    connections: usize,
    duration_secs: u64,
    warmup_secs: u64,
    json: bool,
    csv: bool,
}

fn parse_config() -> Config {
    let mut mode = BenchMode::PingPong;
    let mut ip = "127.0.0.1".to_string();
    let mut port = 9527u16;
    let mut buf_size: Option<usize> = None;
    let mut connections: Option<usize> = None;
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
                        "streaming" | "stream" => mode = BenchMode::Streaming,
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
                    buf_size = v.parse().ok();
                }
            }
            "--connections" | "-client_connection_num" | "-c" => {
                if let Some(v) = args.next() {
                    connections = v.parse().ok();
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

    let default_buf_size = match mode {
        BenchMode::PingPong => 512,
        BenchMode::Streaming => 65536,
    };
    let default_connections = match mode {
        BenchMode::PingPong => 100,
        BenchMode::Streaming => 4,
    };

    let addr_str = format!("{ip}:{port}");
    let addr: SocketAddr = addr_str.parse().expect("valid socket address");

    Config {
        mode,
        addr,
        buf_size: buf_size.unwrap_or(default_buf_size).max(1),
        connections: connections.unwrap_or(default_connections).max(1),
        duration_secs: duration_secs.max(1),
        warmup_secs,
        json,
        csv,
    }
}

#[tokio::main]
async fn main() {
    let cfg = parse_config();

    if !cfg.json && !cfg.csv {
        println!("============================================================");
        println!(" tcp_perf_client (PhotonLibOS-aligned Benchmark Loader)");
        println!(" Target: {}", cfg.addr);
        println!(" Mode: {:?}", cfg.mode);
        println!(" Buffer Size: {} bytes", cfg.buf_size);
        println!(" Connections: {}", cfg.connections);
        println!(" Duration: {}s", cfg.duration_secs);
        println!(" Warmup: {}s", cfg.warmup_secs);
        println!("============================================================");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let failures = Arc::new(AtomicU64::new(0));

    match cfg.mode {
        BenchMode::PingPong => {
            let hist = Arc::new(LatencyHistogram::new());
            let successes = Arc::new(AtomicU64::new(0));

            let mut handles = Vec::with_capacity(cfg.connections);
            for _ in 0..cfg.connections {
                let h = tokio::spawn(run_ping_pong_worker(
                    cfg.addr,
                    cfg.buf_size,
                    stop.clone(),
                    hist.clone(),
                    successes.clone(),
                    failures.clone(),
                ));
                handles.push(h);
            }

            if cfg.warmup_secs > 0 {
                tokio::time::sleep(Duration::from_secs(cfg.warmup_secs)).await;
                hist.reset();
                successes.store(0, Ordering::Relaxed);
                failures.store(0, Ordering::Relaxed);
            }

            let start = Instant::now();
            tokio::time::sleep(Duration::from_secs(cfg.duration_secs)).await;
            stop.store(true, Ordering::Relaxed);

            for h in handles {
                let _ = h.await;
            }
            let actual_duration = start.elapsed();

            let total_reqs = successes.load(Ordering::Relaxed);
            let total_fails = failures.load(Ordering::Relaxed);
            let qps = total_reqs as f64 / actual_duration.as_secs_f64();
            let mb_s = (total_reqs * cfg.buf_size as u64) as f64 / (1024.0 * 1024.0 * actual_duration.as_secs_f64());
            let (avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us) = hist.percentiles();

            if cfg.json {
                println!(
                    r#"{{"mode":"ping-pong","buf_size":{},"connections":{},"duration_s":{:.3},"requests":{},"failures":{},"qps":{:.2},"mb_per_sec":{:.2},"avg_us":{:.2},"min_us":{},"p50_us":{},"p75_us":{},"p90_us":{},"p99_us":{},"p999_us":{},"max_us":{}}}"#,
                    cfg.buf_size, cfg.connections, actual_duration.as_secs_f64(), total_reqs, total_fails, qps, mb_s, avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us
                );
            } else if cfg.csv {
                println!(
                    "ping-pong,{},{},{:.3},{},{},{:.2},{:.2},{:.2},{},{},{},{},{},{},{}",
                    cfg.buf_size, cfg.connections, actual_duration.as_secs_f64(), total_reqs, total_fails, qps, mb_s, avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us
                );
            } else {
                println!("\nBenchmark Results (Ping-Pong Mode):");
                println!("  Duration:     {:.2}s", actual_duration.as_secs_f64());
                println!("  Total Reqs:   {}", total_reqs);
                println!("  Failures:     {}", total_fails);
                println!("  Throughput:   {:.2} QPS | {:.2} MB/s", qps, mb_s);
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
        BenchMode::Streaming => {
            let total_bytes = Arc::new(AtomicU64::new(0));

            let mut handles = Vec::with_capacity(cfg.connections);
            for _ in 0..cfg.connections {
                let h = tokio::spawn(run_streaming_worker(
                    cfg.addr,
                    cfg.buf_size,
                    stop.clone(),
                    total_bytes.clone(),
                    failures.clone(),
                ));
                handles.push(h);
            }

            if cfg.warmup_secs > 0 {
                tokio::time::sleep(Duration::from_secs(cfg.warmup_secs)).await;
                total_bytes.store(0, Ordering::Relaxed);
                failures.store(0, Ordering::Relaxed);
            }

            let start = Instant::now();
            tokio::time::sleep(Duration::from_secs(cfg.duration_secs)).await;
            stop.store(true, Ordering::Relaxed);

            for h in handles {
                let _ = h.await;
            }
            let actual_duration = start.elapsed();

            let bytes = total_bytes.load(Ordering::Relaxed);
            let mb_s = bytes as f64 / (1024.0 * 1024.0 * actual_duration.as_secs_f64());
            let qps = (bytes / cfg.buf_size as u64) as f64 / actual_duration.as_secs_f64();
            let total_fails = failures.load(Ordering::Relaxed);

            if cfg.json {
                println!(
                    r#"{{"mode":"streaming","buf_size":{},"connections":{},"duration_s":{:.3},"total_bytes":{},"failures":{},"throughput_mb_s":{:.2},"chunks_per_sec":{:.2}}}"#,
                    cfg.buf_size, cfg.connections, actual_duration.as_secs_f64(), bytes, total_fails, mb_s, qps
                );
            } else if cfg.csv {
                println!(
                    "streaming,{},{},{:.3},{},{},{:.2},{:.2}",
                    cfg.buf_size, cfg.connections, actual_duration.as_secs_f64(), bytes, total_fails, mb_s, qps
                );
            } else {
                println!("\nBenchmark Results (Streaming Mode):");
                println!("  Duration:     {:.2}s", actual_duration.as_secs_f64());
                println!("  Total Bytes:  {} bytes ({:.2} MB)", bytes, bytes as f64 / (1024.0 * 1024.0));
                println!("  Failures:     {}", total_fails);
                println!("  Throughput:   {:.2} MB/s", mb_s);
                println!("  Chunk QPS:    {:.2} chunks/s", qps);
            }
        }
    }
}
