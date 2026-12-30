#!/usr/bin/env bash
# ==============================================================================
# OIFS Kani Fast Contract & Core Invariant Check
# ==============================================================================
# Runs a fast, PR-blocking subset of OIFS's AWS Kani proofs (function contracts,
# compositional `#[kani::stub_verified]` proofs, and core format/security/
# protocol invariants) without spending CI minutes on heavy multi-minute CBMC
# harnesses.
#
# Modes:
#   fast            (default, CI) 9 fast contract/compositional + 31 core smoke
#                   harnesses (40 total)
#   contracts-only  Only the 9 fast contract & compositional harnesses
#   contracts-all   All 13 contract & compositional harnesses, including the 4
#                   heavy CRC32C / bounded-loop contracts excluded from `fast`:
#                     - columnar::kani_proofs::contract_columnar_header_decode_raw (~200s)
#                     - columnar::kani_proofs::contract_columnar_footer_decode_raw (~102s)
#                     - kv::sst::kani_proofs::contract_sst_footer_decode (~168s)
#                     - bitmap::kani_proofs::contract_bitmap_find_next_free_bounded (~196s;
#                       bitmap scanning is also unboundedly verified in CI via Verus
#                       `crates/oifs-verified-bitmap`)
#
# Usage:
#   ./scripts/kani_fast_check.sh [fast|contracts-only|contracts-all]
#   KANI_JOBS=4 ./scripts/kani_fast_check.sh fast
#
# Requires: `cargo-kani` (pinned to 0.68.0 in CI):
#   cargo install --locked kani-verifier --version 0.68.0 && cargo kani setup
# ==============================================================================

set -euo pipefail

MODE="${1:-fast}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

if ! command -v cargo-kani >/dev/null 2>&1; then
    echo "error: cargo-kani not found (install with: cargo install --locked kani-verifier --version 0.68.0 && cargo kani setup)" >&2
    exit 1
fi

JOBS="${KANI_JOBS:-$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)}"

# 9 fast `proof_for_contract` + `stub_verified` compositional proofs.
FAST_CONTRACT_HARNESSES=(
    "inode::kani_proofs::contract_chunk_entry_new"
    "inode::kani_proofs::contract_block_path_from_logical_with_ptrs"
    "inode::kani_proofs::contract_block_path_to_logical_with_ptrs"
    "inode::kani_proofs::proof_compositional_block_path_caller_bounds"
    "journal::kani_proofs::contract_should_replay_frame_epoch"
    "journal::kani_proofs::proof_compositional_wal_replay_epoch_fencing"
    "columnar::kani_proofs::proof_compositional_columnar_metadata_window"
    "kv::sst::kani_proofs::proof_compositional_sst_footer_layout_bounds"
    "bitmap::kani_proofs::proof_compositional_bitmap_bounded_alloc"
)

# 4 heavy CRC32C / bounded-loop contracts (100-200s each), run only in `contracts-all`.
SLOW_CONTRACT_HARNESSES=(
    "columnar::kani_proofs::contract_columnar_header_decode_raw"
    "columnar::kani_proofs::contract_columnar_footer_decode_raw"
    "kv::sst::kani_proofs::contract_sst_footer_decode"
    "bitmap::kani_proofs::contract_bitmap_find_next_free_bounded"
)

# 19 fast core format, encryption/keyslot, resize/batch/transfer, xattr, FUSE & NFS harnesses.
CORE_SMOKE_HARNESSES=(
    "superblock::kani_proofs::proof_superblock_layout_ordering"
    "superblock::kani_proofs::proof_in_place_resize_bounds_sound"
    "superblock::kani_proofs::proof_journaled_layout_non_overlapping"
    "superblock::kani_proofs::proof_superblock_validate_soundness"
    "superblock::kani_proofs::proof_superblock_header_mac_validation_policy"
    "keyslot::verification::proof_argon2_params_validation_bounds"
    "keyslot::verification::proof_keyslot_slot_aad_domain_separation_and_injectivity"
    "keyslot::verification::proof_keyslot_header_and_tlv_bounds_panic_free"
    "encryption::verification::proof_aad_domain_separation_and_filename_aad_layout"
    "encryption::verification::proof_encryption_cipher_roundtrip_and_v3_filename_nonce_injective"
    "storage::verification::proof_read_only_storage_access_invariants"
    "disk::resize::kani_proofs::proof_auto_grow_target_monotonic_and_capped"
    "disk::batch::kani_proofs::proof_batch_wal_chunking_bounds_and_conservation"
    "disk::transfer::kani_proofs::proof_transfer_fast_path_gate_soundness"
    "disk::transfer::kani_proofs::proof_splice_alignment_partition"
    "xattr::kani_proofs::proof_xattr_set_request_semantics"
    "fuse::kani_proofs::proof_fuse_frame_header_parse_no_panic_and_bounds"
    "nfs::kani_proofs::kani_rpc_record_marking_framing"
    "nfs::kani_proofs::kani_auth_sys_parsing_and_uid_gate"
    "shared_lock::kani_proofs::proof_shared_lock_ranges_disjoint_and_no_overflow"
    "shared_lock::kani_proofs::proof_shared_lock_inode_order_strictly_ascending"
    "shared_lock::kani_proofs::proof_shared_lease_refcount_state_machine"
    "shared_lock::kani_proofs::proof_shared_coherence_resolution_total"
    "shared_volume::kani_proofs::proof_coalesce_phys_runs_conservation_and_contiguity"
    "shared_volume::kani_proofs::proof_coalesce_dirty_bitmap_page_list_soundness_and_bounds"
    "shared_volume::kani_proofs::proof_encode_dir_entry_at_bounds_and_trailer_preserved"
    "shared_volume::kani_proofs::proof_reclaim_orphan_selection_and_chunking"
    "shared_volume::chunked::kani_proofs::proof_allocate_contiguous_run_bounds_and_u32_cap"
    "disk::caches::kani_proofs::proof_cache_padded_and_shard_indices_in_bounds"
    "disk::caches::kani_proofs::proof_decoded_blob_key_generation_coherence"
    "shared_pool::kani_proofs::proof_shared_pool_second_chance_eviction_preserves_busy"
)

SELECTED_HARNESSES=()
case "${MODE}" in
    fast)
        SELECTED_HARNESSES=("${FAST_CONTRACT_HARNESSES[@]}" "${CORE_SMOKE_HARNESSES[@]}")
        ;;
    contracts-only)
        SELECTED_HARNESSES=("${FAST_CONTRACT_HARNESSES[@]}")
        ;;
    contracts-all)
        SELECTED_HARNESSES=("${FAST_CONTRACT_HARNESSES[@]}" "${SLOW_CONTRACT_HARNESSES[@]}")
        ;;
    *)
        echo "usage: $0 [fast|contracts-only|contracts-all]" >&2
        exit 2
        ;;
esac

HARNESS_ARGS=()
for harness in "${SELECTED_HARNESSES[@]}"; do
    HARNESS_ARGS+=(--harness "${harness}")
done

cd "${REPO_ROOT}"
echo "==> Running Kani (${MODE}): ${#SELECTED_HARNESSES[@]} harnesses (jobs=${JOBS}, --no-default-features)"
cargo kani --lib --no-default-features -j "${JOBS}" --output-format=terse "${HARNESS_ARGS[@]}"
echo "==> Kani check (${MODE}) passed."
