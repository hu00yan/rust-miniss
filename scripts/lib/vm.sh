#!/usr/bin/env bash
# vm.sh — shared OrbStack VM helpers for repo tooling (host side).
# Responsibility: VM reachability checks, mac→VM path mapping, and command /
# cargo-test dispatch into the VM. Single owner of the /mnt/mac path logic;
# never duplicated in individual tool scripts.

# Source it with:  source "$(dirname "${BASH_SOURCE[0]}")/../lib/vm.sh"

VM_NAME="${MINISS_VM_NAME:-ubuntu}"
VM_MAC_ROOT_PREFIX="/mnt/mac"

# Fail with an actionable error if the orb CLI is missing on the host.
require_orb() {
    command -v orb >/dev/null 2>&1 || {
        echo "ERROR: 'orb' CLI not found on host." >&2
        echo "  Install OrbStack (https://orbstack.dev) or add orb to PATH." >&2
        return 2
    }
}

# Print the in-VM path for a macOS path (repo mount prefix).
vm_path() {
    printf '%s%s\n' "$VM_MAC_ROOT_PREFIX" "$1"
}

# Print the in-VM path of this repository (git toplevel, cwd fallback).
vm_root() {
    local root
    root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
    vm_path "$root"
}

# Best-effort VM reachability probe (no output).
vm_reachable() {
    orb run -m "$VM_NAME" true >/dev/null 2>&1
}

# Fail with an actionable error if the VM is not running/reachable.
require_vm() {
    vm_reachable || {
        echo "ERROR: OrbStack VM '$VM_NAME' is not reachable." >&2
        echo "  Start it with: orb start $VM_NAME   (inspect with: orb list)" >&2
        return 2
    }
}

# Run a command string inside the VM (login shell, like `orb run bash -lc`).
# Extra args are joined with spaces; quote embedded values with vm_quote.
vm_run() {
    orb run -m "$VM_NAME" bash -lc "$*"
}

# Shell-quote a value for safe embedding in a vm_run command string.
vm_quote() {
    printf '%q' "$1"
}

# Run cargo test inside the VM at the mounted repo root with the long-lived
# target dir (CARGO_TARGET_DIR=$HOME/lt-target). Args are joined into the
# cargo argument string, e.g. vm_cargo_test "--test foo -- --test-threads=1".
vm_cargo_test() {
    local vmroot
    vmroot=$(vm_root)
    vm_run "cd $(vm_quote "$vmroot") && export CARGO_TARGET_DIR=\$HOME/lt-target && cargo test $*"
}

# Fail with an actionable error if a command is missing inside the VM.
# Usage: vm_require_cmd <command> <apt-package>
vm_require_cmd() {
    local cmd=$1 package=$2
    vm_run "command -v $(vm_quote "$cmd") >/dev/null" || {
        echo "ERROR: '$cmd' is not installed in VM '$VM_NAME'." >&2
        echo "  Install inside the VM: sudo apt-get install -y $package" >&2
        return 2
    }
}

# Fail with an actionable error if passwordless sudo is unavailable in the VM
# (needed by every leg that touches kernel state: bpftrace, tc).
vm_require_sudo() {
    vm_run "sudo -n true" || {
        echo "ERROR: passwordless sudo is not available in VM '$VM_NAME'." >&2
        echo "  This tool runs privileged kernel-side commands (bpftrace/tc)." >&2
        return 2
    }
}
