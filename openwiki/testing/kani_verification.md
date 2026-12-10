---
type: concept
title: Kani Formal Verification
description: AWS Kani Rust Verifier is used to mathematically prove safety and correctness properties across the entire input space for core OIFS components, with 154 formal proofs of bijectivity, arithmetic safety, layout validity, and filter roundtrip fidelity across 27 modules.
tags: [formal-verification, kani, safety-properties, bijectivity, smt-solving, model-checking]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-478599bafaa2666d34684cda
    resource: repo://docs/formal_verification/README.md
  - id: openwiki-source-57692e9ab78d05d0aeba3e7c
    resource: repo://src/allocator.rs
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-69dc9c7ca45b38a30db2f06f
    resource: repo://src/bitmap.rs
  - id: openwiki-source-577ab4c8720ea065ae15ce27
    resource: repo://src/directory.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-c91c74d83af85a9fc32352c6
    resource: repo://src/disk/batch.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-7d8517379a7d69084d77cf05
    resource: repo://src/disk/resize.rs
  - id: openwiki-source-815458f7d1f1606424d91844
    resource: repo://src/disk/transfer.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-c9e5b32aad7cafdb095c81a4
    resource: repo://src/ffi.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-e3c399d7c7c16fff21ed2fd0
    resource: repo://src/inode_format.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-ea9e30b0c99ad48bf309d4ab
    resource: repo://src/io_engine.rs
  - id: openwiki-source-ef0afc6eaf5c925c9975314d
    resource: repo://src/ipc.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-32f1512ef9415ecb8e7277f7
    resource: repo://src/keyslot.rs
  - id: openwiki-source-ede3252abcfd488b7c655b72
    resource: repo://src/kv/bloom.rs
  - id: openwiki-source-70826c5a0ad7cadb0e98d2b1
    resource: repo://src/kv/sst.rs
  - id: openwiki-source-439cd724b8176877ef980376
    resource: repo://src/kv/wal.rs
  - id: openwiki-source-3631336be3d6ebf7c8d4dd97
    resource: repo://src/nfs.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
  - id: openwiki-source-cf4646d1b98d2e5c392cf784
    resource: repo://src/zstd_pool.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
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

The project maintains **154 Kani proof harnesses** across 27 core modules. The counts below reflect the actual `#[kani::proof]` functions found in each source file.

### Filter Pipeline Correctness (`src/filters.rs` — 16 proofs)
The filter subsystem proves SIMD-friendly pre-compression transformations are correct:
- Delta encoding/decoding roundtrip for u16, u32, u64 elements (in-place and out-of-place)
- Byte shuffle and bit shuffle involution properties (T(T(x)) = x)
- Full pipeline roundtrip fidelity (Delta → Shuffle → unshuffle → undelta)
- Edge cases: wrapping arithmetic, zero typesize, unaligned tails
- Transpose operations as strict mathematical involutions (`proof_transpose_8x8_u64_involution`)
- Arbitrary symbolic typesize never panics (`proof_delta_arbitrary_typesize_panic_free`)

### Inode Pointer Validity (`src/inode.rs` — 9 proofs)
Logical-to-physical block mapping proofs:
- Complete coverage of all 262,144 logical block indices (`proof_block_path_roundtrip_all_indices`)
- Exact invertibility: no two logical blocks map to same physical slot
- Tier boundary validation (direct/single/double/triple indirect transitions)
- Zero-initialization of new inodes and absence of dangling pointers
- `ChunkEntry` bitfield serialization roundtrip and field isolation
- State predicate mutual exclusivity (empty/compressed/raw)

### Superblock Layout (`src/superblock.rs` — 11 proofs)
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

### Journal & WAL Correctness (`src/journal.rs` — 22 proofs)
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

### Block Allocator (`src/allocator.rs` — 5 proofs)
- Allocation returns block ID ≥ start_block_offset and within bitmap range
- Allocate/free roundtrip makes block re-allocatable
- Consecutive allocations never return same block
- Exhaustion behavior (returns NoSpace error)
- Freeing below offset is safe (no side effects)

### Bitmap Operations (`src/bitmap.rs` — 7 proofs)
- Set/clear roundtrip and bit isolation
- `find_first_free` returns genuinely free bit with all prior bits set
- Out-of-bounds `get()` returns false (no panic)
- `find_contiguous_free` returns range where all bits are genuinely free
- Wrap-around allocator scan soundness (Blueprint 1)
- `count_ones_bounded` matches naive byte-by-byte + tail bit reference

### Directory Operations (`src/directory.rs` — 10 proofs)
- `find_entry_in_block` soundness: strictly finds serialized entry with matching name
- Mismatched name correctly returns `None`
- `find_insert_offset_in_block` identifies correct offset after entry
- Insert offset never exceeds slice bounds
- Lookups never panic on arbitrary/corrupt block content
- Hash filter never introduces false negatives (soundness)
- Filtered lookup equivalent to plain lookup when hashes match
- Directory block count sizing is legacy-compatible and exact ceiling
- SipHash implementation panic-free for empty, short, and multi-chunk inputs
- `ParentIndex` fast-slot packing/matching, owner-checked deletion, epoch-gated stale rejection

### Disk Core (`src/disk.rs` — 16 proofs)
- Durability mode soundness and range-based consistency
- `get_block` checked arithmetic prevents wrap-around
- Inode byte range checked bounds
- `write_from_start` size invariant
- `clamp_slice_range` soundness
- Chunked 64K offset and slicing soundness
- Sharded directory cache Fibonacci index in-bounds and bijective
- Indirect hole skip conservation
- Contiguous mmap run coalescing soundness
- Seekable truncate incremental compressed size conservation
- File read handle mmap slice bounds soundness
- Single block pin range bounds
- Read-only mount drop and OpenMode invariants
- Compression dictionary/threshold policy soundness
- Range coalescing invariants

### Disk Resize (`src/disk/resize.rs` — 5 proofs)
- Auto-grow target monotonic and capped
- Vacuum target blocks sound and no overflow
- Auto-grow expansion targets sound
- Relayout copy run coalescing conservation
- Auto-grow arbitrary float and disabled safe

### Disk Batch (`src/disk/batch.rs` — 2 proofs)
- Batch WAL chunking bounds and conservation
- Batch WAL byte estimate monotone and no overflow

### Disk Caches (`src/disk/caches.rs` — 1 proof)
- Cache padded and shard indices in bounds

### Disk Maintenance (`src/disk/maintenance.rs` — 1 proof)
- Paged bitmap policy and frag scan equivalence

### Disk Transfer (`src/disk/transfer.rs` — 9 proofs)
- Transfer fast path gate soundness
- Transfer tier combine monotone
- Transfer chunk rebase and errno classification
- Transfer extent coalescing conservation
- Splice alignment partition
- Chunk table shift bijectivity
- Punch hole zeroed reuse equivalence
- Can splice fast path soundness
- Dicts compatible gate soundness

### Encryption (`src/encryption.rs` — 3 proofs)
- AAD domain separation and filename AAD layout
- Constant-time slice equivalence and bounds
- Encryption cipher roundtrip and v3 filename nonce injectivity

### FFI (`src/ffi.rs` — 3 proofs)
- OIFS check version policy soundness
- Policy to compression mode total and panic-free
- FFI resize and autogrow conversions total

### FUSE (`src/fuse.rs` — 3 proofs)
- FUSE nodeid/inode bijection and root mapping
- FUSE dirent align and record bounds
- FUSE frame header parse no panic and bounds

### Inode Format (`src/inode_format.rs` — 3 proofs)
- Inode v3 encode/decode roundtrip
- Inode v3 CRC32C detects any single-bit flip
- Inode decode v2 bounds legacy and panic-free

### I/O Engine (`src/io_engine.rs` — 3 proofs)
- Extent push preserves coverage
- I/O backend from u8 soundness
- io_uring cache eligibility bounds

### IPC (`src/ipc.rs` — 3 proofs)
- Frame length validation soundness
- Zero-length frame is valid
- Frame shrink threshold avoids megabyte thrash

### Keyslot (`src/keyslot.rs` — 3 proofs)
- Argon2 parameters validation bounds
- Keyslot header and TLV bounds panic-free
- Keyslot slot AAD domain separation and injectivity

### KV Bloom Filter (`src/kv/bloom.rs` — 2 proofs)
- Bloom filter no false negatives
- Bloom filter decode panic-free

### KV SST (`src/kv/sst.rs` — 3 proofs)
- SST block roundtrip and search
- SST block parser panic-free
- Fence binary search soundness

### KV WAL (`src/kv/wal.rs` — 1 proof)
- WAL and manifest decode panic-free

### NFS (`src/nfs.rs` — 4 proofs)
- NFSv3 procedure encoding/decoding bijection
- File handle validity and bounds

### Storage (`src/storage.rs` — 7 proofs)
- Journal append coalesce bounds and safety
- File I/O range sync strategy invariants
- Bitmap slice mut set dirty bits coverage and bounds
- Coalesce dirty byte spans invariants
- Storage cache shard index bounds and mixing
- Data page cache blocks per shard clamping and no overflow
- Read-only storage access invariants

### Auto Defrag (`src/auto_defrag.rs` — 1 proof)
- Defragmentation scheduling invariants (sanitized config always valid)

### Zstd Pool (`src/zstd_pool.rs` — 1 proof)
- Compression context pool thread safety (padded and shard indices in bounds)

## Embedded Proof Structure

Each proof harness follows a consistent pattern embedded in the production module:

```rust
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_property_name() {
        // 1. Create symbolic inputs with kani::any()
        let input: Type = kani::any();
        
        // 2. Constrain domain with kani::assume()
        kani::assume(input.in_valid_range());
        
        // 3. Execute the function under verification
        let result = function_under_test(input);
        
        // 4. Assert the property holds for ALL inputs
        assert!(property_holds(&result));
        
        // 5. Track branch coverage with kani::cover!()
        kani::cover!(specific_case, "description");
    }
}
```

Key Kani primitives used:
- **`kani::any()`** — Generates unconstrained symbolic values for exhaustive exploration
- **`kani::assume()`** — Restricts the symbolic state space to valid domain inputs
- **`kani::cover!()`** — Marks specific execution paths to verify they are reachable
- **`#[kani::unwind(N)]`** — Bounds loop unrolling for termination guarantees

### Common Assumption Patterns

```rust
// Bounded symbolic integers
let offset: u64 = kani::any();
kani::assume(offset < 1024);  // Constrain to tractable range for CBMC

// Boolean choice for branch coverage
let allocated: bool = kani::any();

// Enumerated variants
let variant: u8 = kani::any();
kani::assume(variant < 3);

// Array initialization with symbolic bytes
let mut data = [0u8; 16];
for i in 0..16 {
    data[i] = kani::any();
}
```

### Common Assertion Patterns

```rust
// Bijectivity / roundtrip
assert_eq!(decode(encode(x)), x);

// Invertibility (no two inputs map to same output)
assert!(a != b, "distinct inputs must produce distinct outputs");

// Bounds safety
assert!(result < capacity, "result must be within capacity");
assert!(index < MAX_LOGICAL_BLOCKS, "index within bounds");

// State invariants
assert!(used < ring, "used bytes must be less than ring capacity");
assert_ne!(head, tail, "ring must not appear empty after append");

// Idempotency
let once = state;
apply_op(&mut state, op);
assert_eq!(state, once, "re-application must be identical");

// Corruption rejection
assert_eq!(decode(corrupted), None, "corrupted input must be rejected");
```

## Running Proofs

Execute the full Kani proof suite:

```bash
# Run all proofs in parallel (8 jobs, terse output)
cargo kani --lib -j 8 --output-format=terse

# Run individual harnesses by name
cargo kani --lib --harness proof_inode_v3_crc32c_detects_any_single_bit_flip --enable-unstable
cargo kani --lib --harness proof_in_place_resize_bounds_sound --enable-unstable
cargo kani --lib --harness proof_chunked_64k_offset_and_slicing_soundness --enable-unstable
cargo kani --lib --harness proof_chunk_entry_roundtrip_all --enable-unstable
cargo kani --lib --harness proof_block_path_roundtrip_all_indices --enable-unstable
```

The `--enable-unstable` flag is required for certain Kani features like `kani::cover!` and precise loop unwinding control.

## Verification Philosophy

Kani proofs complement rather than replace other verification tiers:

| Tier | Methodology | Target |
| :--- | :--- | :--- |
| **Language** | Rust type system (RustBelt) | Data-race freedom, memory safety in safe Rust |
| **Concurrency** | Shuttle bounded model checking (DPOR) | Thread interleavings, mutual exclusion |
| **Symbolic SMT** | **AWS Kani (CBMC/CaDiCaL)** | **Exhaustive symbolic verification of arithmetic, layout, bijection, and state machine invariants** |
| **Protocol** | TLA+ specification & TLC model checker | Linearizability of COW extent pointer swapping |

Kani's strength is proving **universal properties** ("for all inputs, property P holds") rather than existential ones ("there exists an input where P fails"). This makes it ideal for verifying the mathematical invariants that underlie filesystem correctness.
