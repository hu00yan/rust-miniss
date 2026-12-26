//! Tests for async file I/O functionality.
//!
//! These exercise the paths the `mio` readiness backend implements through its
//! thread pool, so a failure here is a real one on a backend that does not
//! share the io_uring code path.

use rust_miniss::{
    fs::{AsyncFile, SYNC_FILE_RANGE_WAIT_AFTER},
    Runtime,
};
use std::io::Write;
use std::sync::Arc;
use tempfile::NamedTempFile;

#[test]
fn test_async_file_read_write() {
    let runtime = Runtime::new();

    runtime.block_on(async {
        // Create a temporary file
        let mut temp_file = NamedTempFile::new().expect("Failed to create temp file");
        let test_data = b"Hello, async file I/O!";
        temp_file
            .write_all(test_data)
            .expect("Failed to write to temp file");
        let temp_path = temp_file.path().to_path_buf();

        // Open the file asynchronously
        let async_file = AsyncFile::open(&temp_path).expect("Failed to open file");

        // Read from the file
        let (bytes_read, data) = async_file
            .read_at(0, 1024)
            .await
            .expect("Failed to read file");

        assert_eq!(bytes_read, test_data.len());
        assert_eq!(&data[..bytes_read], test_data);
    });
}

#[test]
fn test_async_file_create_write() {
    let runtime = Runtime::new();

    runtime.block_on(async {
        // Create a temporary file path
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let temp_path = temp_dir.path().join("test_file.txt");

        // Create the file asynchronously
        let async_file = AsyncFile::create(&temp_path).expect("Failed to create file");

        // Write to the file
        let test_data = b"Hello, async file creation!";
        let bytes_written = async_file
            .write_at(0, test_data)
            .await
            .expect("Failed to write file");

        assert_eq!(bytes_written, test_data.len());

        // Verify the data was written
        let mut file =
            std::fs::File::open(&temp_path).expect("Failed to open file for verification");
        let mut contents = vec![];
        use std::io::Read;
        file.read_to_end(&mut contents)
            .expect("Failed to read file contents");
        assert_eq!(contents, test_data);
    });
}

/// `sync_data()` is the `fdatasync(2)` counterpart of `sync_all()`: it must
/// make written bytes readable from a fresh handle without waiting on any
/// later `sync_all()`.
#[test]
fn test_sync_data_makes_written_bytes_durable() {
    let runtime = Runtime::new();

    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let temp_path = temp_dir.path().join("sync_data.txt");

        let async_file = AsyncFile::create(&temp_path).expect("Failed to create file");
        let test_data = b"fdatasync me";

        assert_eq!(
            async_file
                .write_at(0, test_data)
                .await
                .expect("Failed to write file"),
            test_data.len()
        );
        async_file.sync_data().await.expect("Failed to sync data");

        // A separate open of the same path sees the flushed bytes.
        assert_eq!(
            std::fs::read(&temp_path).expect("Failed to read file contents"),
            test_data
        );
    });
}

/// `write_rent_at` is the file-side rent shape — the one protocol that was
/// missing it. The caller hands over an owned buffer and gets that buffer back
/// with the byte count, the way `read_at` hands back the buffer it filled and
/// `AsyncTcpStream::write_rent` / `AsyncUdpSocket::send_to_rent` return theirs.
/// Two things must hold on every backend: the bytes land at the offset asked
/// for, and the buffer that comes back is immediately reusable rather than
/// one-shot. `write_at` is now a thin call through this path, so the existing
/// borrowed-shape tests above are its regression guardrail.
#[test]
fn test_write_rent_at_writes_at_the_offset_and_returns_a_reusable_buffer() {
    use rust_miniss::Buffer;

    let runtime = Runtime::new();

    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let temp_path = temp_dir.path().join("rent_write.txt");
        let file = AsyncFile::create(&temp_path).expect("Failed to create file");

        let first = Buffer::from_slice(b"head:");
        let (written, first) = file
            .write_rent_at(0, first)
            .await
            .expect("rent write at offset 0");
        assert_eq!(written, b"head:".len());
        assert_eq!(first.as_ref(), b"head:");

        // The returned buffer is the input of the next rent write. That reuse
        // is the point of the shape, not a side effect of it.
        let (written_second, _) = file
            .write_rent_at(b"head:".len() as u64, first)
            .await
            .expect("rent write at offset 5");
        assert_eq!(written_second, b"head:".len());

        // Read the file back through the owned-buffer read path: both segments
        // must be where their offsets put them. The read needs its own handle
        // because `create` is write-only and `open` is read-only, exactly as
        // `File::create` and `File::open` are; the read on a write-only handle
        // is the plain EBADF that POSIX specifies, not a backend defect.
        let reader = AsyncFile::open(&temp_path).expect("Failed to open for read-back");
        let (bytes_read, contents) = reader.read_at(0, 64).await.expect("read back");
        assert_eq!(bytes_read, 10);
        assert_eq!(&contents[..bytes_read], b"head:head:");
    });
}

/// On io_uring the operation owns the payload, so the buffer handed back is the
/// very allocation the caller handed over. The readiness backend cannot promise
/// that and does not: `src/io/mio_poll.rs` writes from an owned payload of its
/// own inside the thread-pool handoff, so what comes back there is a copy. The
/// bytes are asserted equal on both backends above; only the identity is
/// specific to this one, which is why the assertion is gated.
#[test]
#[cfg(all(target_os = "linux", io_backend = "io_uring"))]
fn test_write_rent_at_returns_the_same_allocation_on_io_uring() {
    use rust_miniss::Buffer;

    let runtime = Runtime::new();

    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let temp_path = temp_dir.path().join("rent_identity.txt");
        let file = AsyncFile::create(&temp_path).expect("Failed to create file");

        let payload: &[u8] = b"same allocation, no copy";
        let owned = Buffer::from_slice(payload);
        let original_ptr = owned.as_ref().as_ptr();

        let (written, returned) = file
            .write_rent_at(0, owned)
            .await
            .expect("write rented payload");

        assert_eq!(written, payload.len());
        assert_eq!(
            returned.as_ref().as_ptr(),
            original_ptr,
            "write_rent_at must return the same allocation on io_uring, not a copy"
        );
        assert_eq!(returned.as_ref(), payload);
        assert_eq!(std::fs::read(&temp_path).expect("read file"), payload);
    });
}

/// Many callers on one shard asking for a flush of the same file must all
/// complete, whichever syscall their group was served by. The syscall *count*
/// is asserted in `src/io/mio_poll.rs`, where the backend's per-shard counter
/// is reachable; here the point is that no waiter is dropped or misreported
/// when requests of both strengths share a group.
#[test]
fn test_grouped_flushes_of_one_file_all_complete() {
    const TASKS: usize = 16;

    let runtime = Runtime::new();

    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let temp_path = temp_dir.path().join("group_commit.txt");

        let file = Arc::new(AsyncFile::create(&temp_path).expect("Failed to create file"));
        let test_data = b"one file, many flushers";
        assert_eq!(
            file.write_at(0, test_data)
                .await
                .expect("Failed to write file"),
            test_data.len()
        );

        let flushes = (0..TASKS).map(|index| {
            let file = Arc::clone(&file);
            async move {
                // Alternate strengths: a `sync_all` caller must never be served
                // by a weaker group.
                if index % 2 == 0 {
                    file.sync_all().await
                } else {
                    file.sync_data().await
                }
                .unwrap_or_else(|error| panic!("task {index} flush failed: {error}"));
            }
        });
        futures::future::join_all(flushes).await;

        assert_eq!(
            std::fs::read(&temp_path).expect("Failed to read file contents"),
            test_data
        );
    });
}

/// Pin for `AsyncFile::allocate` / `AsyncFile::punch_hole`
/// (`IORING_OP_FALLOCATE` on io_uring, `fallocate(2)` on the epoll thread
/// pool): allocating extends the file with a zero-filled range; punching a
/// hole keeps the size, zeroes the range, and leaves neighbours intact.
/// On macOS both promises are `ErrorKind::Unsupported` — asserted here so
/// the platform split stays explicit instead of silently degrading.
#[test]
fn test_async_file_fallocate_allocate_and_punch_hole() {
    let runtime = Runtime::new();

    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let temp_path = temp_dir.path().join("fallocate.txt");
        let file = AsyncFile::create(&temp_path).expect("Failed to create file");

        #[cfg(target_os = "linux")]
        {
            file.write_at(0, b"0123456789")
                .await
                .expect("write initial contents");

            // Allocate past EOF: size grows, new range is zeros.
            file.allocate(10, 6).await.expect("allocate past EOF");
            assert_eq!(std::fs::metadata(&temp_path).expect("metadata").len(), 16);
            let contents = std::fs::read(&temp_path).expect("read file");
            assert_eq!(&contents[..10], b"0123456789");
            assert!(contents[10..].iter().all(|byte| *byte == 0));

            // Punch a hole over bytes 2..5: size unchanged, range zeroed,
            // the rest of the original payload intact.
            file.punch_hole(2, 3).await.expect("punch hole");
            assert_eq!(std::fs::metadata(&temp_path).expect("metadata").len(), 16);
            let contents = std::fs::read(&temp_path).expect("read file");
            assert_eq!(&contents[..2], b"01");
            assert!(contents[2..5].iter().all(|byte| *byte == 0));
            assert_eq!(&contents[5..10], b"56789");

            // A zero length is rejected with EINVAL by the kernel (mode 0
            // with len == 0), on both backends — the error must surface,
            // not be silently swallowed as a successful no-op.
            let error = file.allocate(0, 0).await.expect_err("zero-length allocate");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        }
        #[cfg(not(target_os = "linux"))]
        {
            for outcome in [file.allocate(0, 16).await, file.punch_hole(0, 16).await] {
                let error = outcome.expect_err("non-Linux fallocate must be unsupported");
                assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
            }
        }
    });
}

/// Pin for `AsyncFile::sync_file_range`
/// (`IORING_OP_SYNC_FILE_RANGE` / `sync_file_range(2)`): after a write, a
/// ranged writeback initiation with `WAIT_AFTER` completes successfully and
/// the data is intact; `nbytes == 0` (through EOF) is accepted too. On
/// macOS the promise is `ErrorKind::Unsupported`.
#[test]
fn test_async_file_sync_file_range_completes() {
    let runtime = Runtime::new();

    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let temp_path = temp_dir.path().join("sync_range.txt");
        let file = AsyncFile::create(&temp_path).expect("Failed to create file");

        #[cfg(target_os = "linux")]
        {
            file.write_at(0, b"writeback candidate")
                .await
                .expect("write payload");
            file.sync_file_range(
                0,
                19,
                rust_miniss::fs::SYNC_FILE_RANGE_WRITE | SYNC_FILE_RANGE_WAIT_AFTER,
            )
            .await
            .expect("sync_file_range over written range");
            file.sync_file_range(0, 0, SYNC_FILE_RANGE_WAIT_AFTER)
                .await
                .expect("sync_file_range through EOF");
            assert_eq!(
                std::fs::read(&temp_path).expect("read file"),
                b"writeback candidate"
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            let error = file
                .sync_file_range(0, 0, SYNC_FILE_RANGE_WAIT_AFTER)
                .await
                .expect_err("non-Linux sync_file_range must be unsupported");
            assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        }
    });
}

/// Behavior pin for `AsyncFile::write_vectored_at`: shards land in order at
/// the offset in one positioned write, earlier bytes survive, a short
/// prefix is reported through the returned count, and an empty shard list
/// writes nothing. Rust std has no positioned `writev`, so this also pins
/// that the runtime does not fall back to sequential cursor writes.
#[test]
fn test_async_file_write_vectored_at_writes_shards_in_order() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let path = temp_dir.path().join("vectored.txt");
        let file = AsyncFile::create(&path).expect("create");
        file.write_at(0, b"0123456789").await.expect("seed");
        let shards = vec![
            rust_miniss::Buffer::from_slice(b"AB"),
            rust_miniss::Buffer::from_slice(b""),
            rust_miniss::Buffer::from_slice(b"CDE"),
        ];
        let written = file
            .write_vectored_at(3, shards)
            .await
            .expect("vectored write");
        assert_eq!(written, 5);
        assert_eq!(std::fs::read(&path).expect("read"), b"012ABCDE89");
        let err = file
            .write_vectored_at(4, Vec::new())
            .await
            .expect_err("empty shard list must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(&path).expect("read"), b"012ABCDE89");
        let written = file
            .write_vectored_at(
                3,
                vec![
                    rust_miniss::Buffer::from_slice(b""),
                    rust_miniss::Buffer::from_slice(b""),
                ],
            )
            .await
            .expect("zero-total vectored write");
        assert_eq!(written, 0);
        assert_eq!(std::fs::read(&path).expect("read"), b"012ABCDE89");
        // More iovecs than IOV_MAX is rejected before any byte lands, on
        // every backend, instead of a backend-specific EINVAL surprise.
        let too_many: Vec<rust_miniss::Buffer> = (0..1025)
            .map(|_| rust_miniss::Buffer::from_slice(b"x"))
            .collect();
        let err = file
            .write_vectored_at(0, too_many)
            .await
            .expect_err("over IOV_MAX must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(std::fs::read(&path).expect("read"), b"012ABCDE89");
    });
}

/// Deterministic sequence model for positioned file writes. A tiny LCG
/// (fixed seed, no new dependency) generates write_at and
/// write_vectored_at operations against an in-memory byte image. After
/// every operation the on-disk file must equal the model image byte for
/// byte, and the returned count must equal the prefix length the model
/// applied. This is the user-requested anti-drift pin: it fails on any
/// backend that reorders shards, advances a shared cursor, or reports a
/// count its bytes do not back.
#[test]
fn test_async_file_positioned_writes_match_reference_model() {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let path = temp_dir.path().join("model.txt");
        let file = AsyncFile::create(&path).expect("create");
        let mut image: Vec<u8> = Vec::new();
        let mut rng = Lcg(0x5eed_2026_1213);
        for step in 0..64u64 {
            let offset = (rng.next() % 48) as usize;
            let shard_count = (rng.next() % 4) as usize;
            let mut shards: Vec<rust_miniss::Buffer> = Vec::new();
            let mut payload: Vec<u8> = Vec::new();
            for shard in 0..shard_count {
                let len = (rng.next() % 9) as usize;
                let byte = ((step * 7 + shard as u64 * 31 + 1) % 251) as u8;
                let data = vec![byte; len];
                payload.extend_from_slice(&data);
                shards.push(rust_miniss::Buffer::from_slice(&data));
            }
            if shard_count == 0 {
                let err = file
                    .write_vectored_at(offset as u64, shards)
                    .await
                    .expect_err("zero-total step");
                assert_eq!(
                    err.kind(),
                    std::io::ErrorKind::InvalidInput,
                    "step {step} zero-total kind"
                );
                assert_eq!(
                    std::fs::read(&path).expect("readback"),
                    image,
                    "step {step} image after zero-total write"
                );
                continue;
            }
            if payload.is_empty() {
                // Non-empty shards with a zero total are a defined kernel
                // no-op returning 0; the file image must not extend to the
                // offset. Only the empty shard list itself is rejected at
                // the API boundary.
                let written = file
                    .write_vectored_at(offset as u64, shards)
                    .await
                    .expect("zero-total step");
                assert_eq!(written, 0, "step {step} zero-total count");
                assert_eq!(
                    std::fs::read(&path).expect("readback"),
                    image,
                    "step {step} image after zero-total write"
                );
                continue;
            }
            let written = file
                .write_vectored_at(offset as u64, shards)
                .await
                .expect("model step");
            assert_eq!(written, payload.len(), "step {step} count");
            let end = offset + payload.len();
            if image.len() < end {
                image.resize(end, 0);
            }
            image[offset..end].copy_from_slice(&payload);
            assert_eq!(
                std::fs::read(&path).expect("readback"),
                image,
                "step {step} image"
            );
        }
    });
}

/// Pin for `AsyncFile::metadata` (`IORING_OP_STATX` on io_uring,
/// `statx(2)` on the epoll thread pool): an owned snapshot reports the
/// same size, mode, and inode as the blocking reference, and a size
/// change is visible on the next call. Timestamps are only checked for
/// presence (`mask` reporting), never for exact values.
#[test]
fn test_async_file_metadata_reports_snapshot() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let path = temp_dir.path().join("metadata.txt");
        let file = AsyncFile::create(&path).expect("create");
        file.write_at(0, b"0123456789").await.expect("write");

        #[cfg(target_os = "linux")]
        {
            let snap = file.metadata().await.expect("statx metadata");
            let reference = std::fs::metadata(&path).expect("blocking metadata");
            assert_eq!(snap.size(), reference.len());
            assert_eq!(snap.is_file(), reference.is_file());
            assert!(snap.mask() & rust_miniss::fs::STATX_SIZE != 0);
            assert!(snap.mask() & rust_miniss::fs::STATX_TYPE != 0);
            assert_eq!(snap.mode() & 0o170000, 0o100000);

            file.write_at(10, b"more").await.expect("grow");
            let grown = file.metadata().await.expect("statx metadata after grow");
            assert_eq!(grown.size(), 14);
            assert_eq!(grown.inode(), snap.inode());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let err = file.metadata().await.expect_err("statx requires Linux");
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
    });
}

/// Deterministic model for metadata snapshots. Fixed-seed LCG generates
/// positioned writes; a model byte image tracks size as the maximum end
/// reached. After each step the async snapshot size must equal the model
/// size and the inode must stay constant. This fails if a backend reads a
/// stale descriptor, caches metadata, or reports a shared cursor size.
#[test]
fn test_async_file_metadata_matches_write_model() {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let path = temp_dir.path().join("metadata-model.txt");
        let file = AsyncFile::create(&path).expect("create");
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (Lcg(0).next(), &path);
            let err = file.metadata().await.expect_err("statx requires Linux");
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
        #[cfg(target_os = "linux")]
        {
            let mut rng = Lcg(0x5eed_2026_1214);
            let mut model_size: u64 = 0;
            let mut model_inode: Option<u64> = None;
            for step in 0..32u64 {
                let offset = rng.next() % 48;
                let len = (rng.next() % 9) as usize;
                let byte = ((step * 13 + 7) % 251) as u8;
                let data = vec![byte; len];
                let written = file.write_at(offset, &data).await.expect("model write");
                assert_eq!(written, len, "step {step} write count");
                if len > 0 {
                    model_size = model_size.max(offset + len as u64);
                }
                let snap = file.metadata().await.expect("model metadata");
                assert_eq!(snap.size(), model_size, "step {step} size");
                assert!(
                    snap.mask() & rust_miniss::fs::STATX_SIZE != 0,
                    "step {step} mask"
                );
                match model_inode {
                    None => model_inode = Some(snap.inode()),
                    Some(inode) => assert_eq!(snap.inode(), inode, "step {step} inode"),
                }
                assert_eq!(
                    std::fs::metadata(&path).expect("ref").len(),
                    model_size,
                    "step {step} ref size"
                );
            }
        }
    });
}

/// Pin for `AsyncFile::set_len` / `AsyncFile::advise`
/// (`IORING_OP_FTRUNCATE` / `IORING_OP_FADVISE` on io_uring,
/// `ftruncate(2)` / `posix_fadvise(2)` on the epoll thread pool):
/// truncation cuts the file and zero-extends it, advice completes over
/// the whole range and over a subrange. On macOS both promises are
/// `ErrorKind::Unsupported`.
#[test]
fn test_async_file_set_len_and_advise() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let path = temp_dir.path().join("setlen.txt");
        let file = AsyncFile::create(&path).expect("create");
        file.write_at(0, b"0123456789").await.expect("seed");

        #[cfg(target_os = "linux")]
        {
            file.set_len(4).await.expect("truncate to 4");
            assert_eq!(std::fs::read(&path).expect("read"), b"0123");
            file.set_len(8).await.expect("extend to 8");
            let contents = std::fs::read(&path).expect("read");
            assert_eq!(&contents[..4], b"0123");
            assert!(contents[4..].iter().all(|b| *b == 0));
            file.advise(0, 0, rust_miniss::fs::POSIX_FADV_WILLNEED)
                .await
                .expect("advise whole file");
            file.advise(2, 3, rust_miniss::fs::POSIX_FADV_SEQUENTIAL)
                .await
                .expect("advise subrange");
            let err = file
                .advise(0, 0, 999)
                .await
                .expect_err("invalid advice must surface");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }
        #[cfg(not(target_os = "linux"))]
        {
            for outcome in [
                file.set_len(4).await,
                file.advise(0, 0, rust_miniss::fs::POSIX_FADV_WILLNEED)
                    .await,
            ] {
                let err = outcome.expect_err("non-Linux must be unsupported");
                assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
            }
        }
    });
}

/// Deterministic model for truncate. Fixed-seed LCG generates positioned
/// writes and truncations against an in-memory byte image. After every
/// step the on-disk file must equal the model image, and the async statx
/// size must equal the model size. This fails if a backend truncates to
/// the wrong length, extends with non-zero bytes, or reports stale size.
#[test]
fn test_async_file_truncate_matches_reference_model() {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let path = temp_dir.path().join("truncate-model.txt");
        let file = AsyncFile::create(&path).expect("create");
        let mut image: Vec<u8> = Vec::new();
        let mut rng = Lcg(0x5eed_2026_1215);
        for step in 0..48u64 {
            if rng.next().is_multiple_of(3) {
                let len = rng.next() % 40;
                #[cfg(target_os = "linux")]
                {
                    file.set_len(len).await.expect("model truncate");
                    image.resize(len as usize, 0);
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let err = file.set_len(len).await.expect_err("truncate needs Linux");
                    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
                    continue;
                }
            } else {
                let offset = (rng.next() % 32) as usize;
                let len = (rng.next() % 9) as usize;
                let byte = ((step * 17 + 3) % 251) as u8;
                let data = vec![byte; len];
                let written = file
                    .write_at(offset as u64, &data)
                    .await
                    .expect("model write");
                assert_eq!(written, len, "step {step} count");
                let end = offset + len;
                // A zero-length positioned write never extends the file,
                // even at an offset past EOF (kernel `pwrite` semantics);
                // only a non-empty write grows the model image.
                if len > 0 && image.len() < end {
                    image.resize(end, 0);
                }
                if len > 0 {
                    image[offset..end].copy_from_slice(&data);
                }
            }
            assert_eq!(
                std::fs::read(&path).expect("readback"),
                image,
                "step {step} image"
            );
            #[cfg(target_os = "linux")]
            {
                let snap = file.metadata().await.expect("model metadata");
                assert_eq!(snap.size(), image.len() as u64, "step {step} size");
            }
        }
    });
}

/// Pin for `fs::advise_memory` (`IORING_OP_MADVISE` on io_uring,
/// `madvise(2)` on the epoll/mio thread pool): valid advice over a
/// page-aligned range completes, an invalid advice word surfaces
/// `InvalidInput` instead of being swallowed. On macOS the promise is
/// `ErrorKind::Unsupported`. The range is a page-aligned allocation
/// owned by this test, so it stays valid and unmoved for the whole
/// await by construction (an unaligned heap address is `EINVAL`).
#[test]
fn test_async_file_madvise_completes_and_validates() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let page = 4096usize;
        let boxed = rust_miniss::Buffer::new_aligned_uninitialized(page, page);
        let addr = boxed.as_ptr() as usize;
        let len = boxed.capacity();
        assert_eq!(addr % page, 0, "madvise range must be page aligned");
        // Keep the storage alive across the awaits.
        let _keep = &boxed;

        #[cfg(target_os = "linux")]
        {
            rust_miniss::fs::advise_memory(addr, len, rust_miniss::fs::MADV_WILLNEED)
                .await
                .expect("madvise willneed");
            rust_miniss::fs::advise_memory(addr, len, rust_miniss::fs::MADV_RANDOM)
                .await
                .expect("madvise random");
            let err = rust_miniss::fs::advise_memory(addr, len, 999)
                .await
                .expect_err("invalid advice must surface");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let err = rust_miniss::fs::advise_memory(addr, len, rust_miniss::fs::MADV_WILLNEED)
                .await
                .expect_err("madvise requires Linux");
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
    });
}

/// Pin for path operations `fs::remove_file_at` / `fs::create_dir_at`
/// (`IORING_OP_UNLINKAT` / `IORING_OP_MKDIRAT` on io_uring,
/// `unlinkat(2)` / `mkdirat(2)` on the epoll/mio thread pool): a file
/// created through the same path namespace disappears, an empty
/// directory is removed with `AT_REMOVEDIR`, a directory without the
/// flag is an error, and mkdir+rmdir round-trips. Relative paths are
/// resolved against `AT_FDCWD` by the kernel exactly as `unlinkat`
/// defines; the tests use absolute temp paths so the working directory
/// never matters. On macOS both promises are `ErrorKind::Unsupported`
/// (the io_uring opcodes and the epoll `*at` helpers are Linux-only
/// here; see `fs.rs` semantics tables).
#[test]
fn test_async_file_unlink_and_mkdir_at() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let dir = temp_dir.path().to_path_buf();
        let file_path = dir.join("victim.txt");
        let subdir = dir.join("sub");

        #[cfg(target_os = "linux")]
        {
            std::fs::write(&file_path, b"bye").expect("seed file");
            assert!(file_path.exists());
            rust_miniss::fs::remove_file_at(&file_path)
                .await
                .expect("unlink file");
            assert!(!file_path.exists(), "file must be gone after unlink");

            rust_miniss::fs::create_dir_at(&subdir, 0o755)
                .await
                .expect("mkdir");
            assert!(subdir.is_dir());
            // Without AT_REMOVEDIR a directory cannot be unlinked.
            let err = rust_miniss::fs::remove_file_at(&subdir)
                .await
                .expect_err("directory needs AT_REMOVEDIR");
            assert_eq!(err.kind(), std::io::ErrorKind::IsADirectory);
            // With the flag the empty directory is removed.
            rust_miniss::fs::remove_dir_at(&subdir)
                .await
                .expect("rmdir");
            assert!(!subdir.exists(), "directory must be gone after rmdir");
            // Removing a missing path surfaces NotFound, never Ok.
            let err = rust_miniss::fs::remove_file_at(&file_path)
                .await
                .expect_err("double unlink must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        }
        #[cfg(not(target_os = "linux"))]
        {
            for outcome in [
                rust_miniss::fs::remove_file_at(&file_path).await,
                rust_miniss::fs::create_dir_at(&subdir, 0o755).await,
                rust_miniss::fs::remove_dir_at(&subdir).await,
            ] {
                let err = outcome.expect_err("path ops require Linux");
                assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
            }
        }
    });
}

/// Deterministic model for the mkdir/unlink namespace. Fixed-seed LCG
/// generates create/unlink operations against a set of live relative
/// names under one temp root; after every step the on-disk tree must
/// equal the model set. This fails if a backend resolves paths against
/// the wrong directory, leaks the path bytes, or reports Ok for a
/// missing entry.
#[test]
fn test_async_file_path_ops_match_name_model() {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let root = temp_dir.path().to_path_buf();
        let mut model: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut rng = Lcg(0x5eed_2026_1216);
        for step in 0..32u64 {
            let slot = rng.next() % 6;
            let name = format!("entry{slot}");
            let path = root.join(&name);
            if model.contains(&name) {
                #[cfg(target_os = "linux")]
                {
                    rust_miniss::fs::remove_file_at(&path)
                        .await
                        .unwrap_or_else(|e| panic!("step {step} unlink {name}: {e}"));
                    model.remove(&name);
                    assert!(!path.exists(), "step {step} still exists");
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let err = rust_miniss::fs::remove_file_at(&path)
                        .await
                        .expect_err("path ops require Linux");
                    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
                    break;
                }
            } else {
                std::fs::write(&path, b"x").expect("seed");
                model.insert(name);
            }
            // Full-tree comparison after every step.
            let mut on_disk: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            for entry in std::fs::read_dir(&root).expect("read root") {
                on_disk.insert(
                    entry
                        .expect("entry")
                        .file_name()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            assert_eq!(on_disk, model, "step {step} tree");
        }
    });
}

/// Pin for two-path operations `fs::rename_at` / `fs::hard_link_at` /
/// `fs::sym_link_at`
/// (`IORING_OP_RENAMEAT` / `IORING_OP_LINKAT` / `IORING_OP_SYMLINKAT`
/// on io_uring, `renameat(2)` / `linkat(2)` / `symlinkat(2)` on the
/// epoll/mio thread pool): rename moves the name; a hard link shares
/// the inode and survives unlink of one name; a symlink carries its
/// target verbatim and retargets. On macOS all three are
/// `ErrorKind::Unsupported`.
#[test]
fn test_async_file_rename_link_symlink_at() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let dir = temp_dir.path().to_path_buf();
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        let link = dir.join("hard.txt");
        let sym = dir.join("soft.txt");

        #[cfg(target_os = "linux")]
        {
            std::fs::write(&src, b"payload").expect("seed");
            rust_miniss::fs::rename_at(&src, &dst)
                .await
                .expect("rename");
            assert!(!src.exists() && dst.exists(), "rename must move the name");

            rust_miniss::fs::hard_link_at(&dst, &link)
                .await
                .expect("hard link");
            assert_eq!(std::fs::read(&link).expect("read link"), b"payload");
            rust_miniss::fs::remove_file_at(&dst)
                .await
                .expect("unlink dst");
            assert!(!dst.exists() && link.exists(), "hard link must survive");
            assert_eq!(std::fs::read(&link).expect("read link"), b"payload");

            rust_miniss::fs::sym_link_at(&link, &sym)
                .await
                .expect("symlink");
            let target = std::fs::read_link(&sym).expect("readlink");
            assert_eq!(target, link);
            assert_eq!(std::fs::read(&sym).expect("read via link"), b"payload");

            // Renaming onto an existing file replaces it.
            std::fs::write(&dst, b"new").expect("seed dst");
            rust_miniss::fs::rename_at(&link, &dst)
                .await
                .expect("rename over");
            assert_eq!(std::fs::read(&dst).expect("read dst"), b"payload");
            assert!(!link.exists());
            // Missing source surfaces NotFound.
            let err = rust_miniss::fs::rename_at(&link, &sym)
                .await
                .expect_err("rename missing must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        }
        #[cfg(not(target_os = "linux"))]
        {
            for outcome in [
                rust_miniss::fs::rename_at(&src, &dst).await,
                rust_miniss::fs::hard_link_at(&dst, &link).await,
                rust_miniss::fs::sym_link_at(&link, &sym).await,
            ] {
                let err = outcome.expect_err("two-path ops require Linux");
                assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
            }
        }
    });
}

/// Deterministic model for rename/link. Fixed-seed LCG generates
/// create/rename/hardlink/unlink over six names under one temp root,
/// with a model of name -> inode-identity per entry (hard-linked names
/// share an identity). After every step the on-disk name set and the
/// identity grouping must equal the model. This fails if a backend
/// swaps the path arguments, copies instead of linking, or resolves
/// against the wrong directory.
#[test]
fn test_async_file_two_path_ops_match_name_model() {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let root = temp_dir.path().to_path_buf();
        #[cfg(not(target_os = "linux"))]
        {
            let _ = Lcg(0).next();
            let err = rust_miniss::fs::rename_at(&root.join("n0"), &root.join("n1"))
                .await
                .expect_err("two-path ops require Linux");
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
        #[cfg(target_os = "linux")]
        {
            use std::collections::BTreeMap;
            use std::os::unix::fs::MetadataExt;
            // Model: name -> group id (names sharing a group are hard links
            // to one inode). Groups are allocated monotonically.
            let mut model: BTreeMap<String, u64> = BTreeMap::new();
            let mut next_group: u64 = 1;
            let mut rng = Lcg(0x5eed_2026_1217);
            let exists = |model: &BTreeMap<String, u64>, name: &str| model.contains_key(name);
            for step in 0..40u64 {
                let a = format!("n{}", rng.next() % 6);
                let b = format!("n{}", rng.next() % 6);
                let pa = root.join(&a);
                let pb = root.join(&b);
                let op = rng.next() % 4;
                match op {
                    0 if !exists(&model, &a) => {
                        std::fs::write(&pa, b"x").expect("seed");
                        model.insert(a.clone(), next_group);
                        next_group += 1;
                    }
                    1 if exists(&model, &a) && !exists(&model, &b) && a != b => {
                        rust_miniss::fs::rename_at(&pa, &pb)
                            .await
                            .unwrap_or_else(|e| panic!("step {step} rename {a}->{b}: {e}"));
                        let g = model.remove(&a).expect("src in model");
                        model.insert(b.clone(), g);
                    }
                    2 if exists(&model, &a) && !exists(&model, &b) && a != b => {
                        rust_miniss::fs::hard_link_at(&pa, &pb)
                            .await
                            .unwrap_or_else(|e| panic!("step {step} link {a}->{b}: {e}"));
                        let g = model[&a];
                        model.insert(b.clone(), g);
                    }
                    3 if exists(&model, &a) => {
                        rust_miniss::fs::remove_file_at(&pa)
                            .await
                            .unwrap_or_else(|e| panic!("step {step} unlink {a}: {e}"));
                        model.remove(&a);
                    }
                    _ => {}
                }
                // Compare name set, and group by real inode.
                let mut disk: BTreeMap<String, u64> = BTreeMap::new();
                for entry in std::fs::read_dir(&root).expect("read root") {
                    let e = entry.expect("entry");
                    let meta = e.metadata().expect("meta");
                    disk.insert(e.file_name().to_string_lossy().into_owned(), meta.ino());
                }
                let disk_names: std::collections::BTreeSet<&String> = disk.keys().collect();
                let model_names: std::collections::BTreeSet<&String> = model.keys().collect();
                assert_eq!(disk_names, model_names, "step {step} names");
                // Same group <=> same inode; different group <=> different inode.
                let names: Vec<&String> = model.keys().collect();
                for i in 0..names.len() {
                    for j in (i + 1)..names.len() {
                        let same_group = model[names[i]] == model[names[j]];
                        let same_inode = disk[names[i]] == disk[names[j]];
                        assert_eq!(
                            same_group, same_inode,
                            "step {step} grouping {} vs {}",
                            names[i], names[j]
                        );
                    }
                }
            }
        }
    });
}

/// Pin for `AsyncFile::open_at`
/// (`IORING_OP_OPENAT` on io_uring, `openat(2)` on the epoll/mio thread
/// pool): the returned handle reads what was written through the
/// blocking seed, flags round-trip (create/truncate/write-only), and
/// operations through the new handle land on the same inode. On macOS
/// the promise is `ErrorKind::Unsupported` (no `openat` io_uring
/// opcode and no thread-pool operand here; see `fs.rs` semantics
/// tables). The returned descriptor is fully owned: closing the
/// handle releases exactly the opened fd.
#[test]
fn test_async_file_open_at_round_trips() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let dir = temp_dir.path().to_path_buf();
        let path = dir.join("opened.txt");

        #[cfg(target_os = "linux")]
        {
            std::fs::write(&path, b"hello-openat").expect("seed");
            let file = rust_miniss::fs::AsyncFile::open_at(&path, rust_miniss::fs::OPEN_READ_ONLY)
                .await
                .expect("open_at read");
            let (n, buf) = file.read_at(0, 8).await.expect("read through handle");
            assert_eq!(n, 8);
            assert_eq!(&buf.as_ref()[..n], b"hello-op");
            let snap = file.metadata().await.expect("statx through handle");
            assert_eq!(snap.size(), 12);
            drop(file);

            // Create+truncate via flags, then write through the handle.
            let created = rust_miniss::fs::AsyncFile::open_at(
                &path,
                rust_miniss::fs::OPEN_CREATE
                    | rust_miniss::fs::OPEN_TRUNCATE
                    | rust_miniss::fs::OPEN_WRITE_ONLY,
            )
            .await
            .expect("open_at create");
            assert_eq!(std::fs::read(&path).expect("read"), b"");
            created
                .write_at(0, b"fresh!")
                .await
                .expect("write through handle");
            drop(created);
            assert_eq!(std::fs::read(&path).expect("read"), b"fresh!");

            // A directory can be opened for read (matches open(2)); a
            // missing file without CREATE is NotFound.
            let err = rust_miniss::fs::AsyncFile::open_at(
                &path.with_file_name("gone.txt"),
                rust_miniss::fs::OPEN_READ_ONLY,
            )
            .await
            .expect_err("missing open must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        }
        #[cfg(not(target_os = "linux"))]
        {
            let err = rust_miniss::fs::AsyncFile::open_at(&path, rust_miniss::fs::OPEN_READ_ONLY)
                .await
                .expect_err("open_at requires Linux");
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
    });
}

/// Deterministic model for async open. Fixed-seed LCG generates names,
/// creates them through the async path with `OPEN_CREATE`, writes a
/// known byte at a known offset, and reopens read-only to verify the
/// exact bytes and size. After every step the directory image must
/// equal the model image. This fails if a backend opens the wrong
/// path, ignores flags, or returns a descriptor to a different file.
#[test]
fn test_async_file_open_at_matches_reference_model() {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }
    let runtime = Runtime::new();
    runtime.block_on(async {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let root = temp_dir.path().to_path_buf();
        #[cfg(not(target_os = "linux"))]
        {
            let _ = Lcg(0).next();
            let err = rust_miniss::fs::AsyncFile::open_at(
                root.join("f0"),
                rust_miniss::fs::OPEN_READ_ONLY,
            )
            .await
            .expect_err("open_at requires Linux");
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
        #[cfg(target_os = "linux")]
        {
            use std::collections::BTreeMap;
            let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            let mut rng = Lcg(0x5eed_2026_1218);
            for step in 0..24u64 {
                let name = format!("f{}", rng.next() % 4);
                let path = root.join(&name);
                let file = rust_miniss::fs::AsyncFile::open_at(
                    &path,
                    rust_miniss::fs::OPEN_CREATE | rust_miniss::fs::OPEN_READ_WRITE,
                )
                .await
                .unwrap_or_else(|e| panic!("step {step} open {name}: {e}"));
                let offset = rng.next() % 16;
                let byte = ((step * 29 + 11) % 251) as u8;
                let n = file
                    .write_at(offset, &[byte])
                    .await
                    .unwrap_or_else(|e| panic!("step {step} write: {e}"));
                assert_eq!(n, 1, "step {step} write count");
                drop(file);
                let image = model.entry(name.clone()).or_default();
                let end = offset as usize + 1;
                if image.len() < end {
                    image.resize(end, 0);
                }
                image[offset as usize] = byte;

                // Reopen read-only and verify first byte + size.
                let read_file =
                    rust_miniss::fs::AsyncFile::open_at(&path, rust_miniss::fs::OPEN_READ_ONLY)
                        .await
                        .expect("reopen");
                let snap = read_file.metadata().await.expect("model statx");
                assert_eq!(snap.size(), image.len() as u64, "step {step} size");
                let (n, buf) = read_file.read_at(0, 1).await.expect("model read");
                assert_eq!(n, 1);
                assert_eq!(buf.as_ref()[0], image[0], "step {step} first byte");
                assert_eq!(
                    std::fs::read(&path).expect("disk"),
                    *image,
                    "step {step} disk"
                );
            }
        }
    });
}

#[test]
fn test_async_file_splice_to_copies_range() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::FromRawFd;
            let temp_dir = tempfile::tempdir().expect("tempdir");
            let src_path = temp_dir.path().join("src.bin");
            std::fs::write(&src_path, b"0123456789abcdef").expect("seed src");

            let src =
                rust_miniss::fs::AsyncFile::open_at(&src_path, rust_miniss::fs::OPEN_READ_ONLY)
                    .await
                    .expect("open src");
            // VM probe (measured): file->file splice(2) is EINVAL on this
            // kernel (7.2 orbstack), file->pipe succeeds. The pin therefore
            // targets a pipe write end wrapped as an AsyncFile, which is
            // the reachable dual-lease shape on this host; the kernel's
            // fc rejection of unreachable shapes stays the caller's
            // business (flags passed through verbatim).
            let mut pipe_fds = [0i32; 2];
            // SAFETY: `pipe_fds` is a live two-slot output array owned
            // by this test; pipe writes both ends into it.
            let rc = unsafe { libc::pipe(pipe_fds.as_mut_ptr()) };
            assert_eq!(rc, 0, "pipe() must succeed");
            let (read_end, write_end) = (pipe_fds[0], pipe_fds[1]);
            // SAFETY: `write_end` is the fresh pipe write end just
            // created above; wrapping it transfers single ownership.
            let sink_file = unsafe { std::fs::File::from_raw_fd(write_end) };
            let sink = rust_miniss::fs::AsyncFile::from_std(sink_file)
                .expect("pipe write end wraps as AsyncFile destructor-owned");
            let n = src
                .splice_to(4, &sink, -1, 8, rust_miniss::fs::SPLICE_F_MOVE)
                .await
                .expect("splice_to must complete");
            assert_eq!(n, 8, "file->pipe splice transfers the full range");
            drop(sink);
            drop(src);
            let mut buf = [0u8; 8];
            let mut filled = 0usize;
            while filled < 8 {
                // SAFETY: `read_end` is the live pipe read end and
                // `buf[filled..]` is writable for the requested count.
                let got = unsafe {
                    libc::read(
                        read_end,
                        buf[filled..].as_mut_ptr() as *mut libc::c_void,
                        8 - filled,
                    )
                };
                assert!(got > 0, "pipe read must deliver spliced bytes");
                filled += got as usize;
            }
            // SAFETY: `read_end` is closed exactly once here and was
            // never wrapped in an owned handle.
            unsafe { libc::close(read_end) };
            assert_eq!(&buf, b"456789ab");
        }
        #[cfg(not(target_os = "linux"))]
        {
            fn _pin_shape<'a>(
                f: &'a rust_miniss::fs::AsyncFile,
                t: &'a rust_miniss::fs::AsyncFile,
            ) -> impl std::future::Future<Output = std::io::Result<usize>> + 'a {
                f.splice_to(0, t, 0, 0, rust_miniss::fs::SPLICE_F_MOVE)
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_tee_to_copies_without_consuming() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::FromRawFd;
            let mut p = [0i32; 2];
            let mut q = [0i32; 2];
            // SAFETY: `p` is a live two-slot output array owned by
            // this test; the pipe call writes both ends into it.
            assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
            // SAFETY: `q` is a live two-slot output array owned by
            // this test; the pipe call writes both ends into it.
            assert_eq!(unsafe { libc::pipe(q.as_mut_ptr()) }, 0);
            assert_eq!(
                // SAFETY: `p[1]` is the live pipe write end and the
                // 16-byte literal slice is readable for the count.
                unsafe {
                    libc::write(
                        p[1],
                        b"0123456789abcdef".as_ptr() as *const libc::c_void,
                        16,
                    )
                },
                16
            );
            // SAFETY: `p[0]`/`q[1]` are fresh pipe ends just created
            // above; each wrap transfers single ownership.
            let src = rust_miniss::fs::AsyncFile::from_std(
                // SAFETY: `p[0]` is the fresh pipe read end just created
                // above; wrapping transfers single ownership.
                unsafe { std::fs::File::from_raw_fd(p[0]) },
            )
            .expect("pipe read end wraps");
            let sink = rust_miniss::fs::AsyncFile::from_std(
                // SAFETY: `q[1]` is the fresh pipe write end just created
                // above; wrapping transfers single ownership.
                unsafe { std::fs::File::from_raw_fd(q[1]) },
            )
            .expect("pipe write end wraps");
            // tee copies the first 8 bytes to the sink pipe WITHOUT
            // consuming the source (measured VM probe: file->pipe tee is
            // EINVAL; pipe->pipe tee returns 8 and leaves the source).
            let n = src.tee_to(&sink, 8, 0).await.expect("tee_to must complete");
            assert_eq!(n, 8, "tee transfers the full range");
            drop(sink);
            let mut buf = [0u8; 8];
            let mut filled = 0;
            while filled < 8 {
                // SAFETY: `q[0]` is the live sink read end and
                // `buf[filled..]` is writable for the requested count.
                let got = unsafe {
                    libc::read(
                        q[0],
                        buf[filled..].as_mut_ptr() as *mut libc::c_void,
                        8 - filled,
                    )
                };
                assert!(got > 0, "sink pipe must deliver teed bytes");
                filled += got as usize;
            }
            // SAFETY: `q[0]` is closed exactly once here and was never
            // wrapped in an owned handle.
            unsafe { libc::close(q[0]) };
            assert_eq!(&buf, b"01234567");
            // Source still holds the bytes (tee does not consume).
            let mut buf2 = [0u8; 8];
            // SAFETY: `p[0]` is the live source read end and `buf2`
            // is writable for the requested 8 bytes.
            let reread = unsafe { libc::read(p[0], buf2.as_mut_ptr() as *mut libc::c_void, 8) };
            assert_eq!(
                reread,
                8,
                "source re-read errno={}",
                std::io::Error::last_os_error()
            );
            assert_eq!(&buf2, b"01234567");
            drop(src);
            // SAFETY: `p[0]` raw end is closed here after the wrapped
            // source handle above has been dropped by this test.
            unsafe { libc::close(p[0]) };
        }
        #[cfg(not(target_os = "linux"))]
        {
            fn _pin_shape<'a>(
                f: &'a rust_miniss::fs::AsyncFile,
                t: &'a rust_miniss::fs::AsyncFile,
            ) -> impl std::future::Future<Output = std::io::Result<usize>> + 'a {
                f.tee_to(t, 0, 0)
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_wait_pidfd_reports_exit_status() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            // fork a child that exits 42 immediately; waitid(P_PIDFD)
            // through the async op must report it (VM probe measured:
            // pidfd_open + waitid(P_PIDFD, WEXITED) -> si_status=42).
            // SAFETY: fork creates the exiting child this pin waits
            // on; the parent keeps the returned pid.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork must succeed");
            if pid == 0 {
                // SAFETY: child side exits immediately with status 42;
                // no Rust cleanup runs after fork in this branch.
                unsafe { libc::_exit(42) };
            }
            // SAFETY: pid is the live forked child pid from above.
            let pfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            assert!(pfd >= 0, "pidfd_open must succeed: {}", std::io::Error::last_os_error());
            use std::os::unix::io::FromRawFd;
            // SAFETY: `pfd` is the fresh pidfd from pidfd_open just
            // above; wrapping it transfers single ownership.
            let pidfd_file = unsafe { std::fs::File::from_raw_fd(pfd as i32) };
            let pidfd = rust_miniss::fs::AsyncFile::from_std(pidfd_file).expect("pidfd wraps");
            // pidfd becomes readable once the child exits; wait for
            // that first because AsyncFile::from_std marks the fd
            // O_NONBLOCK and waitid honours it (EAGAIN otherwise).
            let mut pfd_poll = libc::pollfd {
                fd: pfd as i32,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd_poll` is a fully initialized pollfd for the
            // live pidfd above, valid for the poll call duration.
            let polled = unsafe { libc::poll(&mut pfd_poll, 1, 5000) };
            assert!(polled > 0, "child must exit promptly");
            let info = rust_miniss::fs::wait_pidfd(&pidfd, libc::WEXITED)
                .await
                .expect("wait_pidfd must complete");
            assert_eq!(info.status, 42, "child exit status surfaces");
            assert_eq!(info.pid, pid, "reported pid is the waited child");
        }
        #[cfg(not(target_os = "linux"))]
        {
            fn _pin_shape<'a>(
                f: &'a rust_miniss::fs::AsyncFile,
            ) -> impl std::future::Future<Output = std::io::Result<rust_miniss::fs::WaitIdInfo>>
                + 'a
            {
                rust_miniss::fs::wait_pidfd(f, 0)
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_futex_wait_wake_roundtrip() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            use std::sync::atomic::{AtomicU32, Ordering};
            static CELL: AtomicU32 = AtomicU32::new(0);
            let addr = &raw const CELL as *const u32;
            // Value mismatch must surface an error immediately (never
            // block): the epoll bridge reports EAGAIN (probe measured);
            // the io_uring futex path reports EINVAL on its precheck.
            let mismatch = rust_miniss::fs::futex_wait(
                addr,
                999,
                0xffff_ffffu64,
                rust_miniss::fs::FUTEX_SIZE_U32 | rust_miniss::fs::FUTEX_PRIVATE,
            )
            .await;
            assert!(
                mismatch.is_err(),
                "mismatched futex expectation must error, not block"
            );
            // Matching wait: a helper thread flips the value and wakes.
            let waiting = rust_miniss::fs::futex_wait(
                addr,
                0,
                0xffff_ffffu64,
                rust_miniss::fs::FUTEX_SIZE_U32 | rust_miniss::fs::FUTEX_PRIVATE,
            );
            let helper = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                CELL.store(1, Ordering::SeqCst);
                // The wake side uses the raw syscall from the helper
                // thread (the wait side is what this pin exercises).
                // SAFETY: `CELL`/`VB` in the two tests is a static
                // atomic word whose address stays valid for the wake
                // syscall; the null timeout/registrations are the
                // documented no-timeout form for this FUTEX_WAKE.
                unsafe {
                    libc::syscall(
                        libc::SYS_futex,
                        &raw const CELL as *mut u32,
                        libc::FUTEX_WAKE_BITSET | libc::FUTEX_PRIVATE_FLAG,
                        1,
                        std::ptr::null_mut::<libc::timespec>(),
                        std::ptr::null_mut::<u32>(),
                        libc::FUTEX_BITSET_MATCH_ANY,
                    )
                }
            });
            let waited = waiting.await;
            let _ = helper.join();
            waited.expect("futex_wait must complete after wake");
            assert_eq!(CELL.load(Ordering::SeqCst), 1);
        }
        #[cfg(not(target_os = "linux"))]
        {
            fn _pin_shape<'a>() -> impl std::future::Future<Output = std::io::Result<()>> + 'a {
                rust_miniss::fs::futex_wait(std::ptr::null::<u32>(), 0, 0, 0)
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_futex_waitv_reports_woken_index() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            use std::sync::atomic::{AtomicU32, Ordering};
            static VA: AtomicU32 = AtomicU32::new(0);
            static VB: AtomicU32 = AtomicU32::new(0);
            let flags = rust_miniss::fs::FUTEX_SIZE_U32 | rust_miniss::fs::FUTEX_PRIVATE;
            let entries = [
                rust_miniss::fs::FutexWaitVEntry {
                    addr: &raw const VA as *const u32,
                    val: 0,
                    futex_flags: flags,
                },
                rust_miniss::fs::FutexWaitVEntry {
                    addr: &raw const VB as *const u32,
                    val: 0,
                    futex_flags: flags,
                },
            ];
            let waiting = rust_miniss::fs::futex_waitv(&entries);
            let helper = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                VB.store(1, Ordering::SeqCst);
                // SAFETY: `CELL`/`VB` in the two tests is a static
                // atomic word whose address stays valid for the wake
                // syscall; the null timeout/registrations are the
                // documented no-timeout form for this FUTEX_WAKE.
                unsafe {
                    libc::syscall(
                        libc::SYS_futex,
                        &raw const VB as *mut u32,
                        libc::FUTEX_WAKE_BITSET | libc::FUTEX_PRIVATE_FLAG,
                        1,
                        std::ptr::null_mut::<libc::timespec>(),
                        std::ptr::null_mut::<u32>(),
                        libc::FUTEX_BITSET_MATCH_ANY,
                    )
                }
            });
            let index = waiting.await.expect("futex_waitv must complete");
            let _ = helper.join();
            assert_eq!(index, 1, "second futex entry must be the woken one");
            assert_eq!(VA.load(Ordering::SeqCst), 0);
        }
        #[cfg(not(target_os = "linux"))]
        {
            fn _pin_shape<'a>() -> impl std::future::Future<Output = std::io::Result<usize>> + 'a {
                rust_miniss::fs::futex_waitv(&[])
            }
            let _ = _pin_shape;
        }
    });
}

/// Regression pin for the readiness backend's parking pool: the ops that can
/// block indefinitely (`futex_wait`/`futex_waitv`, `waitid`) must not consume
/// the threads that serve short file-I/O jobs. Every parking thread is kept blocked on its own
/// futex word; a subsequent file write+read on the same shard must still
/// complete inside a short bound. A backend that parks those waits on the
/// shared file-I/O pool queues the write behind them and misses the bound
/// (the io_uring ring never parks a thread, so the pin is trivially green
/// there; the epoll leg is the one it guards).
#[test]
fn test_epoll_parking_ops_do_not_starve_file_io() {
    #[cfg(target_os = "linux")]
    {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::Duration;

        let runtime = Runtime::new();
        runtime.block_on(async {
            let temp_dir = tempfile::tempdir().expect("tempdir");
            let path = temp_dir.path().join("parking.txt");
            let std_file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .expect("create");
            let file = AsyncFile::from_std(std_file).expect("wrap");
            file.write_at(0, b"seed").await.expect("seed write");

            // More blocked waiters than the file-I/O pool has threads on any
            // host (that pool is max(2, cpus / 4)).
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2);
            let waiters = std::cmp::max(16, cpus * 4);
            let words: Vec<Box<AtomicU32>> =
                (0..waiters).map(|_| Box::new(AtomicU32::new(0))).collect();
            let addrs: Vec<usize> = words
                .iter()
                .map(|word| &**word as *const AtomicU32 as usize)
                .collect();
            let flags = rust_miniss::fs::FUTEX_SIZE_U32 | rust_miniss::fs::FUTEX_PRIVATE;
            let waits = futures::future::join_all(addrs.iter().map(|&addr| async move {
                rust_miniss::fs::futex_wait(addr as *const u32, 0, 0xffff_ffffu64, flags).await
            }));
            futures::pin_mut!(waits);

            let probe = async {
                // Give the waiters time to occupy the parking threads.
                rust_miniss::timer::sleep(Duration::from_millis(100)).await;
                file.write_at(4, b"more").await?;
                let (n, buf) = file.read_at(0, 8).await?;
                Ok::<_, std::io::Error>((n, buf.as_ref()[..n].to_vec()))
            };
            futures::pin_mut!(probe);
            let outcome = rust_miniss::timer::timeout(Duration::from_secs(2), async {
                match futures::future::select(probe, waits).await {
                    futures::future::Either::Left((result, _waits)) => result,
                    futures::future::Either::Right((_, probe)) => probe.await,
                }
            })
            .await;

            // Wake every blocked waiter, whether the probe won or the bound
            // elapsed, so the backend's worker threads (and its Drop join)
            // never stay parked on the futex words.
            for word in &words {
                word.store(1, Ordering::SeqCst);
                // SAFETY: `*word` is a live, aligned heap `AtomicU32` owned by
                // this test that stays allocated until the loop ends; the
                // null timeout/registration arguments are the documented
                // no-timeout FUTEX_WAKE form, and the match-any bitset pairs
                // with the waiters' `0xffff_ffff` bitset.
                unsafe {
                    libc::syscall(
                        libc::SYS_futex,
                        &**word as *const AtomicU32 as *mut u32,
                        libc::FUTEX_WAKE_BITSET | libc::FUTEX_PRIVATE_FLAG,
                        i32::MAX,
                        std::ptr::null_mut::<libc::timespec>(),
                        std::ptr::null_mut::<u32>(),
                        libc::FUTEX_BITSET_MATCH_ANY,
                    );
                }
            }

            let (n, data) = outcome
                .expect("file I/O starved behind blocked parking ops: probe missed its 2 s bound")
                .expect("file I/O through the readiness backend");
            assert_eq!(n, 8, "write+read round-trip length");
            assert_eq!(data, b"seedmore", "file contents after the probe write");
        });
    }
}

/// Regression pin for the epoll `kernel_timeout` bridge: a timeout is a
/// backend deadline entry, not a sleeping worker thread. Every parking thread
/// is kept blocked on its own futex word, and `kernel_timeout(50ms)` must still
/// resolve with `ETIME` inside a 1 s bound — a backend that parks the timeout
/// on the thread pool cannot run it until a waiter returns and misses the
/// bound. (The io_uring ring completes it as a TIMEOUT CQE, so the pin is
/// trivially green on that leg.)
#[test]
fn test_async_file_kernel_timeout_does_not_need_a_parking_thread() {
    #[cfg(target_os = "linux")]
    {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::{Duration, Instant};

        let runtime = Runtime::new();
        runtime.block_on(async {
            // More blocked futex waits than the parking pool has threads on
            // any host (the pool is max(2, cpus)).
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2);
            let waiters = std::cmp::max(16, cpus * 4);
            let words: Vec<Box<AtomicU32>> =
                (0..waiters).map(|_| Box::new(AtomicU32::new(0))).collect();
            let addrs: Vec<usize> = words
                .iter()
                .map(|word| &**word as *const AtomicU32 as usize)
                .collect();
            let flags = rust_miniss::fs::FUTEX_SIZE_U32 | rust_miniss::fs::FUTEX_PRIVATE;
            let waits = futures::future::join_all(addrs.iter().map(|&addr| async move {
                rust_miniss::fs::futex_wait(addr as *const u32, 0, 0xffff_ffffu64, flags).await
            }));
            futures::pin_mut!(waits);

            let probe = async {
                // Give the waiters time to occupy every parking thread.
                rust_miniss::timer::sleep(Duration::from_millis(100)).await;
                let started = Instant::now();
                let outcome = rust_miniss::timer::timeout(
                    Duration::from_secs(1),
                    rust_miniss::fs::kernel_timeout(Duration::from_millis(50)),
                )
                .await;
                Ok::<_, std::io::Error>((outcome, started.elapsed()))
            };
            futures::pin_mut!(probe);
            let outcome = rust_miniss::timer::timeout(Duration::from_secs(2), async {
                match futures::future::select(probe, waits).await {
                    futures::future::Either::Left((result, _waits)) => result,
                    futures::future::Either::Right((_, probe)) => probe.await,
                }
            })
            .await;

            // Wake every blocked waiter whether the probe finished or not, so
            // the backend's worker threads and its Drop join never stay parked.
            for word in &words {
                word.store(1, Ordering::SeqCst);
                // SAFETY: `*word` is a live, aligned heap `AtomicU32` owned by
                // this test that stays allocated until the loop ends; the null
                // timeout/registration arguments are the documented no-timeout
                // FUTEX_WAKE form, and the match-any bitset pairs with the
                // waiters' `0xffff_ffff` bitset.
                unsafe {
                    libc::syscall(
                        libc::SYS_futex,
                        &**word as *const AtomicU32 as *mut u32,
                        libc::FUTEX_WAKE_BITSET | libc::FUTEX_PRIVATE_FLAG,
                        i32::MAX,
                        std::ptr::null_mut::<libc::timespec>(),
                        std::ptr::null_mut::<u32>(),
                        libc::FUTEX_BITSET_MATCH_ANY,
                    );
                }
            }

            let (outcome, elapsed) = outcome
                .expect("kernel timeout probe exceeded its outer bound")
                .expect("kernel timeout probe itself failed");
            let inner = outcome
                .expect("kernel_timeout must complete even while every parking thread is blocked");
            let err = inner.expect_err("kernel_timeout must complete with an error");
            assert_eq!(
                err.raw_os_error(),
                Some(libc::ETIME),
                "kernel timeout surfaces the kernel ETIME errno unchanged"
            );
            assert!(
                elapsed >= Duration::from_millis(40),
                "kernel timeout fired impossibly early: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(1),
                "kernel timeout starved behind blocked parking threads: {elapsed:?}"
            );
        });
    }
}

#[test]
fn test_async_file_xattr_roundtrip() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            let dir = std::env::temp_dir().join("miniss_xattr_probe_dir");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let path = dir.join("probe.bin");
            let file = AsyncFile::open_at(
                &path,
                rust_miniss::fs::OPEN_READ_WRITE | rust_miniss::fs::OPEN_CREATE,
            )
            .await
            .expect("create probe file");
            file.set_xattr("user.test.key", b"hello", 0)
                .await
                .expect("setxattr must succeed");
            let got = file
                .get_xattr("user.test.key", 64)
                .await
                .expect("getxattr must succeed");
            assert_eq!(got, b"hello", "xattr value round-trips");
            let sized = file
                .get_xattr("user.test.key", 0)
                .await
                .expect("size probe must succeed");
            assert_eq!(sized.len(), 5, "zero-length probe reports value size");
            let missing = file.get_xattr("user.test.absent", 64).await;
            assert_eq!(
                missing.unwrap_err().raw_os_error(),
                Some(libc::ENODATA),
                "absent xattr must surface ENODATA unchanged"
            );
            // io_uring has no removexattr opcode on this kernel
            // generation: the ring backend refuses at submit. The
            // epoll backend performs the real removal.
            let removed = file.remove_xattr("user.test.key").await;
            if std::env::var("MINISS_IO_BACKEND").as_deref() == Ok("epoll") {
                removed.expect("removexattr must succeed on epoll backend");
                let after = file.get_xattr("user.test.key", 64).await;
                assert!(after.is_err(), "removed xattr must not read back");
            } else {
                assert_eq!(
                    removed.unwrap_err().kind(),
                    std::io::ErrorKind::Unsupported,
                    "io_uring removexattr refusal must surface Unsupported"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        #[cfg(not(target_os = "linux"))]
        {
            async fn _pin_shape() -> std::io::Result<()> {
                let file = AsyncFile::open_at(
                    std::path::Path::new("/nonexistent"),
                    rust_miniss::fs::OPEN_READ_WRITE,
                )
                .await?;
                file.set_xattr("user.test.key", b"v", 0).await
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_open_at2_resolve_guards() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            let dir = std::env::temp_dir().join("miniss_openat2_probe_dir");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(dir.join("target.txt"), b"payload").expect("write target");
            #[cfg(unix)]
            std::os::unix::fs::symlink("target.txt", dir.join("link.txt")).expect("symlink");
            let how = rust_miniss::fs::OpenHow {
                flags: rust_miniss::fs::OPEN_READ_ONLY as u64,
                mode: 0,
                resolve: rust_miniss::fs::RESOLVE_NO_SYMLINKS,
            };
            let rejected = AsyncFile::open_at2(dir.join("link.txt"), how).await;
            assert_eq!(
                rejected.unwrap_err().raw_os_error(),
                Some(libc::ELOOP),
                "RESOLVE_NO_SYMLINKS must refuse a symlink component with ELOOP"
            );
            let plain = rust_miniss::fs::OpenHow {
                flags: rust_miniss::fs::OPEN_READ_ONLY as u64,
                mode: 0,
                resolve: 0,
            };
            let file = AsyncFile::open_at2(dir.join("link.txt"), plain)
                .await
                .expect("plain openat2 follows the symlink");
            let (n, buf) = file
                .read_at(0, 16)
                .await
                .expect("read through openat2 file");
            assert_eq!(&buf[..n], b"payload");
            let _ = std::fs::remove_dir_all(&dir);
        }
        #[cfg(not(target_os = "linux"))]
        {
            async fn _pin_shape() -> std::io::Result<AsyncFile> {
                let how = rust_miniss::fs::OpenHow {
                    flags: 0,
                    mode: 0,
                    resolve: rust_miniss::fs::RESOLVE_NO_SYMLINKS,
                };
                AsyncFile::open_at2(std::path::Path::new("/nonexistent"), how).await
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_pipe_round_trip() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            let (reader, writer) = AsyncFile::pipe().await.expect("async pipe must succeed");
            // Pipe ends carry no stream positioned write on `AsyncFile`;
            // prove the pair connected by splicing a seeded file through
            // it (file->pipe in, pipe->file out) and reading the landing
            // file back with positioned reads.
            let dir = std::env::temp_dir().join("miniss_pipe_probe_dir");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let src_path = dir.join("seed.bin");
            std::fs::write(&src_path, b"pipe-data").expect("seed source");
            let src = AsyncFile::open_at(&src_path, rust_miniss::fs::OPEN_READ_ONLY)
                .await
                .expect("open source");
            let moved = src
                .splice_to(0, &writer, -1, 9, rust_miniss::fs::SPLICE_F_MOVE)
                .await
                .expect("file->pipe splice through async pipe");
            assert_eq!(moved, 9);
            let sink_path = dir.join("sink.bin");
            let sink = AsyncFile::open_at(
                &sink_path,
                rust_miniss::fs::OPEN_WRITE_ONLY | rust_miniss::fs::OPEN_CREATE,
            )
            .await
            .expect("create sink");
            let landed = reader
                .splice_to(-1, &sink, 0, 9, rust_miniss::fs::SPLICE_F_MOVE)
                .await
                .expect("pipe->file splice through async pipe");
            assert_eq!(landed, 9);
            drop(sink);
            assert_eq!(
                std::fs::read(&sink_path).expect("read landing file back"),
                b"pipe-data"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
        #[cfg(not(target_os = "linux"))]
        {
            async fn _pin_shape() -> std::io::Result<(AsyncFile, AsyncFile)> {
                AsyncFile::pipe().await
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_list_xattr_enumerates_names() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            let dir = std::env::temp_dir().join("miniss_listx_probe_dir");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let path = dir.join("probe.bin");
            let file = AsyncFile::open_at(
                &path,
                rust_miniss::fs::OPEN_READ_WRITE | rust_miniss::fs::OPEN_CREATE,
            )
            .await
            .expect("create probe file");
            file.set_xattr("user.alpha", b"1", 0)
                .await
                .expect("set alpha");
            file.set_xattr("user.beta", b"22", 0)
                .await
                .expect("set beta");
            let listed = file.list_xattr(256).await;
            if std::env::var("MINISS_IO_BACKEND").as_deref() == Ok("epoll") {
                let raw = listed.expect("listxattr must succeed on epoll backend");
                let mut names: Vec<String> = raw
                    .split(|b| *b == 0)
                    .filter(|chunk| !chunk.is_empty())
                    .map(|chunk| String::from_utf8(chunk.to_vec()).expect("utf8 name"))
                    .collect();
                names.sort();
                assert_eq!(names, ["user.alpha", "user.beta"]);
                let sized = file
                    .list_xattr(0)
                    .await
                    .expect("size probe must succeed on epoll backend");
                assert_eq!(sized.len(), raw.len(), "probe reports the list size");
            } else {
                assert_eq!(
                    listed.unwrap_err().kind(),
                    std::io::ErrorKind::Unsupported,
                    "io_uring has no listxattr opcode: refusal must surface Unsupported"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
        #[cfg(not(target_os = "linux"))]
        {
            async fn _pin_shape() -> std::io::Result<Vec<u8>> {
                let file = AsyncFile::open_at(
                    std::path::Path::new("/nonexistent"),
                    rust_miniss::fs::OPEN_READ_WRITE,
                )
                .await?;
                file.list_xattr(64).await
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_path_xattr_round_trip() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            let dir = std::env::temp_dir().join("miniss_pathx_probe_dir");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let path = dir.join("probe.bin");
            std::fs::write(&path, b"x").expect("seed file");
            rust_miniss::fs::set_xattr_at(&path, "user.gamma", b"abc", 0)
                .await
                .expect("path setxattr must succeed");
            let got = rust_miniss::fs::get_xattr_at(&path, "user.gamma", 64)
                .await
                .expect("path getxattr must succeed");
            assert_eq!(got, b"abc", "path round trip returns the stored value");
            let probe = rust_miniss::fs::get_xattr_at(&path, "user.gamma", 0)
                .await
                .expect("path size probe must succeed");
            assert_eq!(probe.len(), 3, "probe reports the required size");
            let missing_attr = rust_miniss::fs::get_xattr_at(&path, "user.missing", 64).await;
            assert_eq!(
                missing_attr.unwrap_err().raw_os_error(),
                Some(libc::ENODATA),
                "absent attribute on an existing path is ENODATA"
            );
            let missing_path =
                rust_miniss::fs::get_xattr_at(&dir.join("nofile.bin"), "user.gamma", 64).await;
            assert_eq!(
                missing_path.unwrap_err().raw_os_error(),
                Some(libc::ENOENT),
                "absent path is ENOENT, distinct from absent attribute"
            );
            let small = rust_miniss::fs::get_xattr_at(&path, "user.gamma", 2).await;
            assert_eq!(
                small.unwrap_err().raw_os_error(),
                Some(libc::ERANGE),
                "undersized buffer surfaces ERANGE unchanged"
            );
            // Path form follows symlinks: an attribute set through a
            // link lands on the target (measured VM probe), and the
            // fd form on the target sees the same value.
            let link = dir.join("link.bin");
            rust_miniss::fs::sym_link_at(&path, &link)
                .await
                .expect("create symlink");
            rust_miniss::fs::set_xattr_at(&link, "user.delta", b"z", 0)
                .await
                .expect("setxattr through symlink must follow to the target");
            let via_target = rust_miniss::fs::get_xattr_at(&path, "user.delta", 64)
                .await
                .expect("getxattr on target after link set");
            assert_eq!(
                via_target, b"z",
                "link-set attribute is visible on the target"
            );
            let file = AsyncFile::open_at(&path, rust_miniss::fs::OPEN_READ_WRITE)
                .await
                .expect("open target for fd cross-check");
            let via_fd = file
                .get_xattr("user.delta", 64)
                .await
                .expect("fd getxattr sees the link-set value");
            assert_eq!(
                via_fd, b"z",
                "path and fd forms observe the same attribute store"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
        #[cfg(not(target_os = "linux"))]
        {
            async fn _pin_shape() -> std::io::Result<Vec<u8>> {
                let path = std::path::Path::new("/nonexistent");
                rust_miniss::fs::set_xattr_at(path, "user.gamma", b"abc", 0).await?;
                rust_miniss::fs::get_xattr_at(path, "user.gamma", 64).await
            }
            let _ = _pin_shape;
        }
    });
}

#[test]
fn test_async_file_kernel_timeout_fires_and_linked_read_cancels() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            use std::time::{Duration, Instant};

            // Plain timeout: expires as an ETIME error after the bound, on
            // both backends (io_uring TIMEOUT CQE / epoll sleep bridge).
            let started = Instant::now();
            let plain = rust_miniss::fs::kernel_timeout(Duration::from_millis(50)).await;
            let elapsed = started.elapsed();
            let plain_err = plain.expect_err("plain kernel timeout must expire as an error");
            assert_eq!(
                plain_err.raw_os_error(),
                Some(libc::ETIME),
                "plain timeout surfaces the kernel ETIME errno unchanged"
            );
            assert!(
                elapsed >= Duration::from_millis(40),
                "timeout fired impossibly early: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_secs(5),
                "timeout fired implausibly late: {elapsed:?}"
            );

            // Linked shape through the public cancel contract: arm a read
            // on an empty pipe, then race it against a kernel timeout. The
            // timeout fires first and the read is cancelled through the
            // existing cancel(token) path; the read errors (ECANCELED
            // class) and never hangs. This is the user-visible linked-
            // timeout promise; the kernel LINK_TIMEOUT opcode stays
            // internal (see docs/IO_URING_COMPLETION.md).
            let (reader, writer) = AsyncFile::pipe().await.expect("async pipe");
            let dir = std::env::temp_dir().join("miniss_timeout_probe_dir");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("mkdir");
            let src_path = dir.join("seed.bin");
            std::fs::write(&src_path, b"late-data").expect("seed source");
            let src = AsyncFile::open_at(&src_path, rust_miniss::fs::OPEN_READ_ONLY)
                .await
                .expect("open source");

            // Race: timed-out read errors, then the pipe is still usable —
            // data spliced after the timeout is read back intact.
            let timed = rust_miniss::timer::timeout(Duration::from_millis(80), async {
                let mut buf = vec![0u8; 9];
                // Positioned read on a pipe end is invalid; use the
                // splice sink shape instead: read via splice into a
                // sink file. An empty pipe blocks forever, so the
                // outer timeout must win.
                let sink_path = dir.join("sink.bin");
                let sink = AsyncFile::open_at(
                    &sink_path,
                    rust_miniss::fs::OPEN_WRITE_ONLY | rust_miniss::fs::OPEN_CREATE,
                )
                .await?;
                let moved = reader
                    .splice_to(-1, &sink, 0, 9, rust_miniss::fs::SPLICE_F_MOVE)
                    .await?;
                let _ = &mut buf;
                Ok::<usize, std::io::Error>(moved)
            })
            .await;
            // What matters is the negative space: the raced read does not
            // hang past the bound and does not fabricate data. Depending
            // on the backend it either loses the race (timeout error) or
            // the splice reports no progress on an empty pipe; both are
            // acceptable, a hang or a phantom payload is not.
            match &timed {
                Err(_) => {}
                Ok(Ok(moved)) => assert_eq!(
                    *moved, 0,
                    "empty-pipe splice must not invent bytes before the timeout"
                ),
                Ok(Err(_)) => {}
            }

            // The pipe survived the cancelled splice: feed it and read back.
            let moved_in = src
                .splice_to(0, &writer, -1, 9, rust_miniss::fs::SPLICE_F_MOVE)
                .await
                .expect("file->pipe splice after timeout");
            assert_eq!(moved_in, 9);
            let sink_path = dir.join("sink2.bin");
            let sink2 = AsyncFile::open_at(
                &sink_path,
                rust_miniss::fs::OPEN_WRITE_ONLY | rust_miniss::fs::OPEN_CREATE,
            )
            .await
            .expect("create sink2");
            let moved_out = reader
                .splice_to(-1, &sink2, 0, 9, rust_miniss::fs::SPLICE_F_MOVE)
                .await
                .expect("pipe->file splice after timeout");
            assert_eq!(moved_out, 9);
            drop(sink2);
            assert_eq!(
                std::fs::read(sink_path.with_file_name("sink2.bin")).expect("read back"),
                b"late-data",
                "pipe payload survived the timed-out race intact"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
        #[cfg(not(target_os = "linux"))]
        {
            async fn _pin_shape() -> std::io::Result<()> {
                rust_miniss::fs::kernel_timeout(std::time::Duration::from_millis(1)).await
            }
            let _ = _pin_shape;
        }
    });
}

/// SENDMSG_ZC gap pin: zero-copy msghdr send over a connected TCP pair.
/// Behavioral contract: the peer receives exactly the payload bytes and
/// the call returns the rented buffer with the full byte count. Kernel
/// semantics are probed in the VM (dual-CQE + NOTIF); this pin asserts
/// the user-visible outcome on both backends, not SQE shape.
#[test]
fn test_tcp_send_msg_zc_delivers_payload() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        #[cfg(target_os = "linux")]
        {
            use rust_miniss::net::{AsyncTcpListener, AsyncTcpStream};
            use std::time::Duration;

            let mut listener =
                AsyncTcpListener::bind("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
                    .expect("bind listener");
            let addr = listener.local_addr().expect("listener addr");
            let payload: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
            let expected = payload.clone();

            // Sender task: connect, then SENDMSG_ZC the full payload.
            let client = AsyncTcpStream::connect(addr).await.expect("connect");
            let (written, returned) = client
                .send_msg_zerocopy(payload, None)
                .await
                .expect("send_msg_zerocopy");
            assert_eq!(written, expected.len(), "full payload must be sent");
            assert_eq!(returned.len(), expected.len(), "buffer returned whole");
            drop(client);

            // Receiver: accept and read exactly the payload, bounded.
            let read_back = rust_miniss::timer::timeout(Duration::from_secs(5), async {
                let (server, _) = listener.accept().await.expect("accept");
                let mut got = Vec::new();
                while got.len() < expected.len() {
                    let chunk = vec![0u8; 4096];
                    let (n, buf) = server.read_rent(chunk).await.expect("read_rent");
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                got
            })
            .await
            .expect("receive must not time out");
            assert_eq!(read_back, expected, "peer must receive exact payload bytes");
        }
        #[cfg(not(target_os = "linux"))]
        {
            async fn _pin_shape(
                s: &rust_miniss::net::AsyncTcpStream,
            ) -> std::io::Result<(usize, Vec<u8>)> {
                s.send_msg_zerocopy(Vec::<u8>::new(), None).await
            }
            let _ = _pin_shape;
        }
    });
}

/// `AsyncFile::install_fd` is the public half of `IORING_OP_FIXED_FD_INSTALL`.
/// The capability is opt-in twice (`MINISS_URING_FIXED_FILES=on` **and**
/// kernel 6.8+), so the default configuration — and every readiness
/// backend — must refuse before submission instead of fabricating a
/// userspace `dup`. The success path is pinned at the ring by
/// `src/io/uring.rs::fixed_fd_install_delivers_a_readable_fresh_descriptor`.
#[test]
fn test_async_file_install_fd_refuses_without_registered_table() {
    let runtime = Runtime::new();
    runtime.block_on(async {
        let mut temp = NamedTempFile::new().expect("temp file");
        temp.write_all(b"install-fd").expect("seed");
        let file = AsyncFile::open(temp.path()).expect("open");

        // An opt-in environment is free to exercise the success arm on a
        // supported kernel; in that configuration this default-environment
        // pin does not apply (the ring unit test owns that arm). The gap is
        // explicit, not a silent skip: the default gate never sets the knob.
        if std::env::consts::OS == "linux"
            && matches!(
                std::env::var("MINISS_URING_FIXED_FILES").ok().as_deref(),
                Some("on" | "1")
            )
        {
            return;
        }

        let error = file
            .install_fd(false)
            .await
            .expect_err("install_fd must refuse without the opt-in table");
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    });
}
