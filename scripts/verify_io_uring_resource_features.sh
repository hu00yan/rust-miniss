#!/usr/bin/env sh
# Linux verification for the opt-in io_uring resource-registration features:
# fixed files (IORING_REGISTER_FILES + IOSQE_FIXED_FILE) and fixed buffers
# (IORING_REGISTER_BUFFERS + READ_FIXED/WRITE_FIXED).
#
# This cannot run on macOS: the whole backend (and every test below) is cfg'd
# out there. The pure FixedFileTable / FixedBufferPool tables and the tri-state
# resolver are covered on every target by `cargo test --lib fixed_file`,
# `cargo test --lib fixed_buf` and `cargo test --lib uring_features`.
#
# What this proves on a kernel >= 6.12:
#   1. the features are opt-in: a default ring registers nothing, and every
#      auto default is recorded;
#   2. an explicit FIXED_BUFFERS=on request registers the pool and completes a
#      WRITE_FIXED/READ_FIXED file round trip
#      (fixed_buffer_write_and_read_round_trip_through_the_registered_pool);
#   3. a persistent DescriptorLease is installed into the registered-file table
#      and read through IOSQE_FIXED_FILE
#      (fixed_file_read_uses_the_registered_table);
#   4. Op::Close retires its registration slot instead of leaving a stale entry
#      (closing_a_registered_descriptor_retires_its_table_slot);
#   5. the single-shot path is unchanged when the resource features are off
#      (single_shot_read_rent_path_is_unchanged_without_flags).
set -eu

if [ "$(uname -s)" != "Linux" ]; then
    echo "verify_io_uring_resource_features requires Linux kernel 6.12+ with io_uring" >&2
    exit 1
fi

kernel=$(uname -r)
major=$(printf '%s\n' "$kernel" | cut -d. -f1)
minor=$(printf '%s\n' "$kernel" | cut -d. -f2)
case "$major:$minor" in
    *[!0-9:]*|:|*:)
        echo "SKIP: cannot parse Linux kernel version: $kernel"
        exit 0
        ;;
esac
if [ "$major" -lt 6 ] || { [ "$major" -eq 6 ] && [ "$minor" -lt 12 ]; }; then
    echo "SKIP: Linux $kernel selects the mio/epoll compatibility backend; io_uring requires 6.12+"
    exit 0
fi
if [ "${MINISS_IO_BACKEND:-}" = "epoll" ]; then
    echo "SKIP: MINISS_IO_BACKEND=epoll selects the compatibility backend"
    exit 0
fi

run_exact() {
    ./scripts/run_exact_test.sh cargo test "$@"
}

echo "== pure tables and resolver (every target) =="
cargo test --lib fixed_file
cargo test --lib fixed_buf
cargo test --lib uring_features
cargo test --test uring_feature_knobs

echo "== backend construction keeps the opt-in features off by default =="
run_exact --lib io::uring::tests::default_construction_resolves_the_documented_defaults -- --exact

echo "== fixed buffers: WRITE_FIXED + READ_FIXED file round trip =="
run_exact --lib io::uring::fixed_resource_tests::fixed_buffer_write_and_read_round_trip_through_the_registered_pool -- --exact

echo "== fixed files: registered table + IOSQE_FIXED_FILE read =="
run_exact --lib io::uring::fixed_resource_tests::fixed_file_read_uses_the_registered_table -- --exact

echo "== fixed files: Op::Close retires the table slot =="
run_exact --lib io::uring::fixed_resource_tests::closing_a_registered_descriptor_retires_its_table_slot -- --exact

echo "== the single-shot path is unchanged without the resource features =="
run_exact --lib io::uring::multishot_recv_tests::single_shot_read_rent_path_is_unchanged_without_flags -- --exact

echo "PASS: io_uring resource-registration features verified on Linux $kernel"
