//! file_io_bench — File I/O performance benchmark across runtimes.
//!
//! Aligned with PhotonLibOS File-IO-Performance methodology:
//! 1. Sequential Write: 4KB, 64KB, 1MB blocks -> Throughput (MB/s)
//! 2. Sequential Read: 4KB, 64KB, 1MB blocks -> Throughput (MB/s)
//! 3. Random Read IOPS: 4KB random offsets under configurable concurrency (1, 8, 32, 64) -> IOPS & Latency
//!
//! Supports `--direct` (O_DIRECT on Linux, F_NOCACHE on macOS) to test true NVMe hardware
//! storage controller performance, bypassing OS page cache.
//!
//! Runtimes evaluated:
//! - miniss (AsyncFile with io_uring / mio threadpool)
//! - tokio (tokio::fs with blocking threadpool)
//! - std (synchronous OS baseline)
//! - monoio (io_uring on Linux)

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[repr(C, align(4096))]
pub struct Aligned4K(pub [u8; 4096]);

// SAFETY: Box<Aligned4K> provides a stable, 4096-aligned heap pointer suitable for
// Linux direct I/O (O_DIRECT) io_uring buffers.
#[cfg(all(target_os = "linux", feature = "linux-bench"))]
unsafe impl monoio::buf::IoBuf for Box<Aligned4K> {
    fn read_ptr(&self) -> *const u8 {
        self.0.as_ptr()
    }
    fn bytes_init(&self) -> usize {
        4096
    }
}

// SAFETY: Box<Aligned4K> provides a stable, 4096-aligned mutable buffer of exactly 4096 bytes.
#[cfg(all(target_os = "linux", feature = "linux-bench"))]
unsafe impl monoio::buf::IoBufMut for Box<Aligned4K> {
    fn write_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }
    fn bytes_total(&mut self) -> usize {
        4096
    }
    // SAFETY: Aligned4K is a fully initialized fixed 4096-byte array.
    unsafe fn set_init(&mut self, _pos: usize) {}
}

impl compio::buf::SetBufInit for Aligned4K {
    // SAFETY: Aligned4K buffer is a fixed-size 4096 byte array whose elements are fully allocated.
    unsafe fn set_buf_init(&mut self, _len: usize) {}
}

// SAFETY: Box<Aligned4K> provides a stable, 4096-aligned heap pointer suitable for
// direct I/O buffers in compio.
unsafe impl compio::buf::IoBuf for Box<Aligned4K> {
    fn as_buf_ptr(&self) -> *const u8 {
        self.0.as_ptr()
    }
    fn buf_len(&self) -> usize {
        4096
    }
    fn buf_capacity(&self) -> usize {
        4096
    }
}

// SAFETY: Box<Aligned4K> provides a stable, 4096-aligned mutable buffer of exactly 4096 bytes.
unsafe impl compio::buf::IoBufMut for Box<Aligned4K> {
    fn as_buf_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BenchOp {
    SeqWrite,
    SeqRead,
    RandRead,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuntimeChoice {
    Miniss,
    Tokio,
    Std,
    Compio,
    #[cfg(all(target_os = "linux", feature = "linux-bench"))]
    Monoio,
    All,
}

struct BenchConfig {
    runtime: RuntimeChoice,
    op: BenchOp,
    file_size_mb: usize,
    block_sizes: Vec<usize>,
    concurrencies: Vec<usize>,
    duration_secs: u64,
    dir: PathBuf,
    file_path: Option<PathBuf>,
    direct: bool,
}

fn open_for_read(path: &Path, direct: bool) -> std::fs::File {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "linux")]
    if direct {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_DIRECT);
    }
    let file = opts.open(path).expect("open file for read failed");
    #[cfg(target_os = "macos")]
    if direct {
        use std::os::unix::io::AsRawFd;
        // SAFETY: file is an open descriptor, setting F_NOCACHE disables the OS page cache.
        unsafe {
            libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
        }
    }
    file
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers & Latency Tracking
// ─────────────────────────────────────────────────────────────────────────────

#[allow(dead_code)]
struct LatencyStats {
    count: u64,
    sum_us: u64,
    min_us: u64,
    max_us: u64,
    p50_us: u64,
    p90_us: u64,
    p99_us: u64,
}

fn compute_stats(mut samples: Vec<u64>) -> LatencyStats {
    if samples.is_empty() {
        return LatencyStats {
            count: 0,
            sum_us: 0,
            min_us: 0,
            max_us: 0,
            p50_us: 0,
            p90_us: 0,
            p99_us: 0,
        };
    }
    samples.sort_unstable();
    let count = samples.len() as u64;
    let sum_us: u64 = samples.iter().sum();
    let min_us = samples[0];
    let max_us = samples[samples.len() - 1];
    let p50_us = samples[(samples.len() as f64 * 0.50) as usize];
    let p90_us = samples[((samples.len() as f64 * 0.90) as usize).min(samples.len() - 1)];
    let p99_us = samples[((samples.len() as f64 * 0.99) as usize).min(samples.len() - 1)];

    LatencyStats {
        count,
        sum_us,
        min_us,
        max_us,
        p50_us,
        p90_us,
        p99_us,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// STD (Synchronous OS Baseline)
// ─────────────────────────────────────────────────────────────────────────────

fn bench_std_seq_write(path: &Path, file_size: usize, block_size: usize) -> f64 {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .expect("std create failed");

    let buf = vec![0x37u8; block_size];
    let mut written = 0usize;
    let t0 = Instant::now();
    while written < file_size {
        let chunk = (file_size - written).min(block_size);
        file.write_all(&buf[..chunk]).expect("write_all");
        written += chunk;
    }
    file.sync_all().expect("sync_all");
    let elapsed = t0.elapsed().as_secs_f64();
    (file_size as f64 / (1024.0 * 1024.0)) / elapsed
}

fn bench_std_seq_read(path: &Path, file_size: usize, block_size: usize) -> f64 {
    let mut file = OpenOptions::new().read(true).open(path).expect("std open");
    let mut buf = vec![0u8; block_size];
    let mut read_bytes = 0usize;
    let t0 = Instant::now();
    while read_bytes < file_size {
        let chunk = (file_size - read_bytes).min(block_size);
        file.read_exact(&mut buf[..chunk]).expect("read_exact");
        read_bytes += chunk;
    }
    let elapsed = t0.elapsed().as_secs_f64();
    (file_size as f64 / (1024.0 * 1024.0)) / elapsed
}

fn bench_std_rand_read(
    path: &Path,
    file_size: usize,
    concurrency: usize,
    duration: Duration,
    direct: bool,
) -> (f64, LatencyStats) {
    let file = Arc::new(open_for_read(path, direct));
    let stop = Arc::new(AtomicBool::new(false));
    let block_size = 4096;
    let max_blocks = (file_size / block_size).saturating_sub(1).max(1);

    let mut handles = Vec::with_capacity(concurrency);
    for _ in 0..concurrency {
        let file = file.clone();
        let stop = stop.clone();
        handles.push(std::thread::spawn(move || {
            let mut buf = Box::new(Aligned4K([0u8; 4096]));
            let mut samples = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                let blk = rand::random::<usize>() % max_blocks;
                let offset = (blk * block_size) as u64;
                let t0 = Instant::now();
                file.read_exact_at(&mut buf.0, offset).expect("read_exact_at");
                samples.push(t0.elapsed().as_micros() as u64);
            }
            samples
        }));
    }

    let t0 = Instant::now();
    std::thread::sleep(duration);
    stop.store(true, Ordering::Relaxed);

    let mut all_samples = Vec::new();
    for h in handles {
        let s = h.join().unwrap();
        all_samples.extend(s);
    }
    let actual_dur = t0.elapsed().as_secs_f64();
    let iops = all_samples.len() as f64 / actual_dur;
    (iops, compute_stats(all_samples))
}

// ─────────────────────────────────────────────────────────────────────────────
// Tokio Implementation
// ─────────────────────────────────────────────────────────────────────────────

fn bench_tokio_seq_write(path: &Path, file_size: usize, block_size: usize) -> f64 {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let path = path.to_owned();
    rt.block_on(async move {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .await
            .expect("tokio create");

        let buf = vec![0x37u8; block_size];
        let mut written = 0usize;
        let t0 = Instant::now();
        while written < file_size {
            let chunk = (file_size - written).min(block_size);
            file.write_all(&buf[..chunk]).await.expect("tokio write_all");
            written += chunk;
        }
        file.sync_all().await.expect("tokio sync_all");
        let elapsed = t0.elapsed().as_secs_f64();
        (file_size as f64 / (1024.0 * 1024.0)) / elapsed
    })
}

fn bench_tokio_seq_read(path: &Path, file_size: usize, block_size: usize) -> f64 {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let path = path.to_owned();
    rt.block_on(async move {
        use tokio::io::AsyncReadExt;
        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .open(&path)
            .await
            .expect("tokio open");

        let mut buf = vec![0u8; block_size];
        let mut read_bytes = 0usize;
        let t0 = Instant::now();
        while read_bytes < file_size {
            let chunk = (file_size - read_bytes).min(block_size);
            file.read_exact(&mut buf[..chunk]).await.expect("tokio read_exact");
            read_bytes += chunk;
        }
        let elapsed = t0.elapsed().as_secs_f64();
        (file_size as f64 / (1024.0 * 1024.0)) / elapsed
    })
}

fn bench_tokio_rand_read(
    path: &Path,
    file_size: usize,
    concurrency: usize,
    duration: Duration,
    direct: bool,
) -> (f64, LatencyStats) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();

    let path = path.to_owned();
    rt.block_on(async move {
        let stop = Arc::new(AtomicBool::new(false));
        let block_size = 4096;
        let max_blocks = (file_size / block_size).saturating_sub(1).max(1);

        let file = Arc::new(open_for_read(&path, direct));
        let mut tasks = Vec::with_capacity(concurrency);
        for _ in 0..concurrency {
            let file = file.clone();
            let stop = stop.clone();
            tasks.push(tokio::spawn(async move {
                let mut buf = Box::new(Aligned4K([0u8; 4096]));
                let mut samples = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let blk = rand::random::<usize>() % max_blocks;
                    let offset = (blk * block_size) as u64;
                    let t0 = Instant::now();
                    let f = file.clone();
                    buf = tokio::task::spawn_blocking(move || {
                        f.read_exact_at(&mut buf.0, offset).expect("pread");
                        buf
                    })
                    .await
                    .expect("join");
                    samples.push(t0.elapsed().as_micros() as u64);
                }
                samples
            }));
        }

        let t0 = Instant::now();
        tokio::time::sleep(duration).await;
        stop.store(true, Ordering::Relaxed);

        let mut all_samples = Vec::new();
        for t in tasks {
            let s = t.await.unwrap();
            all_samples.extend(s);
        }
        let actual_dur = t0.elapsed().as_secs_f64();
        let iops = all_samples.len() as f64 / actual_dur;
        (iops, compute_stats(all_samples))
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Compio Implementation
// ─────────────────────────────────────────────────────────────────────────────

fn bench_compio_seq_write(path: &Path, file_size: usize, block_size: usize) -> f64 {
    use compio_io::AsyncWriteAt;
    let rt = compio::runtime::Runtime::new().unwrap();
    let path = path.to_owned();
    rt.block_on(async move {
        let mut file = compio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .await
            .expect("compio open");
        let mut buf = vec![0x37u8; block_size];
        let mut written = 0usize;
        let t0 = Instant::now();
        while written < file_size {
            let chunk = (file_size - written).min(block_size);
            buf.resize(chunk, 0x37);
            let compio::buf::BufResult(res, rbuf) = file.write_at(buf, written as u64).await;
            buf = rbuf;
            let n = res.expect("compio write_at");
            written += n;
        }
        file.sync_all().await.expect("compio sync_all");
        let elapsed = t0.elapsed().as_secs_f64();
        (file_size as f64 / (1024.0 * 1024.0)) / elapsed
    })
}

fn bench_compio_seq_read(path: &Path, file_size: usize, block_size: usize) -> f64 {
    use compio_io::AsyncReadAt;
    let rt = compio::runtime::Runtime::new().unwrap();
    let path = path.to_owned();
    rt.block_on(async move {
        let file = compio::fs::OpenOptions::new()
            .read(true)
            .open(&path)
            .await
            .expect("compio open");
        let mut buf = vec![0u8; block_size];
        let mut read_bytes = 0usize;
        let t0 = Instant::now();
        while read_bytes < file_size {
            let chunk = (file_size - read_bytes).min(block_size);
            buf.resize(chunk, 0);
            let compio::buf::BufResult(res, rbuf) = file.read_at(buf, read_bytes as u64).await;
            buf = rbuf;
            let n = res.expect("compio read_at");
            if n == 0 {
                break;
            }
            read_bytes += n;
        }
        let elapsed = t0.elapsed().as_secs_f64();
        (file_size as f64 / (1024.0 * 1024.0)) / elapsed
    })
}

fn bench_compio_rand_read(
    path: &Path,
    file_size: usize,
    concurrency: usize,
    duration: Duration,
    direct: bool,
) -> (f64, LatencyStats) {
    use compio_io::AsyncReadAt;
    use std::os::fd::{FromRawFd, IntoRawFd};

    let rt = compio::runtime::Runtime::new().unwrap();
    let std_file = open_for_read(path, direct);
    // SAFETY: std_file is exclusively owned and transferred to compio File.
    let file = Arc::new(unsafe { compio::fs::File::from_raw_fd(std_file.into_raw_fd()) });

    rt.block_on(async move {
        let stop = Arc::new(AtomicBool::new(false));
        let block_size = 4096;
        let max_blocks = (file_size / block_size).saturating_sub(1).max(1);

        let mut tasks = Vec::with_capacity(concurrency);
        for _ in 0..concurrency {
            let file = file.clone();
            let stop = stop.clone();
            tasks.push(compio::runtime::spawn(async move {
                let mut rng = rand::thread_rng();
                let mut buf = Box::new(Aligned4K([0u8; 4096]));
                let mut samples = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    use rand::Rng;
                    let blk = rng.gen_range(0..max_blocks);
                    let offset = (blk * block_size) as u64;
                    let t0 = Instant::now();
                    let compio::buf::BufResult(res, rbuf) = file.read_at(buf, offset).await;
                    buf = rbuf;
                    if let Err(e) = res {
                        eprintln!("compio read_at error: {e:?}");
                        break;
                    }
                    samples.push(t0.elapsed().as_micros() as u64);
                }
                samples
            }));
        }

        let t0 = Instant::now();
        compio::runtime::time::sleep(duration).await;
        stop.store(true, Ordering::Relaxed);

        let mut all_samples = Vec::new();
        for t in tasks {
            let s = t.await.unwrap();
            all_samples.extend(s);
        }
        let actual_dur = t0.elapsed().as_secs_f64();
        let iops = all_samples.len() as f64 / actual_dur;
        (iops, compute_stats(all_samples))
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// miniss Implementation
// ─────────────────────────────────────────────────────────────────────────────

fn bench_miniss_seq_write(path: &Path, file_size: usize, block_size: usize) -> f64 {
    use rust_miniss::fs::AsyncFile;
    use rust_miniss::Runtime;

    let runtime = Runtime::new();
    let path = path.to_owned();

    runtime.block_on(async move {
        let file = AsyncFile::create(&path).expect("miniss create");
        let mut buf = rust_miniss::Buffer::from_slice(&vec![0x37u8; block_size]);
        let mut offset = 0u64;
        let t0 = Instant::now();
        while (offset as usize) < file_size {
            let (n, rbuf) = file
                .write_rent_at(offset, buf)
                .await
                .expect("miniss write_rent_at");
            buf = rbuf;
            offset += n as u64;
        }
        file.sync_all().await.expect("miniss sync_all");
        let elapsed = t0.elapsed().as_secs_f64();
        (file_size as f64 / (1024.0 * 1024.0)) / elapsed
    })
}

fn bench_miniss_seq_read(path: &Path, file_size: usize, block_size: usize) -> f64 {
    use rust_miniss::fs::AsyncFile;
    use rust_miniss::Runtime;

    let runtime = Runtime::new();
    let path = path.to_owned();

    runtime.block_on(async move {
        let file = AsyncFile::open(&path).expect("miniss open");
        let mut offset = 0u64;
        let mut buf = rust_miniss::Buffer::new_aligned_uninitialized(block_size, 4096);
        let t0 = Instant::now();
        while (offset as usize) < file_size {
            let (n, rbuf) = file
                .read_rent_at(offset, buf)
                .await
                .expect("miniss read_rent_at");
            buf = rbuf;
            if n == 0 {
                break;
            }
            offset += n as u64;
        }
        let elapsed = t0.elapsed().as_secs_f64();
        (file_size as f64 / (1024.0 * 1024.0)) / elapsed
    })
}

fn bench_miniss_rand_read(
    path: &Path,
    file_size: usize,
    concurrency: usize,
    duration: Duration,
    direct: bool,
) -> (f64, LatencyStats) {
    use rust_miniss::fs::AsyncFile;
    use rust_miniss::Runtime;

    let runtime = Runtime::new();
    let std_file = open_for_read(path, direct);
    let file = Arc::new(AsyncFile::from_std(std_file).expect("miniss AsyncFile::from_std"));

    runtime.block_on(async move {
        let stop = Arc::new(AtomicBool::new(false));
        let block_size = 4096;
        let max_blocks = (file_size / block_size).saturating_sub(1).max(1);

        let workers = (0..concurrency).map(|_| {
            let file = file.clone();
            let stop = stop.clone();
            async move {
                let mut samples = Vec::new();
                let mut buf = rust_miniss::Buffer::new_aligned_uninitialized(block_size, 4096);
                while !stop.load(Ordering::Relaxed) {
                    let blk = rand::random::<usize>() % max_blocks;
                    let offset = (blk * block_size) as u64;
                    let t0 = Instant::now();
                    let (n, rbuf) = file
                        .read_rent_at(offset, buf)
                        .await
                        .expect("miniss read_rent_at");
                    buf = rbuf;
                    if n > 0 {
                        samples.push(t0.elapsed().as_micros() as u64);
                    }
                }
                samples
            }
        });

        let timer = async {
            rust_miniss::timer::sleep(duration).await;
            stop.store(true, Ordering::Relaxed);
        };

        let t0 = Instant::now();
        let (all_worker_samples, _) = futures::join!(futures::future::join_all(workers), timer);

        let mut all_samples = Vec::new();
        for s in all_worker_samples {
            all_samples.extend(s);
        }

        let actual_dur = t0.elapsed().as_secs_f64();
        let iops = all_samples.len() as f64 / actual_dur;
        (iops, compute_stats(all_samples))
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Monoio Implementation (Linux only)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(all(target_os = "linux", feature = "linux-bench"))]
#[allow(unused_imports)]
mod monoio_bench {
    use monoio::fs::File;
    use monoio::io::{AsyncReadRent, AsyncReadRentExt, AsyncWriteRentExt};
    use rand::Rng;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    pub fn bench_seq_write(path: &Path, file_size: usize, block_size: usize) -> f64 {
        let mut rt = monoio::RuntimeBuilder::<monoio::IoUringDriver>::new()
            .with_entries(1024)
            .build()
            .unwrap();

        let path = path.to_owned();
        rt.block_on(async move {
            let file = File::create(&path).await.expect("monoio create");
            let mut buf = vec![0x37u8; block_size];
            let mut written = 0usize;
            let t0 = Instant::now();
            while written < file_size {
                let chunk = (file_size - written).min(block_size);
                let (res, wbuf) = file.write_all_at(buf, written as u64).await;
                buf = wbuf;
                res.expect("monoio write_all_at");
                written += chunk;
            }
            file.sync_all().await.expect("monoio sync_all");
            let elapsed = t0.elapsed().as_secs_f64();
            (file_size as f64 / (1024.0 * 1024.0)) / elapsed
        })
    }

    pub fn bench_seq_read(path: &Path, file_size: usize, block_size: usize) -> f64 {
        let mut rt = monoio::RuntimeBuilder::<monoio::IoUringDriver>::new()
            .with_entries(1024)
            .build()
            .unwrap();

        let path = path.to_owned();
        rt.block_on(async move {
            let file = File::open(&path).await.expect("monoio open");
            let mut buf = vec![0u8; block_size];
            let mut read_bytes = 0usize;
            let t0 = Instant::now();
            while read_bytes < file_size {
                let chunk = (file_size - read_bytes).min(block_size);
                let (res, rbuf) = file.read_exact_at(buf, read_bytes as u64).await;
                buf = rbuf;
                res.expect("monoio read_exact_at");
                read_bytes += chunk;
            }
            let elapsed = t0.elapsed().as_secs_f64();
            (file_size as f64 / (1024.0 * 1024.0)) / elapsed
        })
    }

    pub fn bench_rand_read(
        path: &Path,
        file_size: usize,
        concurrency: usize,
        duration: Duration,
        direct: bool,
    ) -> (f64, super::LatencyStats) {
        let mut rt = monoio::RuntimeBuilder::<monoio::IoUringDriver>::new()
            .with_entries(1024)
            .enable_timer()
            .build()
            .unwrap();

        let path = path.to_owned();
        rt.block_on(async move {
            let stop = Arc::new(AtomicBool::new(false));
            let block_size = 4096;
            let max_blocks = (file_size / block_size).saturating_sub(1).max(1);

            let mut opts = monoio::fs::OpenOptions::new();
            opts.read(true);
            if direct {
                opts.custom_flags(libc::O_DIRECT);
            }
            let file = std::rc::Rc::new(opts.open(&path).await.expect("monoio open"));
            let (done_tx, mut done_rx) = futures::channel::mpsc::channel(concurrency);

            for _ in 0..concurrency {
                let file = file.clone();
                let stop = stop.clone();
                let mut done_tx = done_tx.clone();
                monoio::spawn(async move {
                    let mut rng = rand::thread_rng();
                    let mut buf = Box::new(super::Aligned4K([0u8; 4096]));
                    let mut samples = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let blk = rng.gen_range(0..max_blocks);
                        let offset = (blk * block_size) as u64;
                        let t0 = Instant::now();
                        let (res, rbuf) = file.read_exact_at(buf, offset).await;
                        buf = rbuf;
                        if let Err(e) = res {
                            eprintln!("monoio read_exact_at error: {e:?}");
                            break;
                        }
                        samples.push(t0.elapsed().as_micros() as u64);
                    }
                    use futures::SinkExt;
                    let _ = done_tx.send(samples).await;
                });
            }
            drop(done_tx);

            let t0 = Instant::now();
            monoio::time::sleep(duration).await;
            stop.store(true, Ordering::Relaxed);

            use futures::StreamExt;
            let mut all_samples = Vec::new();
            while let Some(s) = done_rx.next().await {
                all_samples.extend(s);
            }

            let actual_dur = t0.elapsed().as_secs_f64();
            let iops = all_samples.len() as f64 / actual_dur;
            (iops, super::compute_stats(all_samples))
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CLI Parsing & Orchestration
// ─────────────────────────────────────────────────────────────────────────────

fn parse_args() -> BenchConfig {
    let mut runtime = RuntimeChoice::All;
    let mut op = BenchOp::All;
    let mut file_size_mb = 64usize;
    let mut duration_secs = 5u64;
    let mut dir = std::env::temp_dir();
    let mut file_path = None;
    let mut direct = cfg!(target_os = "linux");

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runtime" | "-r" => {
                if let Some(v) = args.next() {
                    runtime = match v.to_lowercase().as_str() {
                        "miniss" => RuntimeChoice::Miniss,
                        "tokio" => RuntimeChoice::Tokio,
                        "std" => RuntimeChoice::Std,
                        "compio" => RuntimeChoice::Compio,
                        #[cfg(all(target_os = "linux", feature = "linux-bench"))]
                        "monoio" => RuntimeChoice::Monoio,
                        "all" => RuntimeChoice::All,
                        other => {
                            eprintln!("Unknown runtime {other:?}, using all");
                            RuntimeChoice::All
                        }
                    };
                }
            }
            "--op" | "-o" => {
                if let Some(v) = args.next() {
                    op = match v.to_lowercase().as_str() {
                        "seq-write" | "write" => BenchOp::SeqWrite,
                        "seq-read" | "read" => BenchOp::SeqRead,
                        "rand-read" | "iops" => BenchOp::RandRead,
                        "all" => BenchOp::All,
                        other => {
                            eprintln!("Unknown op {other:?}, using all");
                            BenchOp::All
                        }
                    };
                }
            }
            "--file-size-mb" | "--file-size" | "-s" => {
                if let Some(v) = args.next() {
                    file_size_mb = v.parse().unwrap_or(file_size_mb);
                }
            }
            "--file-path" | "-f" => {
                if let Some(v) = args.next() {
                    file_path = Some(PathBuf::from(v));
                }
            }
            "--duration" | "-d" => {
                if let Some(v) = args.next() {
                    duration_secs = v.parse().unwrap_or(duration_secs);
                }
            }
            "--dir" => {
                if let Some(v) = args.next() {
                    dir = PathBuf::from(v);
                }
            }
            "--direct" => {
                direct = true;
            }
            "--no-direct" => {
                direct = false;
            }
            _ => {}
        }
    }

    BenchConfig {
        runtime,
        op,
        file_size_mb: file_size_mb.max(4),
        block_sizes: vec![4 * 1024, 64 * 1024, 1024 * 1024],
        concurrencies: vec![1, 8, 32, 64],
        duration_secs: duration_secs.max(1),
        dir,
        file_path,
        direct,
    }
}

fn prepare_file(path: &Path, size_bytes: usize) {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .expect("prepare_file failed");
    let buf = vec![0x5au8; 64 * 1024];
    let mut written = 0usize;
    while written < size_bytes {
        let chunk = (size_bytes - written).min(buf.len());
        file.write_all(&buf[..chunk]).unwrap();
        written += chunk;
    }
    file.sync_all().unwrap();
}

fn main() {
    let cfg = parse_args();
    let (test_file, file_size_bytes, is_external_file) = if let Some(ref fp) = cfg.file_path {
        let size = std::fs::metadata(fp)
            .map(|m| m.len() as usize)
            .unwrap_or(cfg.file_size_mb * 1024 * 1024);
        (fp.clone(), size, true)
    } else {
        let tf = cfg.dir.join(format!("miniss_io_bench_{}.tmp", std::process::id()));
        (tf, cfg.file_size_mb * 1024 * 1024, false)
    };

    println!("============================================================");
    println!(" file_io_bench (PhotonLibOS-aligned File I/O Benchmark)");
    println!(" Target File:      {}", test_file.display());
    println!(" File Size:        {:.1} MB", file_size_bytes as f64 / (1024.0 * 1024.0));
    println!(" Direct I/O:       {}", cfg.direct);
    println!(" Runtime:          {:?}", cfg.runtime);
    println!(" Operations:       {:?}", cfg.op);
    println!("============================================================");

    let runtimes: Vec<&str> = match cfg.runtime {
        RuntimeChoice::Miniss => vec!["miniss"],
        RuntimeChoice::Tokio => vec!["tokio"],
        RuntimeChoice::Std => vec!["std"],
        RuntimeChoice::Compio => vec!["compio"],
        #[cfg(all(target_os = "linux", feature = "linux-bench"))]
        RuntimeChoice::Monoio => vec!["monoio"],
        RuntimeChoice::All => {
            #[allow(unused_mut)]
            let mut list = vec!["std", "tokio", "compio", "miniss"];
            #[cfg(all(target_os = "linux", feature = "linux-bench"))]
            list.push("monoio");
            list
        }
    };

    // ─────────────────────────────────────────────────────────────────────────
    // Sequential Write
    // ─────────────────────────────────────────────────────────────────────────
    if matches!(cfg.op, BenchOp::SeqWrite | BenchOp::All) && !is_external_file {
        println!("\n[1/3] Sequential Write Throughput (MB/s):");
        println!("| Runtime | Block: 4KB | Block: 64KB | Block: 1MB |");
        println!("|---------|------------|-------------|------------|");
        for rt in &runtimes {
            let mut speeds = Vec::new();
            for &bs in &cfg.block_sizes {
                let mb_s = match *rt {
                    "std" => bench_std_seq_write(&test_file, file_size_bytes, bs),
                    "tokio" => bench_tokio_seq_write(&test_file, file_size_bytes, bs),
                    "compio" => bench_compio_seq_write(&test_file, file_size_bytes, bs),
                    "miniss" => bench_miniss_seq_write(&test_file, file_size_bytes, bs),
                    #[cfg(all(target_os = "linux", feature = "linux-bench"))]
                    "monoio" => monoio_bench::bench_seq_write(&test_file, file_size_bytes, bs),
                    _ => 0.0,
                };
                speeds.push(mb_s);
            }
            println!(
                "| {:<7} | {:>10.2} | {:>11.2} | {:>10.2} |",
                rt, speeds[0], speeds[1], speeds[2]
            );
        }
    }

    if !is_external_file && (!test_file.exists() || matches!(cfg.op, BenchOp::SeqRead | BenchOp::All)) {
        prepare_file(&test_file, file_size_bytes);
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Sequential Read
    // ─────────────────────────────────────────────────────────────────────────
    if matches!(cfg.op, BenchOp::SeqRead | BenchOp::All) {
        println!("\n[2/3] Sequential Read Throughput (MB/s):");
        println!("| Runtime | Block: 4KB | Block: 64KB | Block: 1MB |");
        println!("|---------|------------|-------------|------------|");
        for rt in &runtimes {
            let mut speeds = Vec::new();
            for &bs in &cfg.block_sizes {
                let mb_s = match *rt {
                    "std" => bench_std_seq_read(&test_file, file_size_bytes, bs),
                    "tokio" => bench_tokio_seq_read(&test_file, file_size_bytes, bs),
                    "compio" => bench_compio_seq_read(&test_file, file_size_bytes, bs),
                    "miniss" => bench_miniss_seq_read(&test_file, file_size_bytes, bs),
                    #[cfg(all(target_os = "linux", feature = "linux-bench"))]
                    "monoio" => monoio_bench::bench_seq_read(&test_file, file_size_bytes, bs),
                    _ => 0.0,
                };
                speeds.push(mb_s);
            }
            println!(
                "| {:<7} | {:>10.2} | {:>11.2} | {:>10.2} |",
                rt, speeds[0], speeds[1], speeds[2]
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Random Read IOPS (4KB)
    // ─────────────────────────────────────────────────────────────────────────
    if matches!(cfg.op, BenchOp::RandRead | BenchOp::All) {
        println!("\n[3/3] Random Read 4KB IOPS & Latency (P99 µs) [Direct I/O: {}]:", cfg.direct);
        println!("| Runtime | QD=1 IOPS (P99) | QD=8 IOPS (P99) | QD=32 IOPS (P99) | QD=64 IOPS (P99) |");
        println!("|---------|-----------------|-----------------|------------------|------------------|");
        let duration = Duration::from_secs(cfg.duration_secs);
        for rt in &runtimes {
            let mut results = Vec::new();
            for &c in &cfg.concurrencies {
                let (iops, stats) = match *rt {
                    "std" => bench_std_rand_read(&test_file, file_size_bytes, c, duration, cfg.direct),
                    "tokio" => bench_tokio_rand_read(&test_file, file_size_bytes, c, duration, cfg.direct),
                    "compio" => bench_compio_rand_read(&test_file, file_size_bytes, c, duration, cfg.direct),
                    "miniss" => bench_miniss_rand_read(&test_file, file_size_bytes, c, duration, cfg.direct),
                    #[cfg(all(target_os = "linux", feature = "linux-bench"))]
                    "monoio" => monoio_bench::bench_rand_read(&test_file, file_size_bytes, c, duration, cfg.direct),
                    _ => (0.0, LatencyStats { count: 0, sum_us: 0, min_us: 0, max_us: 0, p50_us: 0, p90_us: 0, p99_us: 0 }),
                };
                results.push((iops, stats.p99_us));
            }
            println!(
                "| {:<7} | {:>7.0} ({:>4}µs) | {:>7.0} ({:>4}µs) | {:>8.0} ({:>4}µs) | {:>8.0} ({:>4}µs) |",
                rt,
                results[0].0, results[0].1,
                results[1].0, results[1].1,
                results[2].0, results[2].1,
                results[3].0, results[3].1,
            );
        }
    }

    if !is_external_file {
        let _ = std::fs::remove_file(&test_file);
    }
    println!("\nAll file I/O benchmarks completed cleanly.");
}
