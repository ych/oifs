#!/usr/bin/env bash
# ==============================================================================
# OIFS TLA+ Model Checking Script (TLC)
# ==============================================================================
# Runs the TLC model checker on all TLA+ protocol specifications under
# `docs/formal_verification/`:
#   1. `OifsCowProtection.tla`  (Copy-on-Write extent swap & reader isolation)
#   2. `MasterEpochFencing.tla` (Block 0 OFEN epoch fencing & WAL2 zombie rejection)
#   3. `KvMvccGc.tla`           (MVCC snapshot watermark & external-blob GC safety)
#
# Usage:
#   ./scripts/tla_check.sh
#   TLA2TOOLS_JAR=/path/to/tla2tools.jar ./scripts/tla_check.sh
# ==============================================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
SPEC_DIR="${REPO_ROOT}/docs/formal_verification"

if ! command -v java >/dev/null 2>&1 || ! java -version >/dev/null 2>&1; then
    echo "error: working Java runtime (java) not found in PATH" >&2
    exit 1
fi

resolve_jar() {
    if [[ -n "${TLA2TOOLS_JAR:-}" && -f "${TLA2TOOLS_JAR}" ]]; then
        echo "${TLA2TOOLS_JAR}"
        return 0
    fi
    for cand in \
        "${HOME}/.local/opt/tla/tla2tools.jar" \
        "/usr/local/share/tla/tla2tools.jar" \
        "/opt/tla/tla2tools.jar"; do
        if [[ -f "${cand}" ]]; then
            echo "${cand}"
            return 0
        fi
    done
    return 1
}

JAR="$(resolve_jar || true)"
if [[ -z "${JAR}" ]]; then
    echo "error: tla2tools.jar not found (set TLA2TOOLS_JAR or install under ~/.local/opt/tla)" >&2
    exit 1
fi

TMP_META="$(mktemp -d /tmp/oifs_tlc_meta.XXXXXX)"
trap 'rm -rf "${TMP_META}"' EXIT

echo "==> Java: $(java -version 2>&1 | head -n 1)"
echo "==> tla2tools.jar: ${JAR}"

MODELS=(OifsCowProtection MasterEpochFencing KvMvccGc)
cd "${SPEC_DIR}"
for i in "${!MODELS[@]}"; do
    model="${MODELS[$i]}"
    step=$((i + 1))
    echo "==> [${step}/${#MODELS[@]}] Model checking ${model}.tla"
    java -XX:+UseParallelGC -cp "${JAR}" tlc2.TLC \
        -deadlock \
        -workers auto \
        -cleanup \
        -metadir "${TMP_META}/${model}" \
        -config "${model}.cfg" \
        "${model}.tla"
done

echo "==> TLA+ model checking passed."
