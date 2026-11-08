#!/usr/bin/env bash
# run.sh — eBPF observation entry point (host side).
# Responsibility: self-check the OrbStack VM tracing environment, then run a
# bpftrace script inside the VM for a bounded duration. Probe logic lives in
# scripts/ebpf/*.bt; usage contract is documented in scripts/ebpf/README.md.

set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=../lib/vm.sh
source "$SCRIPT_DIR/../lib/vm.sh"

BT_ARG="${1:-}"
DURATION="${2:-15}"

REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || { cd "$SCRIPT_DIR/../.." && pwd; })

# ─── Preconditions (each with an actionable error) ──────────────

require_orb
require_vm
vm_require_cmd bpftrace bpftrace
vm_require_sudo

# ─── Self-check mode (no script given): what can we observe? ────

if [[ -z "$BT_ARG" ]]; then
    echo "=== eBPF self-check: VM '$VM_NAME' ==="
    vm_run "bpftrace --version"
    echo "--- io_uring tracepoints available in the VM kernel ---"
    vm_run "sudo bpftrace -l 'tracepoint:io_uring:*'"
    echo "=== self-check OK (pass a .bt script to observe, e.g. io_uring_enter.bt) ==="
    exit 0
fi

# ─── Script mode: resolve the .bt file on the host for a better error ───

if [[ "$BT_ARG" = /* ]]; then
    BT_HOST=$BT_ARG
elif [[ "$BT_ARG" == */* ]]; then
    BT_HOST="$REPO_ROOT/$BT_ARG"
else
    # Bare name (the documented `just obs-ebpf <name>.bt` form).
    BT_HOST="$SCRIPT_DIR/$BT_ARG"
fi
if [[ ! -f "$BT_HOST" ]]; then
    echo "ERROR: bpftrace script not found: $BT_HOST" >&2
    echo "  Available scripts: $(ls "$SCRIPT_DIR"/*.bt 2>/dev/null | xargs -n1 basename | tr '\n' ' ')" >&2
    echo "  Pass a bare name (io_uring_enter.bt), a repo-relative path, or an absolute path." >&2
    exit 2
fi
BT_VM=$(vm_path "$BT_HOST")

if ! [[ "$DURATION" =~ ^[0-9]+([.][0-9]+)?$ ]]; then
    echo "ERROR: duration must be a positive number of seconds, got: '$DURATION'" >&2
    exit 2
fi

# ─── Run in the VM (bpftrace runs until the duration ends or Ctrl-C) ────
# `timeout` reports 124 when the observation window completes — that is a
# successful run, not a failure.

status=0
vm_run "cd $(vm_quote "$(vm_root)") && timeout $DURATION sudo bpftrace $(vm_quote "$BT_VM")" || status=$?
if [ "$status" -eq 124 ]; then
    echo "=== observation finished (duration ${DURATION}s reached) ==="
    exit 0
fi
exit "$status"
