#!/usr/bin/env bash
# ==============================================================================
# OIFS Sanitizer Verification Suite (ASan / LSan / UBSan / TSan)
# ==============================================================================
# Covers the native C/C++ FFI boundary (`src/ffi.rs`, `include/oifs.h`,
# `include/oifs.hpp`) and concurrent lock-free / RwLock / FUSE / worker-pool
# runtime paths that Miri cannot execute.
#
# Usage:
#   ./scripts/sanitizer_check.sh [asan|cpp-asan|tsan|all]
#   TSAN_SKIP_MULTIPROCESS=1 ./scripts/sanitizer_check.sh tsan
#
# Requires: Rust nightly toolchain (`rust-src` component for `tsan`) and clang/clang++.
# ==============================================================================

set -euo pipefail

MODE="${1:-all}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
TARGET="${SANITIZER_TARGET:-$(rustc -vV | awk '/^host:/ {print $2}')}"

case "${TARGET}" in
    *linux*)
        ASAN_DETECT_LEAKS=1
        DYLIB_NAME="liboifs.so"
        ;;
    *darwin*)
        # Apple Silicon arm64-darwin LLVM does not support LeakSanitizer.
        ASAN_DETECT_LEAKS=0
        DYLIB_NAME="liboifs.dylib"
        ;;
    *)
        ASAN_DETECT_LEAKS=0
        DYLIB_NAME="liboifs.so"
        ;;
esac

cd "${REPO_ROOT}"

run_asan() {
    echo "==> [asan] Rust FFI suites (target=${TARGET}, detect_leaks=${ASAN_DETECT_LEAKS})"
    if [[ "${SKIP_FFI_VERSION_TEST:-0}" == "1" ]]; then
        RUSTFLAGS="-Zsanitizer=address" \
        ASAN_OPTIONS="detect_leaks=${ASAN_DETECT_LEAKS}:strict_string_checks=1:abort_on_error=1" \
        cargo test --target "${TARGET}" \
            --test ffi_test \
            --test ffi_delete_test \
            --test ffi_extended_test \
            --test ffi_robustness_test \
            --test async_and_ffi_test \
            --test protocol_ffi_stability_regressions_test
    else
        RUSTFLAGS="-Zsanitizer=address" \
        ASAN_OPTIONS="detect_leaks=${ASAN_DETECT_LEAKS}:strict_string_checks=1:detect_stack_use_after_return=1:abort_on_error=1" \
        cargo test --target "${TARGET}" \
            --test ffi_version_test \
            --test ffi_test \
            --test ffi_delete_test \
            --test ffi_extended_test \
            --test ffi_robustness_test \
            --test async_and_ffi_test \
            --test protocol_ffi_stability_regressions_test
    fi
}

run_cpp_asan() {
    echo "==> [cpp-asan] Native C11 / C++17 / C++20 FFI boundary (ASan + UBSan, detect_leaks=${ASAN_DETECT_LEAKS})"
    cargo build --lib
    OIFS_DYLIB_PATH="${REPO_ROOT}/target/debug/${DYLIB_NAME}" \
    OIFS_C_EXTRA_FLAGS="-fsanitize=address,undefined -fno-omit-frame-pointer -g" \
    OIFS_CPP_EXTRA_FLAGS="-fsanitize=address,undefined -fno-omit-frame-pointer -g" \
    ASAN_OPTIONS="detect_leaks=${ASAN_DETECT_LEAKS}:strict_string_checks=1:abort_on_error=1" \
    UBSAN_OPTIONS="print_stacktrace=1:halt_on_error=1" \
        cargo test --test ffi_c_cpp_test --test cpp_api_test
}

run_tsan() {
    echo "==> [tsan] Rust concurrency, lock-free cache, FUSE & worker-pool suites (target=${TARGET})"
    RUSTFLAGS="-Zsanitizer=thread" \
    TSAN_OPTIONS="halt_on_error=1:second_deadlock_stack=1" \
        cargo test -Zbuild-std=std --target "${TARGET}" \
            --test rwlock_concurrency_test \
            --test concurrent_same_file_test \
            --test fuse_test \
            --test zstd_context_pool_test \
            --test session_and_cache_test \
            --test cache_coherence_and_simd_filter_test

    if [[ "${TSAN_SKIP_MULTIPROCESS:-0}" == "1" ]]; then
        echo "==> [tsan] seekable_chunked_concurrency_test (skipping multiprocess tests)"
        RUSTFLAGS="-Zsanitizer=thread" \
        TSAN_OPTIONS="halt_on_error=1:second_deadlock_stack=1" \
            cargo test -Zbuild-std=std --target "${TARGET}" \
                --test seekable_chunked_concurrency_test -- --skip multiprocess
    else
        echo "==> [tsan] seekable_chunked_concurrency_test (full)"
        RUSTFLAGS="-Zsanitizer=thread" \
        TSAN_OPTIONS="halt_on_error=1:second_deadlock_stack=1" \
            cargo test -Zbuild-std=std --target "${TARGET}" \
                --test seekable_chunked_concurrency_test
    fi
}

case "${MODE}" in
    asan)
        run_asan
        ;;
    cpp-asan)
        run_cpp_asan
        ;;
    tsan)
        run_tsan
        ;;
    all)
        run_asan
        run_cpp_asan
        run_tsan
        ;;
    *)
        echo "usage: $0 [asan|cpp-asan|tsan|all]" >&2
        exit 2
        ;;
esac

echo "==> Sanitizer check (${MODE}) passed."
