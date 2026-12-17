---
type: concept
title: Kani Formal Verification
description: AWS Kani Rust Verifier is used to mathematically prove safety and correctness properties across the entire input space for core OIFS components, with formal proofs of bijectivity, arithmetic safety, layout validity, and filter roundtrip fidelity across 29 modules.
tags: [formal-verification, kani, safety-properties, bijectivity, smt-solving, model-checking]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
---

# Kani Formal Verification

OIFS integrates the **AWS Kani Rust Verifier** to provide machine-checked mathematical proofs of critical safety and correctness properties. Unlike empirical testing that checks specific concrete inputs, Kani uses symbolic execution and SAT/SMT solving to verify properties hold for **all possible inputs** within defined bounds.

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

The project maintains **172 Kani proof harnesses** across **29 core modules**. The counts below reflect the actual `#[kani::proof]` functions found in each source file.

### Filter Pipeline Correctness (`src/filters.rs` — 16 proofs)
The filter subsystem proves SIMD-friendly pre-compression transformations are correct:
- Delta encoding/decoding roundtrip for u16, u32, u64 elements (in-place and out-of-place)
- Byte shuffle and bit shuffle involution properties (T(T(x)) = x)
- Full pipeline roundtrip fidelity (Delta → Shuffle → unshuffle → undelta)
- Edge cases: wrapping arithmetic, zero typesize, unaligned tails
- Transpose operations as strict mathematical involutions (`proof_transpose_8x8_u64_involution`)
- Arbitrary symbolic typesize never panics (`proof_delta_arbitrary_typesize_panic_free`)

### Inode Pointer Validity (`src/inode.rs` — 10 proofs)
Logical-to-physical block mapping proofs:
- Complete coverage of all 262,144 logical block indices (`proof_block_path_roundtrip_all_indices`)
- Exact invertibility: no two logical blocks map to same physical slot
- Tier boundary validation (direct/single/double/triple indirect transitions)
- Zero-initialization of new inodes and absence of dangling pointers
- `ChunkEntry` bitfield serialization roundtrip and field isolation
- State predicate mutual exclusivity (empty/compressed/raw)

### Inode On-Disk Format (`src/inode_format.rs` — 5 proofs)
256-byte inode record encoding proofs:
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

### Journal & WAL Correctness (`src/journal.rs` — 23 proofs)
Write-ahead log proofs:
- Ring buffer cursor arithmetic never leaves the ring (`proof_ring_cursor_advance_stays_in_ring`)
- CRC32C detects every single-bit flip (torn write detection)
- Frame length overflow rejection before out-of-bounds reads
- Metadata operation idempotency (SetInodeBitmap, SetDataBitmap, WriteBlockSlice, WriteInode, SetDataBitmapRange)
- Coalescing of adjacent same-polarity bitmap spans and contiguous block slices
- JournalState encode/decode bijection and corruption rejection
- MetadataOp encode/decode roundtrip with size agreement
- Checkpoint empties ring; append state-transition invariants
- `used()` calculation invariants under all head/tail configurations
- Ring append bounds guarantee (wrapping slice indexing never exceeds capacity)
- Coalesce intervals equivalence to sequential replay
- Fenced WAL frame epoch filtering and roundtrip

### Block Allocator (`src/allocator.rs` — 5 proofs)
- Allocation returns block ID ≥ start_block_offset and within bitmap range
- Allocate/free roundtrip makes block re-allocatable
- Consecutive allocations never return same block
- Exhaustion behavior returns NoSpace error
- Free below offset is safe (no side effects)

### Bitmap Operations (`src/bitmap.rs` — 9 proofs)
Core bitmap primitive proofs:
- Set/clear roundtrip restores original bit state
- Set isolation (only target bit modified)
- `find_first_free` returns genuinely free bit with all prior bits set
- Out-of-bounds get() returns false (no panic)
- `find_contiguous_free` returns range of genuinely free bits
- Wrap-around allocator scan soundness (Blueprint 1)
- `count_ones_bounded` matches naive reference across word boundaries
- `find_last_set_in_range` finds exact highest set bit
- Bounded wrap limit equivalence to old wrap behavior

### Directory Operations (`src/directory.rs` — 11 proofs)
Directory block and lookup proofs:
- `find_entry_in_block` soundness and mismatch handling
- `find_insert_offset_in_block` correctness and bounds
- Lookups never panic on arbitrary corrupt blocks
- Hash filter soundness (no false negatives)
- Filtered lookup equivalence to plain lookup
- Directory block count ceiling calculation
- SipHash `hash_filename` panic freedom
- ParentIndex fast-slot collision and stale-epoch safety
- ODIR directory-block trailer isolation, cross-magic rejection, and bit-flip detection

### Disk Core & Caches (`src/disk.rs` — 17 proofs)
- DurabilityMode enum soundness and range-based consistency
- Block arithmetic overflow prevention
- Inode byte-range checked bounds
- Write from start size invariant
- Clamp slice range soundness
- 64K chunked offset and slicing soundness
- Sharded directory cache Fibonacci index bounds and bijectivity
- Indirect hole skip conservation
- Contiguous mmap run coalescing soundness
- Seekable truncate compressed size conservation
- File read handle mmap slice bounds
- Single block pin range bounds
- Read-only mount drop and OpenMode invariants
- Should-compress payload dictionary and threshold
- Coalesce ranges with gap invariants
- SEEK_DATA/SEEK_HOLE POSIX invariants

### Disk Batch & Transfer (`src/disk/batch.rs`, `src/disk/transfer.rs` — 11 proofs)
- Batch WAL chunking bounds and conservation
- Batch WAL byte estimate monotonicity and no overflow
- Transfer fast-path gate soundness
- Transfer tier combine monotonicity
- Transfer chunk rebase and errno classification
- Transfer extent coalescing conservation
- Splice alignment partition
- Chunk table shift bijectivity
- Punch hole zeroed reuse equivalence
- Can-splice fast-path soundness
- Dictionary compatibility gate soundness

### Disk Resize & Maintenance (`src/disk/resize.rs`, `src/disk/maintenance.rs` — 6 proofs)
- Auto-grow target monotonic and capped
- Vacuum target blocks sound and no overflow
- Auto-grow expansion targets sound
- Relayout copy run coalescing conservation
- Auto-grow arbitrary float and disabled safe
- Paged bitmap policy and frag scan equivalence

### Disk Caches (`src/disk/caches.rs` — 1 proof)
- Cache padded and shard indices in bounds

### Encryption (`src/encryption.rs` — 3 proofs)
- AAD domain separation and filename AAD layout
- Constant-time equality slice equivalence and bounds
- Encryption cipher roundtrip and v3 filename nonce injectivity

### FFI (`src/ffi.rs` — 3 proofs)
- OIFS check version policy soundness
- Policy to compression mode total and panic-free
- FFI resize and autogrow conversions total

### FUSE (`src/fuse.rs` — 3 proofs)
- FUSE nodeid-inode bijection and root mapping
- FUSE dirent align and record bounds
- FUSE frame header parse no panic and bounds

### I/O Engine (`src/io_engine.rs` — 3 proofs)
- Extent push preserves coverage
- IO backend from u8 soundness
- IO uring cache eligibility bounds

### IPC (`src/ipc.rs` — 3 proofs)
- Frame length validation soundness
- Zero length frame is valid
- Frame shrink threshold avoids megabyte thrash

### Keyslot (`src/keyslot.rs` — 3 proofs)
- Argon2 params validation bounds
- Keyslot header and TLV bounds panic-free
- Keyslot slot AAD domain separation and injectivity

### Columnar (`src/columnar.rs` — 2 proofs)
- ZoneMap pruning soundness
- Columnar header and footer parser panic-free

### Key-Value Store (`src/kv/bloom.rs`, `src/kv/mod.rs`, `src/kv/sst.rs`, `src/kv/wal.rs` — 9 proofs)
- MVCC snapshot stripe retention and overlap selection
- SST v2 header and parser panic-free
- SST v2 prefix restart roundtrip and panic-free
- Bloom filter proofs
- WAL proofs

### Metrics (`src/metrics.rs` — 2 proofs)
- Latency bucket bounds and monotonicity
- Latency quantiles monotonic and bounded

### NFS (`src/nfs.rs` — 4 proofs)
NFS protocol proofs

### Storage (`src/storage.rs` — 8 proofs)
- Journal append coalesce bounds and safety
- File I/O range sync strategy invariants
- Bitmap slice mut set dirty bits coverage and bounds
- Coalesce dirty byte spans invariants
- Storage cache shard index bounds and mixing
- Data page cache blocks per shard clamping and no overflow
- Read-only storage access invariants
- Fault injector schedule exact and bounded

### xattr (`src/xattr.rs` — 2 proofs)
- Plain payload length bound check
- Set request semantics

### zstd Pool (`src/zstd_pool.rs` — 1 proof)
Zstd compression pool proofs

### Auto Defrag (`src/auto_defrag.rs` — 1 proof)
- Sanitized config is always valid

## Running Proofs

### Execute All Proofs (Parallel)
```bash
cargo kani --lib -j 8 --output-format=terse
```
This runs all 172 proofs in parallel using 8 threads with terse output, suitable for CI.

### Execute a Single Harness
```bash
# Run a specific proof by name
cargo kani --lib --harness proof_block_path_roundtrip_all_indices --enable-unstable
cargo kani --lib --harness proof_inode_v3_crc32c_detects_any_single_bit_flip --enable-unstable
cargo kani --lib --harness proof_ring_cursor_advance_stays_in_ring --enable-unstable
cargo kani --lib --harness proof_chunked_64k_offset_and_slicing_soundness --enable-unstable
cargo kani --lib --harness proof_chunk_entry_roundtrip_all --enable-unstable
```

The `--enable-unstable` flag is required for certain Kani features like `kani::cover!`.

### Proof Maintenance

**When to add or update harnesses:**

1. **New public API with safety invariants** — Any new function that performs arithmetic, indexing, or state transitions should have a proof covering its contract.
2. **Modified encoding/decoding logic** — Changes to serialization, CRC computation, or bitfield packing require updated roundtrip and corruption-detection proofs.
3. **New on-disk layout versions** — Each format version (v3, v4, v5, etc.) needs its own CRC32C bit-flip detection proof.
4. **Modified allocator or bitmap logic** — Changes to allocation order, coalescing, or wrap-around behavior need corresponding proofs.
5. **New metadata operations** — Every `MetadataOp` variant must have an idempotence proof in `journal.rs`.
6. **Modified directory or inode pointer logic** — Changes to `BlockPath`, `ChunkEntry`, or directory entry encoding require updated bijection and bounds proofs.
7. **New filter pipeline stages** — Each new filter transform needs roundtrip, involution, and edge-case proofs.

**Proof naming convention:** Use descriptive names following the pattern `proof_<component>_<property>` (e.g., `proof_block_path_tier_boundaries`, `proof_delta_roundtrip_u64`). Include the specific property being verified.

**Unwind hints:** Add `#[kani::unwind(N)]` when Kani's default unwinding (12) is insufficient for loops with symbolic bounds. The value should be the maximum loop iterations plus a small margin.

**Coverage tracking:** Use `kani::cover!(condition, "description")` to verify that important branches are actually exercised by the symbolic execution, preventing vacuous proofs.

## Proof Categories Summary

| Category | Modules | Key Properties Verified |
| :--- | :--- | :--- |
| **Layout Correctness** | superblock, inode_format, directory, journal | Ordering, alignment, non-overlap, CRC trailers |
| **Arithmetic Safety** | allocator, bitmap, disk, journal, filters | Overflow/underflow, division by zero, wrap-around |
| **Bijectivity** | inode (BlockPath), directory (ParentIndex), disk (transfer), filters | Exact invertibility, roundtrip fidelity, no collisions |
| **WAL Correctness** | journal, storage | Frame CRC, replay idempotence, ring invariants, checkpoint monotonicity |
| **Directory Operations** | directory | SipHash, multi-block, trailer isolation, epoch safety |
| **Allocator Invariants** | allocator, bitmap | Allocation bounds, roundtrip, uniqueness, exhaustion |
| **Resize & Maintenance** | disk/resize, disk/maintenance | Auto-grow/vacuum bounds, coalescing conservation |
| **Cache & Transfer** | disk/caches, disk/transfer | Bounds, bijectivity, splice/punch hole equivalence |
| **Encryption & Keyslot** | encryption, keyslot | AAD domain separation, nonce injectivity, cipher roundtrip |
| **Protocol** | fuse, nfs, ipc | Frame parsing, nodeid bijection, header bounds |
| **KV & Columnar** | kv/*, columnar | MVCC snapshots, SST parsing, ZoneMap pruning |
