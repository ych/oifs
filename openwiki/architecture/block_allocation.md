---
type: architecture
title: Block Allocation & Bitmap Allocator
description: Documents the on-disk block bitmap layout, allocation algorithms, free-space tracking, and allocator invariants used by the bitmap allocator.
tags: [allocation, bitmap, v3-layout, alloc-sim, contiguous, journaling, storage]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-f980f3a32d5e0c60e648cf78
    resource: repo://crates/oifs-verified-bitmap/src/lib.rs
  - id: openwiki-source-57692e9ab78d05d0aeba3e7c
    resource: repo://src/allocator.rs
  - id: openwiki-source-69dc9c7ca45b38a30db2f06f
    resource: repo://src/bitmap.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-01ceb1b2a92015c2306721dc
    resource: repo://src/disk/chunked.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

## Responsibility and Ownership

Block and inode allocation is centralized in `SimpleBlockAllocator` (`src/allocator.rs`) operating on 4 KB bitmap slices. The `DiskManagerInner` (`src/disk.rs`) owns the actual bitmap slices in the mmapped image (or in-memory mirrors under `FileIo` mode) and drives allocation through cached search hints stored in `free_block_hint` and `free_inode_hint`. Every allocation, deallocation, directory write, and indirect-block expansion on the write path goes through this machinery, so it is the single authority over which physical blocks are free or in use.

For journaled images, allocation is first simulated against in-memory bitmap copies via `AllocSim` (`src/journal.rs`) before any on-disk metadata is mutated. `AllocSim` mirrors `SimpleBlockAllocator` semantics exactly (same hint handling, same "first free bit at or after hint" rule), so the IDs it predicts are the IDs the real allocator will hand out when the transaction is applied.

## On-Disk Bitmap Representation (v3 Multi-Block Layout)

A bitmap is a flat bit array stored in one or more 4 KB blocks. Bit `0` means free and bit `1` means allocated. `SuperBlock` (`src/superblock.rs`) records where each bitmap lives and how many blocks each spans:

- Inode bitmap starts at `inode_bitmap_block` (block 1 in legacy layout; spans `inode_bitmap_blocks()` blocks in v3), tracking inodes from ID 0.
- Data bitmap starts at `data_bitmap_block` (block 2 in legacy; spans `data_bitmap_blocks()` blocks in v3), tracking data blocks starting at `data_block_start`.

The v3 layout computes `inode_bitmap_blocks = inode_count.div_ceil(BITMAP_BLOCK_BITS).max(1)` and `data_bitmap_blocks` derived from the recorded `data_block_start` and `inode_table_block` offsets. `BITMAP_BLOCK_BITS = BLOCK_SIZE * 8 = 32768` (4 KB × 8). Bit index mapping: for the data bitmap, the bit index for a given `block_id` is `block_id - data_block_start`. The inode bitmap uses a direct 0-based index (inode ID == bit index).

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 13: ...[inode_bitmap_blocks() = ceil(inode_coun Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    subgraph SB [SuperBlock Layout Fields]
        IB[inode_bitmap_block = 1]
        DB[data_bitmap_block]
        ITB[inode_table_block]
        DBS[data_block_start]
        IC[inode_count]
        BC[block_count]
        FV[format_version >= 3]
    end

    subgraph VB [v3 Derived Spans]
        IB_B[inode_bitmap_blocks() = ceil(inode_count / 32768)]
        DB_B[data_bitmap_blocks() = ceil((block_count - data_block_start) / 32768)]
        JB[journal_reserved_blocks (0 or 32)]
    end

    subgraph L [On-Disk Region Order]
        B0[Block 0: SuperBlock]
        B1[Block 1: Inode Bitmap (IB_B blocks)]
        B2[Data Bitmap (DB_B blocks)]
        BJ[Journal (JB blocks, optional)]
        B3[Inode Table]
        B4[Data Area (starts at data_block_start)]
    end

    IB --> IB_B
    DB --> DB_B
    FV -.->|enables| VB
    IB_B -.->|starts at| B1
    DB_B -.->|starts at| B2
    JB -.->|sits between| B2 -.-> B3
    DBS -.->|==| B4
    ITB -.->|==| B3

    classDef layout fill:#f9f,stroke:#333;
    class L layout;
```

**Caption:** On-disk v3 bitmap layout. The journal region (if present) sits between the data bitmap and the inode table. Bitmap block counts are derived from `inode_count` and `data_block_start`.

Two views wrap the raw bytes:

- `BitmapRef` (`src/bitmap.rs`) — read-only view used for analysis, scanning, and fsck. All search operations delegate to the `oifs-verified-bitmap` crate which is formally verified with Verus.
- `Bitmap` (`src/bitmap.rs`) — mutable view that forwards `set`/`clear` and delegates search helpers to a `BitmapRef`.

Under `StorageMode::FileIo`, the on-disk bitmaps are mirrored in memory (`FileBacking.inode_bitmap` / `data_bitmap` in `src/storage.rs`). Mutable access is provided through `BitmapSliceMut` (see below).

## 64-Bit Word Scanning and Hardware `tzcnt`

The bitmap deliberately processes 64 bits (8 bytes) per CPU word instead of bit by bit. The key operations in `BitmapRef` all delegate to the verified crate which operates on 64-bit little-endian words loaded via `load_le_u64` (equivalent to `u64::from_le_bytes(chunk)`). The mutable `Bitmap` methods (`count_ones_bounded`, `for_each_set_bit`) use `as_chunks::<8>()` directly.

### `find_first_free_from` (verified crate, `src/bitmap.rs` → `oifs-verified-bitmap`)

1. Compute `start_chunk = start_bit / 64`, `bit_in_chunk = start_bit % 64`.
2. Load the first word, mask out bits before `start_bit` with `mask = (1u64 << bit_in_chunk) - 1`, then `masked_word = raw_word | mask`.
3. If `masked_word != u64::MAX`, the first zero bit is found via `first_zero_u64(masked_word)` — a branchless trailing-zeros implementation that compiles to a single hardware `tzcnt` instruction on x86/ARM.
4. Subsequent full words are scanned directly: `word = load_le_u64(...)`, if `word != u64::MAX` then `first_zero_u64(word)`.
5. Remainder bytes are scanned bit-by-bit with an equivalent mask.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 2: ...find_first_free_from(start_bit)] Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    subgraph FFF [find_first_free_from(start_bit)]
        SFB[start_bit / 64 --> start_chunk]
        BF[bit_in_chunk = start_bit % 64]
        MK[mask = (1u64 << bit_in_chunk) - 1]
        MW[masked_word = raw_word | mask]
        CHK{masked_word != u64::MAX?}
        TZ[bit = first_zero_u64(masked_word)  --> hardware tzcnt]
        RET1[return chunk_idx * 64 + bit]
        NCH[Next chunk: word = load_le_u64(...)]
        CHK2{word != u64::MAX?}
        TZ2[bit = first_zero_u64(word)]
        RET2[return chunk_idx * 64 + bit]
    end

    SFB --> BF --> MK --> MW --> CHK
    CHK -- Yes --> TZ --> RET1
    CHK -- No --> NCH --> CHK2
    CHK2 -- Yes --> TZ2 --> RET2
    CHK2 -- No --> NCH
```

**Caption:** `find_first_free_from` word-scanning flow. Masks the first chunk, then scans full words with hardware `tzcnt` on the masked word.

### `for_each_set_bit` (both `Bitmap` and verified crate)

Iterates set bits with `word &= word - 1` to clear the lowest set bit each cycle, yielding only as many iterations as there are allocated blocks (O(popcount) instead of O(bits)).

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 2: ...ESB[for_each_set_bit(max_bits, f)] C Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    FESB[for_each_set_bit(max_bits, f)]
    CHUNKS[(chunks, rem) = slice.as_chunks<8>()]
    LOOPW[for chunk in chunks]
    WORD[word = u64::from_le_bytes(chunk)]
    WHILE{word != 0?}
    BIT[bit = word.trailing_zeros()  --> tzcnt]
    IDX[idx = base + bit]
    CALL[f(idx)]
    CLEAR[word &= word - 1]
    LOOPB[for byte in remainder]
    BYTE[b = byte]
    WHILEB{b != 0?}
    BITB[bit = b.trailing_zeros()]
    IDXB[idx = byte_base + bit]
    CALLB[f(idx)]
    CLEARB[b &= b - 1]

    FESB --> CHUNKS --> LOOPW --> WORD --> WHILE
    WHILE -- Yes --> BIT --> IDX --> CALL --> CLEAR --> WHILE
    WHILE -- No --> LOOPB --> BYTE --> WHILEB
    WHILEB -- Yes --> BITB --> IDXB --> CALLB --> CLEARB --> WHILEB
```

**Caption:** `for_each_set_bit` skips zero words in O(1) and iterates only set bits via `word &= word - 1`.

### `analyze_fragmentation` constant-time dense region scanning (`FragmentationScanState::feed_slice`, `src/disk/maintenance.rs`)

Special-cases whole words equal to `0` (all free) or `u64::MAX` (all used) so densely packed regions are scanned in constant time without per-bit branching:

```rust
if word == 0 {
    // Entire 64-bit word is free — extend current run in O(1)
} else if word == u64::MAX {
    // Entire 64-bit word is used — finalize run in O(1)
} else {
    // Mixed word — only this case falls back to bit-by-bit scan
}
```

These optimizations deliver 11×–13.4× faster free-block scans and ~7.4× fsck speedup over bit-by-bit scanning.

## Allocation Hints for Amortized O(1) Sequential Allocation

Before hints, allocating many blocks sequentially re-scanned the bitmap from bit 0 every time, producing O(N²) behavior. `allocate_with_hint` (`src/allocator.rs#L84`) accepts an optional hint block ID and translates it to a bit index (`hint - start_block_offset`) before calling `find_next_free_wrapped`.

`DiskManagerInner` keeps two hints and advances them after each allocation:

- `allocate_block_unzeroed` reads `free_block_hint`, allocates, then sets `free_block_hint = blk + 1` (wrapping to `data_block_start` at the end) (`src/disk.rs#L9550-L9564`).
- Inode allocation in `allocate_inode_internal` reads `free_inode_hint`, allocates, then sets `free_inode_hint = new_inode_id + 1` (wrapping to 0 at `usable_inodes`) (`src/disk.rs#L4507-L4513`).

When a hint points past the end of the bitmap, `find_next_free_wrapped` (`src/bitmap.rs#L47-L48`) wraps around and searches from bit 0 for a bit below the hint, so allocation is guaranteed to find space whenever one exists. Freeing a block updates the hint downward (`min_freed < free_block_hint`), keeping sequential allocation compact (`src/disk.rs#L4593-L4594`).

```mermaid
sequenceDiagram
    participant DM as DiskManagerInner
    participant BA as SimpleBlockAllocator
    participant BR as BitmapRef
    participant Hint as free_block_hint

    Note over DM,Hint: allocate_block_unzeroed()
    DM->>Hint: read hint
    DM->>BA: allocate_with_hint(hint)
    BA->>BA: hint_bit = hint - data_block_start
    BA->>BR: find_next_free_wrapped(hint_bit)
    BR-->>BA: bit_index (or None)
    BA-->>DM: block_id = data_block_start + bit_index
    DM->>Hint: hint = block_id + 1 (wrap to data_block_start if >= block_count)

    Note over DM,Hint: free_block(start, count)
    DM->>DM: min_freed = start
    alt min_freed < free_block_hint
        DM->>Hint: free_block_hint = min_freed
    end
```

**Caption:** Allocation hint lifecycle: read hint → allocate from hint → advance hint on success; free → lower hint if freeing below current hint.

## Contiguous-Run Allocation for Seekable 64K Chunks

Seekable 64 KiB chunked files (`INODE_FLAG_SEEKABLE_64K`) require each chunk to occupy a contiguous run of physical blocks so that a chunk can be read with a single I/O operation. `SimpleBlockAllocator::allocate_contiguous` (`src/allocator.rs#L164`) finds the first run of `count` consecutive free bits starting from a hint, using `BitmapRef::find_contiguous_free_wrapped` (`src/bitmap.rs#L112`). The underlying verified implementation (`oifs-verified-bitmap::find_contiguous_free_in_range`) scans 64-bit words, skips entirely used words in O(1), and only inspects mixed words bit-by-bit via `find_last_set_in_range` to skip past set bits within candidate runs.

The write path (`commit_prepared_chunked_write` in `src/disk/chunked.rs`) stages through `AllocSim`:

1. For each chunk, `sim.alloc_contiguous(backing, prepared.blocks_needed)` reserves a contiguous run in the simulator's data-bitmap copy (`src/journal.rs#L4134`).
2. The run is recorded in the WAL via `SetDataBitmapRange { start_block, count, allocated: true }` (coalesced from individual `SetDataBitmap` ops).
3. Payload bytes are written into the newly allocated blocks in the mmap.
4. Old chunk blocks (if any) are freed via `sim.free_contiguous` and `SetDataBitmapRange { allocated: false }`.
5. The inode's chunk-entry pointer is updated to point at the new run (`sim_set_logical_chunk_entry` emits a `WriteBlockSlice` for the pointer table entry).

This guarantees that every seekable chunk maps to a single contiguous physical extent, eliminating intra-chunk seeks.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 2: ...tiguous_free_bounded(start, count, limit Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    subgraph FCA [find_contiguous_free_bounded(start, count, limit)]
        WS[start + count <= limit]
        FFF[candidate = find_first_free_from(start)]
        CHK{candidate + count <= limit?}
        FLS[bad = find_last_set_in_range(candidate+1, candidate+count)]
        BAD{bad found?}
        NST[start = bad + 1]
        RET[return candidate]
        NONE[return None]
    end

    WS --> FFF --> CHK
    CHK -- No --> NONE
    CHK -- Yes --> FLS --> BAD
    BAD -- Yes --> NST --> WS
    BAD -- No --> RET
```

**Caption:** Contiguous run search: find first free bit, then use `find_last_set_in_range` on the candidate window to skip past any set bit, advancing `start` to `bad+1`. Mixed words are the only ones inspected bit-by-bit.

## BitmapSliceMut: Write-Through Mirrors for FileIo Mode

Under `StorageMode::FileIo` there is no mmap; the filesystem image is accessed via `pread`/`pwrite`. To keep bitmap mutations coherent, `DiskManagerInner` provides mutable access through `BitmapSliceMut` (`src/storage.rs`):

```rust
pub(crate) struct BitmapSliceMut<'a> {
    slice: &'a mut [u8],
    file_writeback: Option<(&'a File, u64, &'a MetadataBlockCache)>,  // (file handle, file offset of bitmap start, block cache)
    dirty_range: Option<(usize, usize)>,     // narrowed byte range [start..end)
}
```

- `inode_bitmap_slice_mut()` and `data_bitmap_slice_mut()` on `ImageBacking` return a `BitmapSliceMut` borrowing the in-memory mirror.
- Mutations through `DerefMut` modify the in-memory copy. Callers **must** call `flush_writeback()` explicitly to propagate the dirty byte range to disk via `pwrite`. On `pwrite` failure, the in-memory mirror is rolled back from disk.
- Under `StorageMode::Mmap`, `BitmapSliceMut` is a zero-cost wrapper: `file_writeback` is `None` and `Drop` is a no-op.

```mermaid
sequenceDiagram
    participant Caller
    participant BS as BitmapSliceMut
    participant Mem as In-Memory Mirror
    participant Disk as File (pwrite)
    participant Cache as MetadataBlockCache

    Caller->>BS: deref_mut() --> &mut [u8]
    Caller->>Mem: modify bits (set/clear)
    Caller->>BS: set_dirty_bits(start_bit, count)
    Caller->>BS: flush_writeback()
    BS->>BS: dirty_range = byte_range(start_bit, count)
    BS->>Disk: pwrite(file, offset+start, slice[start..end])
    alt pwrite OK
        BS->>Cache: sync_block_cache_range(offset+start, slice[start..end])
        BS->>BS: dirty_range = (0,0)  // clean
    else pwrite FAIL
        BS->>Disk: pread(file, offset+start, slice[start..end])  // rollback
        BS-->>Caller: Err(IO)
    end
```

**Caption:** `BitmapSliceMut` write-through flow for `FileIo` mode. Explicit `flush_writeback()` is required; `Drop` asserts no unflushed dirty range (except during panic).

## AllocSim: Allocation Simulation for WAL Transactions

For journaled images, `AllocSim` (`src/journal.rs#L3957`) provides a local simulation of block/inode allocation against copied bitmaps. The journaled create path must know every allocated ID *before* it touches the image, so the whole operation can be expressed as post-images and committed to the WAL first.

Key properties:

- **Exact semantic mirroring**: uses `SimpleBlockAllocator` internally with the same hint handling and "first free bit at or after hint" rule, so predicted IDs match what the real allocator will hand out.
- **Lazy data bitmap copy**: `new_data_only` avoids the `inode_bitmap` copy entirely and defers the `data_bitmap` copy until the first block allocation/free (`ensure_data_bitmap`).
- **Fresh block tracking**: `fresh_set` records blocks newly allocated in this transaction; `free_contiguous` only recycles blocks from `fresh_set` (pre-existing committed blocks stay pinned until after WAL commit).
- **Hint propagation**: after the transaction commits, `DiskManagerInner` adopts `sim.free_block_hint` and `sim.free_inode_hint` (`src/disk.rs#L11129`).

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 10: ...pointers: FxHashMap<(parent,slot), child Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    subgraph AS [AllocSim State]
        IB[inode_bitmap: Vec<u8>]
        DB[data_bitmap: Option<Vec<u8>>]
        FBH[free_block_hint]
        FIH[free_inode_hint]
        FB[fresh_blocks: Vec<u64>]
        FS[fresh_set: FxHashSet<u64>]
        UF[unzeroed_fresh: FxHashSet<u64>]
        PTR[pointers: FxHashMap<(parent,slot), child>]
        TI[touched_indirects: FxHashSet<u64>]
    end

    subgraph Ops [Simulation Operations]
        AI[alloc_inode() --> SimpleBlockAllocator on inode_bitmap]
        AB[alloc_block() --> SimpleBlockAllocator on data_bitmap]
        AC[alloc_contiguous() --> SimpleBlockAllocator.allocate_contiguous]
        FBK[free_contiguous() --> clears only fresh_set bits]
    end

    AS --> Ops
    AC -.->|uses| FBH
    AB -.->|uses| FBH
    FBK -.->|updates| FBH
    AI -.->|updates| FIH
```

**Caption:** `AllocSim` state and core operations. The data bitmap is `Option<Vec<u8>>` — `None` until first allocation/free, saving 4–64 KB memcpy on pure in-place overwrites.

## Invariants and Failure Semantics

- **Bitmap bounds**: `allocate_bounded` and `allocate_contiguous_bounded` enforce a hard `limit` (e.g., `usable_inodes` or `block_count`), so no ID beyond the usable range is ever handed out.
- **Hint wrap**: `find_next_free_wrapped` searches `[hint, limit)` then `[0, hint)`; a free bit is always found if the bitmap is not full.
- **Fresh-only recycle**: In `AllocSim`, `free_contiguous` only clears bits for blocks that are in `fresh_set`. This prevents a transaction from recycling a block that still holds committed data from a prior transaction.
- **Rollback on write failure**: `BitmapSliceMut::flush_writeback` rolls back the in-memory mirror from disk on `pwrite` failure, leaving the bitmap in a consistent state.
- **Kani-verified**: `SimpleBlockAllocator` includes CBMC proofs for allocation uniqueness, exhaustion, round-trip free/alloc, and out-of-bounds free safety (`src/allocator.rs#L280-L340`).
- **Verus-verified bitmap primitives**: The core search functions (`find_first_free_from`, `find_next_free_bounded`, `find_last_set_in_range`, `find_contiguous_free_in_range`) in `oifs-verified-bitmap` are formally verified with Verus for arbitrary bitmap lengths with zero `assume`/`admit`.

## Related Pages

- [Storage Engines](../architecture/storage_engines.md) — Mmap vs FileIo backends and `BitmapSliceMut` integration
- [Superblock & Layout](../architecture/superblock_and_layout.md) — v3 multi-block bitmap geometry and validation
- [Basic Operations](../workflows/basic_operations.md) — write path calling through allocator and AllocSim
