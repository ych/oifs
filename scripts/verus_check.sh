#!/usr/bin/env bash
# ==============================================================================
# OIFS Verus Unbounded Formal Verification Check
# ==============================================================================
# Verifies all `#![no_std]` production crates directly linked by `oifs`:
#   1. `crates/oifs-verified-bitmap/src/lib.rs` (linked into `src/bitmap.rs::BitmapRef`)
#   2. `crates/oifs-verified-sst/src/lib.rs` (linked into `src/kv/sst.rs`)
#   3. `crates/oifs-verified-journal/src/lib.rs` (linked into `src/journal.rs`)
#   4. `crates/oifs-verified-extents/src/lib.rs` (linked into `src/shared_volume.rs`)
#   5. `crates/oifs-verified-lock/src/lib.rs` (linked into `src/shared_lock.rs`)
#
# All crates must contain zero `assume()`, `admit()`, or `external_body` escape
# hatches. Run unit tests via:
#   cargo test -p oifs-verified-bitmap -p oifs-verified-sst -p oifs-verified-journal -p oifs-verified-extents -p oifs-verified-lock
#
# Usage:
#   ./scripts/verus_check.sh
#   VERUS_BIN=/path/to/verus ./scripts/verus_check.sh
# ==============================================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
BITMAP_RS="${REPO_ROOT}/crates/oifs-verified-bitmap/src/lib.rs"
SST_RS="${REPO_ROOT}/crates/oifs-verified-sst/src/lib.rs"
JOURNAL_RS="${REPO_ROOT}/crates/oifs-verified-journal/src/lib.rs"
EXTENTS_RS="${REPO_ROOT}/crates/oifs-verified-extents/src/lib.rs"
LOCK_RS="${REPO_ROOT}/crates/oifs-verified-lock/src/lib.rs"

resolve_verus() {
    if [[ -n "${VERUS_BIN:-}" && -x "${VERUS_BIN}" ]]; then
        echo "${VERUS_BIN}"
        return 0
    fi
    if command -v verus >/dev/null 2>&1; then
        command -v verus
        return 0
    fi
    for cand in "${HOME}"/.local/opt/verus/verus-*/verus; do
        if [[ -x "${cand}" ]]; then
            echo "${cand}"
            return 0
        fi
    done
    return 1
}

VERUS="$(resolve_verus || true)"
if [[ -z "${VERUS}" ]]; then
    echo "error: verus binary not found (set VERUS_BIN or install under ~/.local/opt/verus)" >&2
    exit 1
fi

echo "==> Verus binary: ${VERUS}"
echo "==> [1/6] Checking zero assume / admit / external_body in code"
for target in "${BITMAP_RS}" "${SST_RS}" "${JOURNAL_RS}" "${EXTENTS_RS}" "${LOCK_RS}"; do
    # Strip line comments (`//...`) before checking so doc comments are not flagged.
    CODE_ONLY="$(sed -E 's://.*$::' "${target}")"
    if echo "${CODE_ONLY}" | grep -Eq '\b(assume|admit)\s*\(|external_body'; then
        echo "error: forbidden soundness escape hatch found in ${target}" >&2
        exit 1
    fi
    echo "    ok   ${target#"${REPO_ROOT}/"}"
done

echo "==> [2/6] Verifying crates/oifs-verified-bitmap/src/lib.rs (no_std crate)"
"${VERUS}" --crate-type=lib --time "${BITMAP_RS}"

echo "==> [3/6] Verifying crates/oifs-verified-sst/src/lib.rs (no_std crate)"
"${VERUS}" --crate-type=lib --time "${SST_RS}"

echo "==> [4/6] Verifying crates/oifs-verified-journal/src/lib.rs (no_std crate)"
"${VERUS}" --crate-type=lib --time "${JOURNAL_RS}"

echo "==> [5/6] Verifying crates/oifs-verified-extents/src/lib.rs (no_std crate)"
"${VERUS}" --crate-type=lib --time "${EXTENTS_RS}"

echo "==> [6/6] Verifying crates/oifs-verified-lock/src/lib.rs (no_std crate)"
"${VERUS}" --crate-type=lib --time "${LOCK_RS}"

echo "==> Verus check passed."
