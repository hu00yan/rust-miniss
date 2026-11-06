//! quic_perf_client — QUIC connection and stream throughput/latency benchmark client.
//!
//! Supports:
//! - Churn mode: measures per-connection lifecycle (handshake + 1 stream echo + close) -> CPS & RTT percentiles
//! - Stream mode: measures sustained stream ping-pong over persistent connections -> QPS & RTT percentiles
//!
//! Features:
//! - Insecure TLS verifier for zero-configuration self-signed benchmark handshakes
//! - Warmup discard (default 3s) for steady-state evaluation
//! - High-resolution (1µs) latency histogram

use quinn::crypto::rustls::QuicClientConfig;
use rustls::pki_types::CertificateDer;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BenchMode {
    Churn,
    Stream,
}

#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn client_config() -> quinn::ClientConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut crypto = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SkipServerVerification(provider)))
        .with_no_client_auth();
    crypto.alpn_protocols = vec![b"perf/1".to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(crypto).expect("quic client crypto"),
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().expect("idle")));
    config.transport_config(Arc::new(transport));
    config
}

struct LatencyHistogram {
    // 0 to 500,000 microseconds (0 to 500ms) with 1µs resolution
    buckets: Vec<AtomicU64>,
    sum_us: AtomicU64,
    min_us: AtomicU64,
    max_us: AtomicU64,
    count: AtomicU64,
}

impl LatencyHistogram {
    fn new() -> Self {
        let size = 500_002;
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
    /// Number of client-side UDP endpoints (and therefore distinct source
    /// ports). SO_REUSEPORT on the server hashes the full 5-tuple, so a single
    /// client source port funnels every connection onto one server shard. Use
    /// one endpoint per worker (capped) so the kernel can spread flows.
    client_sockets: usize,
    duration_secs: u64,
    warmup_secs: u64,
    json: bool,
    csv: bool,
}

fn parse_config() -> Config {
    let mut mode = BenchMode::Churn;
    let mut ip = "127.0.0.1".to_string();
    let mut port = 9528u16;
    let mut buf_size = 512usize;
    let mut connections = 32usize;
    let mut client_sockets = 0usize;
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
                        "churn" | "cps" => mode = BenchMode::Churn,
                        "stream" | "ping-pong" => mode = BenchMode::Stream,
                        other => eprintln!("Unknown mode {other:?}, using churn"),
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
            "--client-sockets" | "-client_sockets" => {
                if let Some(v) = args.next() {
                    client_sockets = v.parse().unwrap_or(client_sockets);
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
        buf_size: buf_size.max(1),
        connections: connections.max(1),
        // Default to one endpoint per worker so SO_REUSEPORT can spread the
        // flows; cap the number of sockets to avoid pathological fd counts.
        client_sockets: if client_sockets == 0 {
            connections.clamp(1, 64)
        } else {
            client_sockets.clamp(1, connections.max(1))
        },
        duration_secs: duration_secs.max(1),
        warmup_secs,
        json,
        csv,
    }
}

async fn run_churn_worker(
    endpoint: quinn::Endpoint,
    target: SocketAddr,
    buf_size: usize,
    stop: Arc<AtomicBool>,
    recording: Arc<AtomicBool>,
    hist: Arc<LatencyHistogram>,
    successes: Arc<AtomicU64>,
    failures: Arc<AtomicU64>,
) {
    let send_buf = vec![0x61u8; buf_size];
    let mut recv_buf = vec![0u8; buf_size];

    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        let connect_fut = endpoint.connect(target, "localhost");
        let Ok(conn_builder) = connect_fut else {
            failures.fetch_add(1, Ordering::Relaxed);
            continue;
        };

        match conn_builder.await {
            Ok(conn) => {
                let stream_work = async {
                    let (mut send, mut recv) = conn.open_bi().await?;
                    send.write_all(&send_buf).await?;
                    send.finish()?;
                    recv.read_exact(&mut recv_buf).await?;
                    conn.close(0u32.into(), b"done");
                    Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
                };

                match stream_work.await {
                    Ok(_) => {
                        let elapsed_us = t0.elapsed().as_micros() as u64;
                        if recording.load(Ordering::Relaxed) {
                            successes.fetch_add(1, Ordering::Relaxed);
                            hist.record(elapsed_us);
                        }
                    }
                    Err(_) => {
                        failures.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Err(_) => {
                failures.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

async fn run_stream_worker(
    endpoint: quinn::Endpoint,
    target: SocketAddr,
    buf_size: usize,
    stop: Arc<AtomicBool>,
    recording: Arc<AtomicBool>,
    hist: Arc<LatencyHistogram>,
    successes: Arc<AtomicU64>,
    failures: Arc<AtomicU64>,
) {
    let send_buf = vec![0x62u8; buf_size];
    let mut recv_buf = vec![0u8; buf_size];

    let Ok(conn_builder) = endpoint.connect(target, "localhost") else {
        failures.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let Ok(conn) = conn_builder.await else {
        failures.fetch_add(1, Ordering::Relaxed);
        return;
    };

    let Ok((mut send, mut recv)) = conn.open_bi().await else {
        failures.fetch_add(1, Ordering::Relaxed);
        return;
    };

    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        if send.write_all(&send_buf).await.is_err() {
            failures.fetch_add(1, Ordering::Relaxed);
            break;
        }
        if recv.read_exact(&mut recv_buf).await.is_err() {
            failures.fetch_add(1, Ordering::Relaxed);
            break;
        }
        let elapsed_us = t0.elapsed().as_micros() as u64;
        if recording.load(Ordering::Relaxed) {
            successes.fetch_add(1, Ordering::Relaxed);
            hist.record(elapsed_us);
        }
    }
    let _ = send.finish();
    conn.close(0u32.into(), b"done");
}

fn make_client_endpoint(addr: SocketAddr) -> Result<quinn::Endpoint, Box<dyn std::error::Error>> {
    let domain = if addr.is_ipv4() {
        socket2::Domain::IPV4
    } else {
        socket2::Domain::IPV6
    };
    let sock = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    sock.set_nonblocking(true)?;
    let bind_addr: SocketAddr = if addr.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    sock.bind(&bind_addr.into())?;
    let std_udp: std::net::UdpSocket = sock.into();

    let mut endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        std_udp,
        Arc::new(quinn::TokioRuntime),
    )?;
    endpoint.set_default_client_config(client_config());
    Ok(endpoint)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = parse_config();

    if !cfg.json && !cfg.csv {
        println!("============================================================");
        println!(" quic_perf_client (QUIC Connection & Stream Benchmark)");
        println!(" Target: {}", cfg.addr);
        println!(" Mode: {:?}", cfg.mode);
        println!(" Buffer Size: {} bytes", cfg.buf_size);
        println!(" Concurrent Workers: {}", cfg.connections);
        println!(" Client source sockets: {}", cfg.client_sockets);
        println!(" Duration: {}s", cfg.duration_secs);
        println!(" Warmup: {}s", cfg.warmup_secs);
        println!("============================================================");
    }

    // One endpoint (one source port) per configured socket. Workers are
    // assigned round-robin so distinct source ports reach distinct server
    // SO_REUSEPORT shards.
    let mut endpoints = Vec::with_capacity(cfg.client_sockets);
    for _ in 0..cfg.client_sockets {
        endpoints.push(make_client_endpoint(cfg.addr)?);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let recording = Arc::new(AtomicBool::new(false));
    let successes = Arc::new(AtomicU64::new(0));
    let failures = Arc::new(AtomicU64::new(0));
    let hist = Arc::new(LatencyHistogram::new());

    let mut handles = Vec::with_capacity(cfg.connections);
    for i in 0..cfg.connections {
        let ep = endpoints[i % cfg.client_sockets].clone();
        let stop_clone = stop.clone();
        let rec_clone = recording.clone();
        let hist_clone = hist.clone();
        let succ_clone = successes.clone();
        let fail_clone = failures.clone();

        let h = match cfg.mode {
            BenchMode::Churn => tokio::spawn(run_churn_worker(
                ep,
                cfg.addr,
                cfg.buf_size,
                stop_clone,
                rec_clone,
                hist_clone,
                succ_clone,
                fail_clone,
            )),
            BenchMode::Stream => tokio::spawn(run_stream_worker(
                ep,
                cfg.addr,
                cfg.buf_size,
                stop_clone,
                rec_clone,
                hist_clone,
                succ_clone,
                fail_clone,
            )),
        };
        handles.push(h);
    }

    // Warmup period
    if cfg.warmup_secs > 0 {
        tokio::time::sleep(Duration::from_secs(cfg.warmup_secs)).await;
    }
    hist.reset();
    successes.store(0, Ordering::Relaxed);
    failures.store(0, Ordering::Relaxed);
    recording.store(true, Ordering::Relaxed);

    let start = Instant::now();
    tokio::time::sleep(Duration::from_secs(cfg.duration_secs)).await;
    recording.store(false, Ordering::Relaxed);
    stop.store(true, Ordering::Relaxed);

    for h in handles {
        let _ = h.await;
    }
    let actual_duration = start.elapsed().as_secs_f64();

    let total_conn = successes.load(Ordering::Relaxed);
    let total_fails = failures.load(Ordering::Relaxed);
    let cps = total_conn as f64 / actual_duration;
    let (avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us) = hist.percentiles();

    if cfg.json {
        println!(
            r#"{{"mode":"{:?}","buf_size":{},"connections":{},"duration_s":{:.3},"connections_total":{},"failures":{},"cps":{:.2},"avg_us":{:.2},"min_us":{},"p50_us":{},"p75_us":{},"p90_us":{},"p99_us":{},"p999_us":{},"max_us":{}}}"#,
            cfg.mode, cfg.buf_size, cfg.connections, actual_duration, total_conn, total_fails, cps, avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us
        );
    } else if cfg.csv {
        println!(
            "{:?},{},{},{:.3},{},{},{:.2},{:.2},{},{},{},{},{},{},{}",
            cfg.mode, cfg.buf_size, cfg.connections, actual_duration, total_conn, total_fails, cps, avg_us, min_us, p50_us, p75_us, p90_us, p99_us, p999_us, max_us
        );
    } else {
        println!("\nBenchmark Results (QUIC {:?} Mode):", cfg.mode);
        println!("  Duration:          {:.2}s", actual_duration);
        println!("  Connections Total: {}", total_conn);
        println!("  Failures:          {}", total_fails);
        println!("  Rate (CPS/QPS):    {:.2}/s", cps);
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

    Ok(())
}
