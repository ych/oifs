#!/usr/bin/env bash
# ==============================================================================
# OIFS Miri Undefined-Behaviour Check
# ==============================================================================
# Runs the pure in-memory subset of the test-suite under Miri to cover the crate's
# `unsafe` code (SIMD filters, raw-slice reinterpretation, hardware CRC dispatch,
# worker-pool task hand-off, custom RwLock, parser/bitmap/inode code).
#
# Why `--target x86_64-apple-darwin` by default:
#   Miri cannot interpret aarch64 NEON intrinsics (`llvm.aarch64.neon.*`), so the
#   NEON filter kernels are unreachable on an aarch64 host. The x86_64 target makes
#   the SSE2 kernels and the scalar fallbacks interpretable. Override with
#   MIRI_TARGET=<triple> (e.g. x86_64-unknown-linux-gnu on a Linux CI runner).
#
# Not covered (Miri cannot execute them): anything that calls into C (`zstd`, `libc`
# file locking / `mmap` / `preadv`, FUSE/NFS sockets, `io_uring`). Those are listed
# as TCB items in docs/formal_verification/README.md.
#
# Usage:
#   ./scripts/miri_check.sh            # core subset (a few minutes)
#   MIRI_TARGET=x86_64-unknown-linux-gnu ./scripts/miri_check.sh
#
# Requires: rustup nightly toolchain with the `miri` and `rust-src` components.
# ==============================================================================

set -euo pipefail

MODE="${1:-full}"
case "${MODE}" in
    full|ci) ;;
    *)
        echo "usage: $0 [full|ci]" >&2
        exit 2
        ;;
esac

if [[ -n "${MIRI_TARGET:-}" ]]; then
    TARGET="${MIRI_TARGET}"
elif [[ "$(uname -s)" == "Linux" ]]; then
    TARGET="x86_64-unknown-linux-gnu"
else
    TARGET="x86_64-apple-darwin"
fi
export MIRIFLAGS="${MIRIFLAGS:--Zmiri-strict-provenance}"

echo "==> Miri mode:   ${MODE}"
echo "==> Miri target: ${TARGET}"
echo "==> MIRIFLAGS:   ${MIRIFLAGS}"

echo "==> [1/3] unsafe-focused integration tests (filters, crc32c) & verified sub-crates"
cargo miri test --target "${TARGET}" --test miri_unsafe_test
cargo miri test --target "${TARGET}" -p oifs-verified-bitmap -p oifs-verified-sst -p oifs-verified-journal -p oifs-verified-extents -p oifs-verified-lock

echo "==> [2/3] pure-logic library tests (one Miri process per module, in parallel)"
# Run modules concurrently: wall-clock is bounded by the slowest module (`directory::`,
# a few minutes) instead of the sum (~25 min sequentially).
MODULES=(sync:: disk::sync_slots_tests::test_sync_slots_disjoint_scoped_threads
         disk::caches::range_coalesce_tests:: disk::caches::pure_miri_tests::
         shared_volume::pure_tests:: shared_volume::chunked::pure_tests::
         bitmap:: inode:: inode_format:: xattr:: allocator::
         metrics:: superblock:: kv::bloom:: kv::sst:: kv::wal::)
if [[ "${MODE}" == "full" ]]; then
    MODULES+=(directory::)
fi
EXTRA_SKIPS=()
if [[ "${MODE}" == "ci" ]]; then
    EXTRA_SKIPS+=(--skip test_sst_v2_restart_intervals_and_prefix_tiebreaking)
fi
# Build once so the parallel jobs do not contend on the build lock.
cargo miri test --target "${TARGET}" --lib --no-run
PIDS=()
for m in "${MODULES[@]}"; do
    # `inode::tests::test_block_path_roundtrip_boundaries_and_sweep` is a 134M-iteration
    # safe-code sweep, far too slow for Miri.
    ( cargo miri test --target "${TARGET}" --lib -- "${m}" \
        --skip test_block_path_roundtrip_boundaries_and_sweep ${EXTRA_SKIPS[@]+"${EXTRA_SKIPS[@]}"} >"/tmp/miri_${m//:/_}.log" 2>&1 \
      && echo "    ok   ${m}" || { echo "    FAIL ${m} (see /tmp/miri_${m//:/_}.log)"; exit 1; } ) &
    PIDS+=($!)
done
FAILED=0
for pid in "${PIDS[@]}"; do wait "${pid}" || FAILED=1; done
[ "${FAILED}" -eq 0 ] || { echo "==> Miri check FAILED"; exit 1; }

echo "==> [3/3] zstd worker-pool task hand-off (par_for_index & SyncSlots)"
# The pool's worker threads are process-lifetime daemons by design, so leak checking
# (which flags still-running threads at exit) is disabled for this step only.
MIRIFLAGS="${MIRIFLAGS} -Zmiri-ignore-leaks" \
    cargo miri test --target "${TARGET}" --lib -- zstd_pool::tests::test_par_for_index
MIRIFLAGS="${MIRIFLAGS} -Zmiri-ignore-leaks" \
    cargo miri test --target "${TARGET}" --lib -- disk::sync_slots_tests::test_sync_slots_par_for_index_and_empty

echo "==> Miri check passed."
