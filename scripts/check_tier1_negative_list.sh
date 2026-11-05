#!/usr/bin/env bash
# Gate check: Tier 1 Negative List (AGENTS.md contract)
#
# Hard rule in AGENTS.md:
# "Tier 1 的任何测试不得使用 socket、fd、thread、sleep 或 wall clock；
# protocol-sim 型测试一律不得进入本层。"
#
# Exit codes:
#   0 = clean (no negative list violations in Tier 1 unit tests)
#   1 = negative list violation found

set -euo pipefail

cd "$(git rev-parse --show-toplevel 2>/dev/null || echo .)"

python3 - <<'EOF'
import os
import re
import sys
import subprocess

def check_registered_lib_tests():
    """Verify that cargo test --lib -- --list does not contain migrated or forbidden tests."""
    try:
        proc = subprocess.run(
            ["cargo", "test", "--lib", "--", "--list"],
            capture_output=True,
            text=True,
            check=True
        )
    except subprocess.CalledProcessError as e:
        print(f"ERROR: Failed to run cargo test --lib -- --list: {e}", file=sys.stderr)
        return False

    banned_test_patterns = [
        r"^tls::tests::",
        r"^quic::tests::",
        r"^multicore::tests::test_runtime_creation$",
        r"^multicore::tests::test_task_execution$",
        r"^multicore::tests::test_shutdown$",
        r"^multicore::tests::shutdown_with_timeout_waits_for_worker_exit_ack$",
        r"^multicore::tests::steady_state_thread_inventory_is_exactly_the_workers$",
        r"^multicore::tests::termination_snapshot_is_zero_after_join$",
        r"^multicore::tests::cross_core_",
        r"^multicore::tests::parked_shards_",
        r"^multicore::tests::metrics_slot_publication_survives_a_concurrent_reader$",
        r"^multicore::tests::loop_boundary_publication_is_rate_limited_final_publication_is_not$",
        r"^task::tests::test_task_builder_spawn_multi_core$",
        r"^waker::tests::escaped_waker_wakes_from_other_thread_and_late_wake_is_harmless$",
        r"^executor::tests::escaped_wake_race_with_task_retirement_cannot_revive_reused_slot$",
        r"^net::fault::tests::fault_tcp_stream_hyper_read_intercepts_reset_fault$",
        r"^io::uring::tests::net_",
        r"^io::uring::tests::.*accept",
    ]

    violations = []
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line.endswith(": test"):
            continue
        test_name = line[:-6].strip()
        for pat in banned_test_patterns:
            if re.search(pat, test_name):
                violations.append(f"Forbidden test in cargo test --lib: {test_name} (matches pattern {pat})")

    if violations:
        print("RED: Tier 1 negative list violation in registered lib tests:", file=sys.stderr)
        for v in violations:
            print(f"  - {v}", file=sys.stderr)
        return False
    return True

def extract_fn_body(content, open_brace_idx):
    """Extract the exact body of a function using brace counting."""
    if open_brace_idx == -1:
        return ""
    depth = 1
    idx = open_brace_idx + 1
    in_string = False
    in_char = False
    escape = False
    in_line_comment = False
    in_block_comment = 0
    length = len(content)

    while idx < length and depth > 0:
        c = content[idx]
        if escape:
            escape = False
            idx += 1
            continue

        if in_line_comment:
            if c == "\n":
                in_line_comment = False
        elif in_block_comment > 0:
            if c == "*" and idx + 1 < length and content[idx + 1] == "/":
                in_block_comment -= 1
                idx += 1
            elif c == "/" and idx + 1 < length and content[idx + 1] == "*":
                in_block_comment += 1
                idx += 1
        elif in_string:
            if c == "\\":
                escape = True
            elif c == '"':
                in_string = False
        elif in_char:
            if c == "\\":
                escape = True
            elif c == "'":
                in_char = False
        else:
            if c == "/" and idx + 1 < length and content[idx + 1] == "/":
                in_line_comment = True
                idx += 1
            elif c == "/" and idx + 1 < length and content[idx + 1] == "*":
                in_block_comment += 1
                idx += 1
            elif c == '"':
                in_string = True
            elif c == "'":
                in_char = True
            elif c == "{":
                depth += 1
            elif c == "}":
                depth -= 1
        idx += 1

    return content[open_brace_idx:idx]

def check_src_unit_tests():
    """Scan unit tests in src/ for socket, thread, and sleep operations."""
    banned_code_patterns = [
        (r"\bMultiCoreRuntime::new\b", "MultiCoreRuntime::new (multi-worker OS threads)"),
        (r"\binit_runtime\b", "init_runtime (process-global multi-worker runtime)"),
        (r"\bthread::spawn\b", "thread::spawn (OS thread creation)"),
        (r"\bthread::sleep\b", "thread::sleep (wall-clock sleep)"),
        (r"\bTcpListener::bind\b", "TcpListener::bind (network socket)"),
        (r"\bUdpSocket::bind\b", "UdpSocket::bind (network socket)"),
        (r"\bAsyncTcpListener::bind\b", "AsyncTcpListener::bind (network socket)"),
        (r"\bAsyncUdpSocket::bind\b", "AsyncUdpSocket::bind (network socket)"),
    ]

    is_linux = sys.platform.startswith("linux")

    violations = []
    for root, _, files in os.walk("src"):
        for f in files:
            if not f.endswith(".rs"):
                continue

            path = os.path.join(root, f)
            with open(path, "r", encoding="utf-8") as fh:
                content = fh.read()

            # Note on io/uring.rs:
            # src/io/uring.rs is the Linux io_uring backend implementation (gated under cfg(target_os = "linux")).
            # On macOS / BSD, uring.rs is not compiled into the library.
            # On Linux, real io_uring obligations (delayed connect, multishot accept, socket lifecycle)
            # belong to Tier 3 (`just linux-safety`) and Tier 2 (`runtime_regressions`).
            # For uring.rs, thread/runtime/sleep is always banned; socket checks apply when on Linux.
            if f == "uring.rs":
                active_patterns = [
                    (r"\bMultiCoreRuntime::new\b", "MultiCoreRuntime::new (multi-worker OS threads)"),
                    (r"\binit_runtime\b", "init_runtime (process-global multi-worker runtime)"),
                    (r"\bthread::spawn\b", "thread::spawn (OS thread creation)"),
                    (r"\bthread::sleep\b", "thread::sleep (wall-clock sleep)"),
                ]
                if is_linux:
                    active_patterns.extend([
                        (r"\bTcpListener::bind\b", "TcpListener::bind (network socket)"),
                        (r"\bUdpSocket::bind\b", "UdpSocket::bind (network socket)"),
                        (r"\bAsyncTcpListener::bind\b", "AsyncTcpListener::bind (network socket)"),
                        (r"\bAsyncUdpSocket::bind\b", "AsyncUdpSocket::bind (network socket)"),
                    ])
            else:
                active_patterns = banned_code_patterns

            test_matches = list(re.finditer(
                r"#\[test\](?:\s*#\[[^\]]+\])*\s*(?:async\s+)?fn\s+([a-zA-Z0-9_]+)",
                content
            ))

            for match in test_matches:
                test_name = match.group(1)
                start_pos = match.start()
                open_brace_idx = content.find("{", match.end())
                test_body = extract_fn_body(content, open_brace_idx)

                pre_start = max(0, start_pos - 200)
                pre_text = content[pre_start:start_pos]
                if "#[cfg(loom)]" in pre_text or "loom::" in test_body:
                    continue

                for pat, desc in active_patterns:
                    if re.search(pat, test_body):
                        violations.append(f"{path}:{test_name} violates Tier 1 negative list: contains {desc}")

    if violations:
        print("RED: Tier 1 negative list violation in src/ unit tests:", file=sys.stderr)
        for v in violations:
            print(f"  - {v}", file=sys.stderr)
        return False
    return True

ok_lib = check_registered_lib_tests()
ok_src = check_src_unit_tests()

if not (ok_lib and ok_src):
    sys.exit(1)

print("GREEN: Tier 1 negative list check passed (zero socket/thread/sleep operations in cargo test --lib).")
EOF
