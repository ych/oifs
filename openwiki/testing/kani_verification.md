---
type: concept
title: Kani Formal Verification
description: AWS Kani Rust Verifier is used to mathematically prove safety and correctness properties across the entire input space for core OIFS components, with formal proofs of bijectivity, arithmetic safety, layout validity, and filter roundtrip fidelity across 37 modules and 186 total proofs.
tags: [formal-verification, kani, safety-properties, bijectivity, smt-solving, model-checking, symbolic-execution]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-19T13:40:22.687Z
sources:
  - id: openwiki-source-478599bafaa2666d34684cda
    resource: repo://docs/formal_verification/README.md
  - id: openwiki-source-57692e9ab78d05d0aeba3e7c
    resource: repo://src/allocator.rs
  - id: openwiki-source-69dc9c7ca45b38a30db2f06f
    resource: repo://src/bitmap.rs
  - id: openwiki-source-577ab4c8720ea065ae15ce27
    resource: repo://src/directory.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-19T13:40:22.687Z" }
---

# Kani Formal Verification

OIFS integrates the **AWS Kani Rust Verifier** to provide machine-checked mathematical proofs of critical safety and correctness properties. Unlike empirical testing that checks specific concrete inputs, Kani uses symbolic execution and SAT/SMT solving (CBMC/CaDiCaL backend) to verify properties hold for **all possible inputs** within defined bounds.

Proofs are embedded directly in production source modules under `#[cfg(kani)]` modules named `kani_proofs` or `verification`, ensuring they evolve alongside the code they verify.

## Verification Scope

The verification strategy focuses on five property categories:

| Category | What It Covers |
| :--- | :--- |
| **Bijectivity & Roundtrip** | Encoding/decoding, serialization/deserialization, and mapping functions are perfect inverses |
| **Arithmetic Safety** | Absence of overflow, underflow, division by zero, and wrap-around bugs |
| **Memory Safety** | Bounds checks, out-of-bounds access prevention, panic freedom |
| **Layout Correctness** | On-disk structures maintain required ordering, alignment, and non-overlap |
| **State Machine Invariants** | Valid transitions, consistency conditions, and protocol compliance |

## Proof Catalog by Module

The project maintains **186 Kani proof harnesses** (8 function contracts + 178 standard harnesses, including 5 compositional `#[kani::stub_verified]` proofs) across **37 core modules**. The counts below reflect the actual `kani::proof`, `kani::proof_for_contract`, and `kani::stub_verified` functions found in each source file.

### Filter Pipeline Correctness (`src/filters.rs` — 16 proofs)
The filter subsystem proves SIMD-friendly pre-compression transformations are correct:
- Delta encoding/decoding roundtrip for u16, u32, u64 elements (in-place and out-of-place)
- Byte shuffle and bit shuffle involution properties (T(T(x)) = x)
- Full pipeline roundtrip fidelity (Delta → Shuffle → unshuffle → undelta)
- Edge cases: wrapping arithmetic, zero typesize, unaligned tails
- Transpose operations as strict mathematical involutions (`proof_transpose_8x8_u64_involution`)
- Arbitrary symbolic typesize never panics (`proof_delta_arbitrary_typesize_panic_free`)

### Inode Pointer Validity (`src/inode.rs` — 14 proofs)
Logical-to-physical block mapping proofs:
- Complete coverage of all 262,144 logical block indices (`proof_block_path_roundtrip_all_indices`)
- 511-slot `OIND` indirect layout bijection with CRC32C trailer verification (`proof_block_path_511_and_indirect_trailer`)
- Exact invertibility: no two logical blocks map to same physical slot
- Tier boundary validation (direct/single/double/triple indirect transitions)
- Zero-initialization of new inodes and absence of dangling pointers
- `ChunkEntry` bitfield serialization roundtrip and field isolation
- State predicate mutual exclusivity (empty/compressed/raw)

### Inode On-Disk Format (`src/inode_format.rs` — 5 proofs)
256-byte inode record encoding proofs (format v2 through v5):
- v3 CRC32C encoding/decoding roundtrip with zeroed reserved tail
- v3 CRC32C detects any single-bit flip across flags and checksum fields
- v4 xattr_block CRC32C detection of single-bit flips
- v5 generation CRC32C detection of single-bit flips
- Legacy v2 decoding bounds, invalid file-type tags, and panic freedom

### Superblock Layout (`src/superblock.rs` — 12 proofs)
Layout ordering and geometry proofs:
- Correct block allocation sequencing: superblock < inode bitmap < data bitmap < inode table < data area
- Root inode fixed at block 0
- Minimum data block availability (≥1 data block)
- Proper inode count scaling for small vs large filesystems (256-byte records → 16,384 inodes max)
- Journaled layout non-overlapping with journal region
- Validation acceptance of well-formed superblocks
- Usable inode count always fits within table capacity
- In-place resize bounds soundness (`proof_in_place_resize_bounds_sound`)
- Header MAC validation policy for encrypted v3 layouts
- Block 0 extension regions non-overlapping and roundtrip

### Journal & WAL Correctness (`src/journal.rs` — 25 proofs)
Write-ahead log proofs:
- Ring buffer cursor arithmetic never leaves the ring (`proof_ring_cursor_advance_stays_in_ring`)
- CRC32C detects every single-bit flip (torn write detection)
- Frame length overflow rejection before out-of-bounds reads
- Metadata operation idempotency (SetInodeBitmap, SetDataBitmap, WriteBlockSlice, WriteInode, SetDataBitmapRange)
- Coalescing of adjacent same-polarity bitmap spans and contiguous block slices
- JournalState encode/decode bijection and corruption rejection
- MetadataOp encode/decode roundtrip with size agreement
- Epoch fencing: zombie frames rejected, legacy frame 0 replay allowed
- `should_replay_frame_epoch` function contract + compositional stub proof

### Bitmap Allocator Core (`src/bitmap.rs` — 11 proofs)
Foundational bit manipulation and scanning proofs:
- `set`/`clear` roundtrip and isolation (only target bit modified)
- `find_first_free` correctness: returns genuinely free bit, all preceding bits set
- Out-of-bounds `get()` returns false, never panics
- `find_contiguous_free` returns range where all bits genuinely free
- Wrap-around allocator scan soundness (`find_next_free_wrapped`) — Blueprint 1
- `count_ones_bounded` matches byte-by-byte reference across word boundaries and partial tails
- `find_last_set_in_range` exact highest set bit across 64-bit word boundaries
- Bounded wrap limit equivalence to full scan + filter
- Function contract for `find_next_free_bounded` + compositional stub proof

### Directory & On-Disk Structures (`src/directory.rs` — 11 proofs)
Directory block encoding and lookup:
- Directory entry encode/decode roundtrip with SIV-encrypted filenames
- Hash filter soundness: no false negatives, false positives bounded
- CRC32C trailer detects corruption (`ODIR` magic)
- Hash lookup matches plain linear search
- Directory block count arithmetic and boundary conditions
- Parent/child relationship preservation under concurrent modification
- Hash collision handling with symbolic sibling keys

### Disk Core Operations (`src/disk.rs` — 17 proofs)
Core read/write path and block management:
- Block ID to byte offset translation with bounds checking
- Inode table offset computation and OOB prevention
- File size truncation arithmetic with overflow guards
- Chunked 64KB read/write offset/slicing soundness
- Multi-chunk write partitioning with CRC boundaries
- Read-ahead and extent iteration invariants
- Memmove overlap safety for block copies
- Chunk metadata roundtrip and partial-chunk handling
- SEEK_DATA/SEEK_HOLE extent navigation
- Compression level and dictionary parameter validation

### Disk Resize & Auto-Grow (`src/disk/resize.rs` — 5 proofs)
In-place filesystem growth:
- Resize bounds soundness (new geometry fits within image)
- Bitmap expansion preserves existing allocation state
- Inode table relocation without data loss
- Journal region repositioning safety
- Minimum size thresholds for valid resize

### Disk Write Batching (`src/disk/batch.rs` — 2 proofs)
- WriteBatch chunking arithmetic and coalescing
- Flush ordering and atomicity guarantees

### Disk Caches (`src/disk/caches.rs` — 1 proof)
- Sharded directory cache index bounds and promotion logic

### Disk Transfer & Splice (`src/disk/transfer.rs` — 9 proofs)
Zero-copy transfer and splice operations:
- Extent coalescing across chunk boundaries
- Splice gate arithmetic with bounds
- Transfer chunking with alignment preservation

### Disk Maintenance (`src/disk/maintenance.rs` — 1 proof)
- Fragmentation scan state machine correctness

### Columnar Storage (`src/columnar.rs` — 5 proofs)
Columnar zone-map and metadata:
- ZoneMap min/max pruning invariants
- Header/footer CRC32C decode/encode bijection
- Function contracts for `ColumnarHeader::decode_raw` and `ColumnarFooter::decode_raw`
- Compositional proof with stub-verified header/footer decoders

### Extended Attributes (`src/xattr.rs` — 2 proofs)
- xattr block header magic/version/payload bounds
- Entry existence and value length validation

### Metrics & Latency Histograms (`src/metrics.rs` — 2 proofs)
- Histogram bucket bounds and accumulation arithmetic
- Atomic counter overflow prevention

### Encryption & Keyslots (`src/encryption.rs`, `src/keyslot.rs` — 6 proofs)
- Key derivation deterministic roundtrip
- SIV nonce construction with parent_inode binding
- AEAD tag verification and decryption correctness
- Keyslot header parsing and payload bounds
- Salt/KID/digest isolation

### KV Store Layer (`src/kv/bloom.rs`, `src/kv/sst.rs`, `src/kv/wal.rs`, `src/kv/mod.rs` — 11 proofs)
- Bloom filter false-positive rate bounds
- SST prefix restart parsing safety
- WAL epoch fencing and frame ordering
- MVCC snapshot isolation invariants

### Storage Backend (`src/storage.rs` — 8 proofs)
- WAL frame coalescing logic
- Sync strategy selection (Linux vs macOS)
- Dirty bit range tracking and coalescing
- Block device read/write bounds

### I/O Engine & Async (`src/io_engine.rs` — 3 proofs)
- Async read extent merging
- Cache eligibility for small reads
- Completion ordering guarantees

### Auto-Defragmentation (`src/auto_defrag.rs` — 1 proof)
- Defragmentation threshold and candidate selection arithmetic

### IPC & FFI (`src/ipc.rs`, `src/ffi.rs` — 6 proofs)
- IPC frame length validation and overflow rejection
- FFI version handshake compatibility
- FFI configuration bounds and flag validation

### FUSE & NFS Protocol (`src/fuse.rs`, `src/nfs.rs` — 7 proofs)
- FUSE inode lookup and name bounds
- NFS XDR padding and framing correctness
- NFS filehandle roundtrip encoding
- AUTH_SYS parsing and UID gate

### ZSTD Compression Pool (`src/zstd_pool.rs` — 1 proof)
- Worker pool exact wakeup liveness

## Proof Structure and Patterns

### Standard Proof Harness
```rust
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_name() {
        let input: Type = kani::any();
        kani::assume(input satisfies_domain_constraints);
        
        let result = function_under_test(input);
        assert!(property_holds(result));
        
        kani::cover!(specific_branch_reached);
    }
}
```

### Function Contract (Modular Verification)
```rust
#[kani::proof_for_contract(Module::function_name)]
fn contract_function_name() {
    let input: Type = kani::any();
    kani::assume(precondition(input));
    
    let result = Module::function_name(input);
    kani::ensures(|res| postcondition(res));
}
```

### Compositional Proof (Stub-Verified)
```rust
#[kani::proof]
#[kani::stub_verified(Module::verified_function)]
fn proof_compositional_caller() {
    // Caller verified assuming callee meets its contract
    let result = Module::verified_function(input);
    kani::cover!(branch_reached_via_stub);
}
```

Key Kani primitives used:
- `kani::any()` — symbolic non-deterministic input
- `kani::assume()` — restrict symbolic state to valid domain
- `kani::cover!()` — track branch coverage goals
- `#[kani::unwind(N)]` — bound loop unwinding for termination
- `#[kani::proof_for_contract]` — declare function contract
- `#[kani::stub_verified]` — compositional verification using verified callee
- `kani::ensures` / `kani::requires` — pre/post condition attributes

## Running Proofs

### Execute All Proofs (Parallel)
```bash
cargo kani --lib -j 8 --output-format=terse
```

### Execute Individual Harness
```bash
cargo kani --lib --harness proof_block_path_roundtrip_all_indices --enable-unstable
cargo kani --lib --harness proof_inode_v3_crc32c_detects_any_single_bit_flip --enable-unstable
cargo kani --lib --harness proof_in_place_resize_bounds_sound --enable-unstable
cargo kani --lib --harness proof_chunk_entry_roundtrip_all --enable-unstable
cargo kani --lib --harness proof_ring_cursor_advance_stays_in_ring --enable-unstable
```

### CI Integration
The `--output-format=terse` flag produces machine-parseable output suitable for CI pipelines. The `-j 8` flag runs up to 8 proofs in parallel. Use `--enable-unstable` for harnesses requiring unstable Kani features (contracts, stubs).

## Proof Maintenance

### Adding New Proofs
1. Add `#[cfg(kani)] mod kani_proofs { ... }` module in the source file
2. Write `#[kani::proof]` functions with `kani::any()` inputs and `kani::assume()` constraints
3. Use `kani::cover!()` for each branch you want to confirm reachable
4. Add `#[kani::unwind(N)]` for loops (estimate iterations × 2)
5. Run `cargo kani --lib --harness <name>` to verify locally

### Interpreting Results
- **SUCCESS** — property holds for all inputs within bounds
- **FAILURE** — counterexample found; examine trace for violated assertion
- **UNWINDING_ASSERTION** — increase `#[kani::unwind(N)]` bound
- **OUT_OF_MEMORY** — reduce symbolic state space or add assumptions

### Proof Evolution
When modifying verified code:
1. Run affected harnesses to detect contract violations
2. Update assumptions if domain constraints changed
3. Add `kani::cover!()` for new branches
4. Consider function contracts for reusable components
5. Use compositional proofs to limit re-verification scope

## Related Pages

- [Block Allocation & Bitmap Allocator](../architecture/block_allocation.md) — bitmap allocator verified by `src/bitmap.rs` proofs
- [Inodes & Directories](../architecture/inode_and_directory.md) — inode layout and BlockPath verified by `src/inode.rs` and `src/inode_format.rs` proofs
- [Testing & Verification](../operations/testing_and_verification.md) — multi-tier verification strategy overview
