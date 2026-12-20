#!/usr/bin/env bash
# ==============================================================================
# OIFS Verus Unbounded Formal Verification Check
# ==============================================================================
# Verifies:
#   1. `crates/oifs-verified-bitmap/src/lib.rs` (no_std sub-crate linked directly
#      into `src/bitmap.rs::BitmapRef` for arbitrary bitmap lengths <= usize::MAX / 8)
#   2. `docs/formal_verification/verus/sst_v2_search.rs` (unbounded OIFSSST2
#      prefix-restart binary search, prefix reconstruction, MVCC visibility, raw
#      header bounds, and cross-block `find_block_mvcc` fence lookup)
#
# Both files must contain zero `assume()`, `admit()`, or `external_body` escape
# hatches. After SMT verification, `sst_v2_search.rs` is compiled and its
# built-in runtime self-test is executed.
#
# Usage:
#   ./scripts/verus_check.sh
#   VERUS_BIN=/path/to/verus ./scripts/verus_check.sh
# ==============================================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
BITMAP_RS="${REPO_ROOT}/crates/oifs-verified-bitmap/src/lib.rs"
SST_RS="${REPO_ROOT}/docs/formal_verification/verus/sst_v2_search.rs"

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
echo "==> [1/4] Checking zero assume / admit / external_body in code"
for target in "${BITMAP_RS}" "${SST_RS}"; do
    # Strip line comments (`//...`) before checking so doc comments are not flagged.
    CODE_ONLY="$(sed -E 's://.*$::' "${target}")"
    if echo "${CODE_ONLY}" | grep -Eq '\b(assume|admit)\s*\(|external_body'; then
        echo "error: forbidden soundness escape hatch found in ${target}" >&2
        exit 1
    fi
    echo "    ok   ${target#"${REPO_ROOT}/"}"
done

echo "==> [2/4] Verifying crates/oifs-verified-bitmap/src/lib.rs (no_std crate)"
"${VERUS}" --crate-type=lib --time "${BITMAP_RS}"

echo "==> [3/4] Verifying docs/formal_verification/verus/sst_v2_search.rs"
"${VERUS}" --time "${SST_RS}"

echo "==> [4/4] Compiling and running sst_v2_search runtime self-test"
TMP_BIN="$(mktemp /tmp/oifs_verus_sst_v2_search.XXXXXX)"
trap 'rm -f "${TMP_BIN}"' EXIT
"${VERUS}" --compile "${SST_RS}" -o "${TMP_BIN}"
"${TMP_BIN}"

echo "==> Verus check passed."
