#!/usr/bin/env bash
# run_freeze.sh — 5s shard-freeze chaos probe (tests/chaos_shard_freeze.rs)
# inside the OrbStack VM.
# Responsibility: precondition checks + VM cargo dispatch for the freeze
# probe. Probe semantics (delivery / bounded shutdown / ledger zeroing) live
# in the test file and scripts/chaos/README.md.

set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=../lib/vm.sh
source "$SCRIPT_DIR/../lib/vm.sh"

require_orb
require_vm

FREEZE_TEST="tests/chaos_shard_freeze.rs"
REPO_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || { cd "$SCRIPT_DIR/../.." && pwd; })
if [[ ! -f "$REPO_ROOT/$FREEZE_TEST" ]]; then
    echo "ERROR: freeze probe not found: $REPO_ROOT/$FREEZE_TEST" >&2
    exit 2
fi

vm_run "cd $(vm_quote "$(vm_root)") && MINISS_IO_BACKEND=io_uring MINISS_CHAOS_FREEZE=1 CARGO_TARGET_DIR=\$HOME/lt-target cargo test --test chaos_shard_freeze -- --test-threads=1"
