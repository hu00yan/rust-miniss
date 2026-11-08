#!/usr/bin/env bash
# netem.sh — run the QUIC lifecycle/shutdown property suites under real netem
# network damage (delay/loss on lo) inside the OrbStack VM.
# Responsibility: netem lifecycle with guaranteed qdisc cleanup (trap) +
# VM cargo dispatch. Test/oracle semantics live in the test files and
# scripts/chaos/README.md (chaos asserts completion + ledger zeroing, never
# a fixed time bound).

set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=../lib/vm.sh
source "$SCRIPT_DIR/../lib/vm.sh"

# ─── Arguments ──────────────────────────────────────────────────

USAGE="usage: netem.sh <delay> <loss> [cargo test filters...]
example: netem.sh 10ms 1%          # default QUIC property suites
example: netem.sh 1ms 0% shutdown  # restrict to tests matching 'shutdown'"

DELAY="${1:-}"
LOSS="${2:-}"
if [[ -z "$DELAY" || -z "$LOSS" ]]; then
    echo "$USAGE" >&2
    exit 2
fi

# delay/loss are embedded into a remote command string — accept only plain
# netem numeric+unit forms so nothing else can be smuggled in.
if ! [[ "$DELAY" =~ ^[0-9]+([.][0-9]+)?(us|ms|s|m|%)?$ ]]; then
    echo "ERROR: delay must look like 10ms / 500us / 1s / 0.5ms, got: '$DELAY'" >&2
    exit 2
fi
if ! [[ "$LOSS" =~ ^[0-9]+([.][0-9]+)?(us|ms|s|m|%)?$ ]]; then
    echo "ERROR: loss must look like 1% / 0% / 0.1%, got: '$LOSS'" >&2
    exit 2
fi

shift 2
# Optional libtest name filters, shell-quoted for the remote command.
FILTERS_QUOTED=""
for filter in "$@"; do
    FILTERS_QUOTED+=" $(vm_quote "$filter")"
done

TEST_SUITES="--test quic_shutdown_props --test quic_lifecycle_props"

# ─── Preconditions (each with an actionable error) ──────────────

require_orb
require_vm
vm_require_cmd tc iproute2
vm_require_sudo

# ─── Guaranteed cleanup: the qdisc is kernel state in the VM ────
# It must be removed even when the tests fail or the host script is
# interrupted (Ctrl-C). Cleanup runs from the host trap because the VM-side
# session dies with it.

netem_cleanup() {
    vm_run "sudo tc qdisc del dev lo root" >/dev/null 2>&1 || true
}
trap netem_cleanup EXIT
trap 'netem_cleanup; trap - EXIT; exit 130' INT
trap 'netem_cleanup; trap - EXIT; exit 143' TERM

# ─── Run: install qdisc → cargo test (single-threaded) → cleanup ────

echo "=== chaos-netem: lo netem delay=$DELAY loss=$LOSS in VM '$VM_NAME' ==="
if ! vm_run "sudo tc qdisc add dev lo root netem delay $(vm_quote "$DELAY") loss $(vm_quote "$LOSS")"; then
    echo "ERROR: failed to install netem qdisc on lo in VM '$VM_NAME'." >&2
    echo "  Common cause: a qdisc is already present. Remove it with:" >&2
    echo "    orb run -m $VM_NAME bash -lc 'sudo tc qdisc del dev lo root'" >&2
    exit 2
fi
echo "=== netem active; running QUIC property suites (--test-threads=1) ==="

rc=0
vm_cargo_test "$TEST_SUITES --${FILTERS_QUOTED} --test-threads=1" || rc=$?

if [ "$rc" -eq 0 ]; then
    echo "=== chaos-netem GREEN (suites passed under netem damage) ==="
else
    echo "=== chaos-netem RED: cargo test exited $rc under netem damage ===" >&2
fi
exit "$rc"
