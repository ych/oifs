---
type: concept
title: Kani Formal Verification
description: Documents the OIFS formal verification strategy using AWS Kani (symbolic model checking) for core engine modules and Verus (deductive SMT verification) for five #![no_std] production crates. Covers proof targets, harness structure, stubbing patterns, and CI/local execution workflows.
tags: [formal-verification, kani, verus, smt-solving, model-checking, symbolic-execution, safety-properties, bijectivity]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-26T14:30:39.595Z
sources:
  - id: openwiki-source-478599bafaa2666d34684cda
    resource: repo://docs/formal_verification/README.md
  - id: openwiki-source-5fbfefedc1fd0b1f24256a68
    resource: repo://scripts/kani_fast_check.sh
  - id: openwiki-source-57692e9ab78d05d0aeba3e7c
    resource: repo://src/allocator.rs
  - id: openwiki-source-69dc9c7ca45b38a30db2f06f
    resource: repo://src/bitmap.rs
  - id: openwiki-source-577ab4c8720ea065ae15ce27
    resource: repo://src/directory.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-26T14:30:39.595Z" }
---

# Kani Formal Verification

OIFS employs a **two-layer formal verification strategy** for its core components:

1. **AWS Kani Rust Verifier** (symbolic execution + CBMC/CaDiCaL SMT backend) — embedded directly in the main `oifs` crate source modules under `#[cfg(kani)] mod kani_proofs` for bounded exhaustive verification of on-disk formats, allocation logic, journal protocols, lock geometry, and protocol parsers.

2. **Verus** (deductive verification with Z3) — five standalone `#![no_std]` crates in `crates/` providing **unbounded inductive proofs** with zero `assume`, `admit`, or `external_body`, linked directly into production code for zero spec-code drift.

Both layers run in CI (`.github/workflows/rust.yml`) and locally via dedicated scripts.

---

## Verification Architecture Overview

```mermaid
flowchart TB
    subgraph KANI ["AWS Kani (Symbolic Execution / Bounded Model Checking)"]
        K1["src/bitmap.rs::kani_proofs<br/>Bit isolation, scan soundness, count_ones"]
        K2["src/journal.rs::kani_proofs<br/>Ring cursor, CRC32C, idempotency, checkpointing"]
        K3["src/superblock.rs::kani_proofs<br/>Layout ordering, resize bounds, MAC validation"]
        K4["src/inode.rs::kani_proofs<br/>BlockPath roundtrip, 511-slot OIND, ChunkEntry"]
        K5["src/inode_format.rs::kani_proofs<br/>v2–v5 CRC32C single-bit-flip detection"]
        K6["src/directory.rs::kani_proofs<br/>ODIR 4088 B CRC32C, hash filter, ParentIndex"]
        K7["src/shared_lock.rs::kani_proofs<br/>ByteRange disjointness, InodeLeaseState machine"]
        K8["src/shared_volume.rs::kani_proofs<br/>PhysRun coalescing conservation/contiguity"]
        K9["src/columnar.rs::kani_proofs<br/>ZoneMap pruning, header/footer decode contracts"]
        K10["src/kv/sst.rs::kani_proofs<br/>OIFSSST2 prefix-restart, MVCC, footer decode"]
        K11["src/filters.rs::kani_proofs<br/>Delta/shuffle roundtrip, transpose involution"]
        K12["src/allocator.rs::kani_proofs<br/>BlockPath from/to logical with pointers"]
        K13["...22 more modules<br/>(disk, encryption, keyslot, FUSE, NFS, xattr, etc.)"]
    end

    subgraph VERUS ["Verus (Deductive / Unbounded Inductive Verification)"]
        V1["crates/oifs-verified-bitmap<br/>91 items: find_next_free_bounded, scan lemmas"]
        V2["crates/oifs-verified-extents<br/>50 items: PhysRun coalescer, 3-tier indirect planner, 2-Phase CoW"]
        V3["crates/oifs-verified-journal<br/>15 items: ring_used, checkpoint_tail, plan_ring_append, epoch fencing"]
        V4["crates/oifs-verified-lock<br/>25 items: ByteRange geometry, InodeLeaseState, Clock eviction"]
        V5["crates/oifs-verified-sst<br/>37 items: OIFSSST2 header/record bounds, prefix-restart search, MVCC"]
    end

    subgraph PROD ["Production Code (Zero Spec-Code Drift)"]
        P1["src/bitmap.rs::BitmapRef<br/>← oifs-verified-bitmap"]
        P2["src/shared_volume.rs<br/>← oifs-verified-extents"]
        P3["src/journal.rs::JournalRing<br/>← oifs-verified-journal"]
        P4["src/shared_lock.rs / shared_pool.rs<br/>← oifs-verified-lock"]
        P5["src/kv/sst.rs<br/>← oifs-verified-sst"]
    end

    V1 --> P1
    V2 --> P2
    V3 --> P3
    V4 --> P4
    V5 --> P5

    classDef kani fill:#e8f5e9,stroke:#2e7d32;
    classDef verus fill:#e3f2fd,stroke:#1565c0;
    classDef prod fill:#fff3e0,stroke:#ef6c00;
    class K1,K2,K3,K4,K5,K6,K7,K8,K9,K10,K11,K12,K13 kani;
    class V1,V2,V3,V4,V5 verus;
    class P1,P2,P3,P4,P5 prod;
```

---

## Verus-Verified Crates (Unbounded Inductive Proofs)

Five `#![no_std]` crates in `crates/` provide **unbounded** verification for arbitrary slice lengths, `u64` cursors, block counts, and ghost state. All run via `./scripts/verus_check.sh` (CI + local) with **218 verified items, 0 errors**.

| Crate | Verified Items | Production Link | Key Properties Proven |
| :--- | :--- | :--- | :--- |
| **`oifs-verified-bitmap`** | 91 | `src/bitmap.rs::BitmapRef` | `find_next_free_bounded` contract, branchless `trailing_zeros`/`highest_set`, bit isolation, count_ones exactness, wrap-around scan soundness |
| **`oifs-verified-extents`** | 50 | `src/shared_volume.rs` | Maximal contiguous `PhysWriteRun` coalescing (`next_phys_run`, `count_phys_runs`), exact 3-tier indirect block planner (`plan_indirect_blocks`, `estimate_indirect_blocks_needed`), unbounded equivalence to `wire_block_pointers` loop (`simulate_wire_indirect_count`), ghost `Set`/`Map` 2-Phase CoW & `reclaim_orphan_blocks` invariants |
| **`oifs-verified-journal`** | 15 | `src/journal.rs` | `ring_used` overflow-free, `ring_checkpoint_tail` monotonicity, `plan_ring_append` contiguous bounds + no-clobber, recovery scan transitions, `tx_seq` 64-bit window, `master_epoch` fencing state machine (`should_replay_epoch`) |
| **`oifs-verified-lock`** | 25 | `src/shared_lock.rs`, `src/shared_pool.rs` | `ByteRange` geometry disjointness/containment, Level 1/2/Recovery lock range hierarchy, `InodeLeaseState` mutual-exclusion & refcount state machine (`try_begin_read`, `finish_begin_read`, `try_begin_write`, etc.), Second-Chance Clock eviction safety/liveness/priority (`second_chance_decision`, `find_second_chance_victim`) |
| **`oifs-verified-sst`** | 37 | `src/kv/sst.rs` | `OIFSSST2` header/record bounds parsing, prefix-restart binary search + MVCC linear scan (`search_v2_block`), newest-visible semantics, cross-block fence lookup, lexicographic & internal-key comparator correctness |

All five crates use **zero `assume` / `admit` / `#[verifier::external_body]`** — every lemma and function is proven by induction over the full input domain.

---

## Kani Proof Harnesses (Bounded Symbolic Execution)

### Harness Location & Naming

All Kani proofs live in the **main `oifs` crate** under `src/*.rs` (and `src/disk/*.rs`) inside:

```rust
#[cfg(kani)]
mod kani_proofs {
    // proof functions here
}
```

**No `verification` module name is used** — the consistent pattern is `kani_proofs`.

Modules with Kani harnesses (37 modules, 192 total proofs per `docs/formal_verification/README.md`):

| Module | Proof Focus Areas |
| :--- | :--- |
| `allocator.rs` | `BlockPath::{from,to}_logical_with_ptrs` contracts |
| `auto_defrag.rs` | Defragmentation scheduling invariants |
| `bitmap.rs` | Bit isolation, scan soundness, `count_ones_bounded`, wrap-around allocator, `find_next_free_bounded` contract + compositional stub |
| `columnar.rs` | `ZoneMap` pruning safety, `ColumnarHeader/Footer::decode_raw` contracts |
| `directory.rs` | `ODIR` 4088 B CRC32C trailer, hash filter soundness, `ParentIndex` collision/stale-epoch safety |
| `disk/batch.rs` | `WriteBatch` chunking bounds & conservation |
| `disk/caches.rs` | `FileIo` cache/sync/bitmap strategy invariants |
| `disk/resize.rs` | Auto-Grow/Vacuum target monotonicity & capping |
| `disk/transfer.rs` | `transfer` fast-path gate, `splice` alignment partition |
| `disk/maintenance.rs` | Maintenance task invariants |
| `encryption.rs` | AAD domain separation, filename nonce injectivity, cipher roundtrip |
| `filters.rs` | Delta encoding/decoding roundtrip, byte/bit shuffle involution, full pipeline fidelity, transpose involution, arbitrary typesize panic freedom |
| `fuse.rs` | FUSE frame header parse no-panic & bounds |
| `inode.rs` | `BlockPath` roundtrip (all 262,144 indices), 511-slot `OIND` indirect bijection + CRC32C trailer, `ChunkEntry` bitfield roundtrip, state predicate exclusivity |
| `inode_format.rs` | v3/v4/v5 CRC32C single-bit-flip detection, legacy v2 bounds |
| `io_engine.rs` | I/O engine scheduling invariants |
| `ipc.rs` | IPC message framing & parsing |
| `journal.rs` | Ring cursor arithmetic, CRC32C torn-write detection, frame length overflow rejection, metadata op idempotency (5 ops), range coalescing, `JournalState` encode/decode bijection, epoch fencing |
| `keyslot.rs` | Argon2 params validation, slot AAD domain separation/injectivity, header/TLV bounds panic freedom |
| `kv/bloom.rs` | Bloom filter false-positive rate bounds |
| `kv/mod.rs` | LSM-Lite KV operations, MVCC snapshot watermark |
| `kv/sst.rs` | `OIFSSST2` prefix-restart binary search, MVCC newest-visible, `SstFooter::decode_raw` contract + compositional stub |
| `kv/wal.rs` | WAL frame encoding/decoding, epoch fencing |
| `metrics.rs` | Latency histogram bucket boundaries |
| `nfs.rs` | RPC record marking framing, AUTH_SYS parsing & UID gate |
| `shared_lock.rs` | Byte-range disjointness/no-overflow, inode order strictly ascending, `InodeLeaseState` refcount machine, coherence resolution totality |
| `shared_pool.rs` | Second-Chance Clock eviction preserves busy |
| `shared_volume.rs` | PhysRun coalescing conservation & contiguity |
| `storage.rs` | Read-only storage access invariants |
| `superblock.rs` | Layout ordering, `in_place_resize_bounds_sound`, journaled non-overlap, `validate` soundness, header MAC policy, Block 0 extensions non-overlap & roundtrip |
| `xattr.rs` | Extended attribute set request semantics |
| `zstd_pool.rs` | Zstd context pool thread-safety |

### Harness Structure & Primitives

Each proof function uses the standard Kani API:

| Primitive | Purpose | Example |
| :--- | :--- | :--- |
| `kani::any()` | Generate symbolic input of any type | `let index: usize = kani::any();` |
| `kani::assume(cond)` | Constrain symbolic state space | `kani::assume(index < 32);` |
| `kani::cover!(cond, "label")` | Track branch coverage for CI visibility | `kani::cover!(index == 0, "first bit reached");` |
| `#[kani::proof]` | Standard bounded harness (CBMC unwinding) | `#[kani::proof] fn proof_foo() { ... }` |
| `#[kani::proof_for_contract(Type::fn)]` | Function contract — unbounded in fn's inputs | `#[kani::proof_for_contract(BitmapRef::find_next_free_bounded)]` |
| `#[kani::stub_verified(Type::fn)]` | Compositional proof — caller trusts callee's contract | `#[kani::proof] #[kani::stub_verified(BitmapRef::find_next_free_bounded)] fn proof_compositional_...()` |
| `#[kani::unwind(N)]` | Set loop unwinding bound for CBMC | `#[kani::unwind(70)] fn proof_wrap_scan() { ... }` |

**Typical harness skeleton:**

```rust
#[kani::proof]
#[kani::unwind(9)]  // for loops over small bounded arrays
fn proof_find_first_free_correctness() {
    let b0: u8 = kani::any();           // symbolic byte
    let mut data = [b0];                 // 8-bit bitmap
    let bitmap = Bitmap::new(&mut data);

    if let Some(idx) = bitmap.find_first_free() {
        assert!(idx < 8);
        assert!(!bitmap.get(idx));       // returned bit is genuinely free
        for i in 0..idx {
            assert!(bitmap.get(i));      // all earlier bits are set
        }
    } else {
        assert_eq!(b0, 0xFF);            // None only when all bits allocated
    }
    kani::cover!(b0 != 0xFF, "free bit exists");
}
```

**Compositional stub_verified pattern** (from `bitmap.rs`):

```rust
// 1. Function contract on the callee (unbounded in its symbolic inputs)
#[kani::proof_for_contract(BitmapRef::find_next_free_bounded)]
#[kani::unwind(10)]
fn contract_bitmap_find_next_free_bounded() {
    let buf: [u8; 8] = kani::any();
    let start: usize = kani::any();
    let limit: usize = kani::any();
    let bm = BitmapRef::new(&buf);
    let _res = bm.find_next_free_bounded(start, limit);
    kani::cover!(res.is_some(), "free bit found");
    kani::cover!(res.is_none(), "no free bit in bounded range");
}

// 2. Compositional caller proof — trusts the contract, verifies caller logic
#[kani::proof]
#[kani::stub_verified(BitmapRef::find_next_free_bounded)]
fn proof_compositional_bitmap_bounded_alloc() {
    let buf: [u8; 8] = kani::any();
    let hint: usize = kani::any();
    let table_capacity: usize = kani::any();
    let bm = BitmapRef::new(&buf);
    if let Some(id) = bm.find_next_free_bounded(hint, table_capacity) {
        assert!(id < table_capacity);
        assert!(id < 64);
        assert!(!bm.get(id));
        kani::cover!(id < hint, "wrapped allocation within table capacity");
    } else {
        kani::cover!(true, "None capacity exhaustion handled cleanly");
    }
}
```

### Proof Categories & Representative Targets

| Category | Example Harnesses | Property Verified |
| :--- | :--- | :--- |
| **Bijectivity / Roundtrip** | `proof_chunk_entry_roundtrip_all`, `proof_block_path_roundtrip_all_indices`, `proof_inode_v3_crc32c_roundtrip` | Encoding/decoding are perfect inverses |
| **Arithmetic Safety** | `proof_ring_cursor_advance_stays_in_ring`, `proof_bitmap_count_ones_bounded_matches_naive`, `proof_find_contiguous_free_bounded_wrap_limit_soundness` | No overflow/underflow/wrap; exact match to naive reference |
| **Memory / Bounds Safety** | `proof_lookups_never_panic_on_arbitrary_block`, `proof_get_oob_returns_false`, `proof_block_slice_offset_checked` | No panics, no OOB reads/writes on adversarial input |
| **Layout Correctness** | `proof_superblock_layout_ordering`, `proof_journaled_layout_non_overlapping`, `proof_in_place_resize_bounds_sound`, `proof_block0_extension_regions_non_overlapping_and_roundtrip` | On-disk regions ordered, non-overlapping, within bounds |
| **State Machine Invariants** | `proof_shared_lease_refcount_state_machine`, `proof_apply_op_set_inode_bitmap_idempotent`, `proof_ring_checkpoint_to_monotonicity` | Valid transitions, idempotency, monotonic progress |
| **Single-Bit-Flip Detection** | `proof_crc32c_detects_single_bit_flip`, `proof_inode_v3_crc32c_detects_any_single_bit_flip`, `proof_inode_v4_xattr_crc32c_detects_any_single_bit_flip` | CRC32C catches every 1-bit corruption (torn writes) |

---

## Running Kani Proofs

### Prerequisites

```bash
# Install pinned Kani version (0.68.0 used in CI)
cargo install --locked kani-verifier --version 0.68.0
cargo kani setup
```

### CI Fast Subset (PR-Blocking, ~39 harnesses)

Runs in `.github/workflows/rust.yml` (`kani-fast` job):

```bash
# Default fast mode: 9 fast contracts + 30 core smoke harnesses
./scripts/kani_fast_check.sh fast

# Only the 9 fast contract & compositional harnesses
./scripts/kani_fast_check.sh contracts-only

# All 13 contract/compositional harnesses (includes 4 heavy CRC32C/bitmap contracts)
./scripts/kani_fast_check.sh contracts-all
```

The `kani_fast_check.sh` script selects harnesses by exact path (e.g., `inode::kani_proofs::contract_chunk_entry_new`) and runs with `--no-default-features -j N --output-format=terse`.

### Full Local Verification (All 192 Harnesses)

```bash
# Run all proofs in parallel (adjust -j for machine cores)
cargo kani --lib -j 8 --output-format=terse

# Run a single harness by name
cargo kani --lib --harness proof_inode_v3_crc32c_detects_any_single_bit_flip --enable-unstable
cargo kani --lib --harness proof_in_place_resize_bounds_sound --enable-unstable
cargo kani --lib --harness proof_chunked_64k_offset_and_slicing_soundness --enable-unstable
cargo kani --lib --harness proof_chunk_entry_roundtrip_all --enable-unstable
```

**Note**: `--enable-unstable` is required for individual harness targeting; the fast script runs without it because it uses explicit `--harness` arguments.

### Harness Discovery

List all available harnesses:

```bash
cargo kani --lib --list 2>/dev/null | grep "kani_proofs::"
```

---

## Running Verus Proofs

```bash
# Full Verus check (all 5 crates, 218 items)
./scripts/verus_check.sh

# Single crate
cd crates/oifs-verified-bitmap && cargo verus verify
```

Requires Verus toolchain (installed via `rustup component add rust-src` + Verus binary).

---

## CI Integration Summary

| Pipeline | Script | Harnesses | Time Budget |
| :--- | :--- | :--- | :--- |
| **Kani Fast** | `./scripts/kani_fast_check.sh fast` | 39 (9 contracts + 30 core) | ~5–10 min |
| **Kani Contracts-All** | `./scripts/kani_fast_check.sh contracts-all` | 13 (all contracts) | ~15–20 min |
| **Verus** | `./scripts/verus_check.sh` | 218 items (5 crates) | ~3–5 min |
| **TLA+** | `./scripts/tla_check.sh` | 3 specs (TLC) | ~1–2 min |
| **Sanitizers** | `./scripts/sanitizer_check.sh` | Dynamic ASan/TSan/UBSan | ~10–15 min |
| **Miri** | `./scripts/miri_check.sh` | Concrete UB detection | ~5–10 min |

All run in `.github/workflows/rust.yml` on every PR and push to `main`.

---

## Key Invariants & Guarantees

| Layer | Guarantee | Scope |
| :--- | :--- | :--- |
| **Verus** | Unbounded induction over arbitrary lengths, `u64` cursors, block IDs, ghost `Set`/`Map` — zero `assume` | 5 crates, 218 items, linked directly into production |
| **Kani Contracts** | Unbounded in function's symbolic inputs (`2^N` byte arrays / all `u64`) | 8 function contracts + 5 compositional callers |
| **Kani Harnesses** | Bounded (CBMC unwinding) — sizes deliberately small (64 B dir block, 96 B SST block, rings ≤ 2²⁰) | 184 standard harnesses |
| **Combined** | Verus covers unbounded arithmetic/geometry; Kani covers on-disk format parsing, CRC32C, protocol framing, and bounded loop invariants | Full engine coverage with zero spec-code drift for Verus-linked paths |

---

## Related Pages

- [Block Allocation](../architecture/block_allocation.md) — bitmap allocator verified by `oifs-verified-bitmap`
- [Journal](../architecture/journal.md) — WAL ring verified by `oifs-verified-journal` + Kani
- [KV Store](../architecture/kv_store.md) — SST verified by `oifs-verified-sst` + Kani
- [Testing and Verification](../operations/testing_and_verification.md) — overall test strategy
