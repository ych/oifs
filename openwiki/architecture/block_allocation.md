---
type: architecture
title: Block & Inode Allocation
description: Documents the bitmap-based block allocator (SimpleBlockAllocator), inode allocator, free space tracking, allocation strategies (hints, contiguous runs), multi-block bitmap layout (v3), hardware-accelerated tzcnt scanning, BitmapSliceMut write-through mirrors for FileIo mode, and allocation simulation for WAL transactions.
tags: [allocation, bitmap, indirect-blocks, hint, alloc-sim, contiguous, journaling, v3-layout]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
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
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

## Responsibility and ownership

Block and inode allocation is centralized in `SimpleBlockAllocator` (`src/allocator.rs`) operating on 4 KB bitmap slices. The `DiskManagerInner` (`src/disk.rs`) owns the actual bitmap slices in the mmapped image (or in-memory mirrors under `FileIo` mode) and drives allocation through cached search hints stored in `free_block_hint` and `free_inode_hint`. Every allocation, deallocation, directory write, and indirect-block expansion on the write path goes through this machinery, so it is the single authority over which physical blocks are free or in use.

For journaled images, allocation is first simulated against in-memory bitmap copies via `AllocSim` (`src/journal.rs`) before any on-disk metadata is mutated. `AllocSim` mirrors `SimpleBlockAllocator` semantics exactly (same hint handling, same "first free bit at or after hint" rule), so the IDs it predicts are the IDs the real allocator will hand out when the transaction is applied.

## On-disk bitmap representation (v3 multi-block layout)

A bitmap is a flat bit array stored in one or more 4 KB blocks. Bit `0` means free and bit `1` means allocated. `SuperBlock` (`src/superblock.rs`) records where each bitmap lives and how many blocks each spans:

- Inode bitmap starts at `inode_bitmap_block` (block 1 in legacy layout; spans `inode_bitmap_blocks()` blocks in v3), tracking inodes from ID 0.
- Data bitmap starts at `data_bitmap_block` (block 2 in legacy; spans `data_bitmap_blocks()` blocks in v3), tracking data blocks starting at `data_block_start`.

The v3 layout computes `inode_bitmap_blocks = inode_count.div_ceil(BITMAP_BLOCK_BITS).max(1)` and `data_bitmap_blocks` derived from the recorded `data_block_start` and `inode_table_block` offsets. `BITMAP_BLOCK_BITS = BLOCK_SIZE * 8 = 32768` (4 KB × 8). Bit index mapping: for the data bitmap, the bit index for a given `block_id` is `block_id - data_block_start`. The inode bitmap uses a direct 0-based index (inode ID == bit index).

Two views wrap the raw bytes:

- `BitmapRef` (`src/bitmap.rs`) — read-only view used for analysis, scanning, and fsck.
- `Bitmap` (`src/bitmap.rs`) — mutable view that forwards `set`/`clear` and delegates search helpers to a `BitmapRef`.

Under `StorageMode::FileIo`, the on-disk bitmaps are mirrored in memory (`FileBacking.inode_bitmap` / `data_bitmap` in `src/storage.rs`). Mutable access is provided through `BitmapSliceMut` (see below).

## 64-bit word scanning and hardware `tzcnt`

The bitmap deliberately processes 64 bits (8 bytes) per CPU word instead of bit by bit. The key operations in `BitmapRef` all use `chunks_exact(8)` (via `as_chunks::<8>()`):

- `find_first_free_from` (`src/bitmap.rs#L29`) masks out bits before the search start with `(1u64 << bit_in_chunk) - 1`, then locates the first zero bit using `(!masked_word).trailing_zeros()` — a single hardware `tzcnt` instruction on x86/ARM.
- `for_each_set_bit` (`src/bitmap.rs#L299`) iterates set bits with `word &= word - 1` to clear the lowest set bit each cycle, yielding only as many iterations as there are allocated blocks.
- `FragmentationScanState::feed_slice` (`src/disk/maintenance.rs#L156`) special-cases whole words equal to `0` (all free) or `u64::MAX` (all used) so densely packed regions are scanned in constant time without per-bit branching.

These optimizations deliver 11×–13.4× faster free-block scans and ~7.4× fsck speedup over bit-by-bit scanning.

## Allocation hints for amortized O(1) sequential allocation

Before hints, allocating many blocks sequentially re-scanned the bitmap from bit 0 every time, producing O(N²) behavior. `allocate_with_hint` (`src/allocator.rs#L38`) accepts an optional hint block ID and translates it to a bit index (`hint - start_block_offset`) before calling `find_next_free_wrapped`.

`DiskManagerInner` keeps two hints and advances them after each allocation:

- `allocate_block_unzeroed` reads `free_block_hint`, allocates, then sets `free_block_hint = blk + 1` (wrapping to `data_block_start` at the end) (`src/disk.rs#L8971`).
- Inode allocation in `allocate_inode_internal` reads `free_inode_hint`, allocates, then sets `free_inode_hint = new_inode_id + 1` (wrapping to 0 at `usable_inodes`) (`src/disk.rs#L4260-L4272`).

When a hint points past the end of the bitmap, `find_next_free_wrapped` (`src/bitmap.rs#L115`) wraps around and searches from bit 0 for a bit below the hint, so allocation is guaranteed to find space whenever one exists. Freeing a block updates the hint downward (`min_freed < free_block_hint`), keeping sequential allocation compact (`src/disk.rs#L9056-L9057`).

## Contiguous-run allocation for seekable 64K chunks

Seekable 64 KiB chunked files (`INODE_FLAG_SEEKABLE_64K`) require each chunk to occupy a contiguous run of physical blocks so that a chunk can be read with a single I/O operation. `SimpleBlockAllocator::allocate_contiguous` (`src/allocator.rs#L154`) finds the first run of `count` consecutive free bits starting from a hint, using `BitmapRef::find_contiguous_free_wrapped` (`src/bitmap.rs#L260`). The allocator scans 64-bit words and skips entirely used words in O(1), then checks candidate runs bit-by-bit only when a mixed word is encountered.

The write path (`commit_prepared_chunked_write` in `src/disk/chunked.rs#L1472`) stages through `AllocSim`:

1. For each chunk, `sim.alloc_contiguous(backing, prepared.blocks_needed)` reserves a contiguous run in the simulator's data-bitmap copy (`src/journal.rs#L3944`).
2. The run is recorded in the WAL via `SetDataBitmapRange { start_block, count, allocated: true }` (coalesced from individual `SetDataBitmap` ops).
3. Payload bytes are written into the newly allocated blocks in the mmap.
4. Old chunk blocks (if any) are freed via `sim.free_contiguous` and `SetDataBitmapRange { allocated: false }`.
5. The inode's chunk-entry pointer is updated to point at the new run (`sim_set_logical_chunk_entry` emits a `WriteBlockSlice` for the pointer table entry).

This guarantees that every seekable chunk maps to a single contiguous physical extent, eliminating intra-chunk seeks.

## BitmapSliceMut: write-through mirrors for FileIo mode

Under `StorageMode::FileIo` there is no mmap; the filesystem image is accessed via `pread`/`pwrite`. To keep bitmap mutations coherent, `DiskManagerInner` provides mutable access through `BitmapSliceMut` (`src/storage.rs#L1708`):

```rust
pub(crate) struct BitmapSliceMut<'a> {
    slice: &'a mut [u8],
    file_writeback: Option<(&'a File, u64, &'a MetadataBlockCache)>,  // (file handle, file offset of bitmap start, block cache)
    dirty_range: Option<(usize, usize)>,     // narrowed byte range [start..end)
}
```

- `inode_bitmap_slice_mut()` and `data_bitmap_slice_mut()` on `ImageBacking` return a `BitmapSliceMut` borrowing the in-memory mirror.
- Mutations through `DerefMut` modify the mirror; callers set a narrowed `dirty_range` via `set_dirty_bits(start_bit, bit_count)` to flush only the changed bytes.
- `flush_writeback()` performs the `pwrite`, rolls back the mirror on failure, and syncs the `MetadataBlockCache`.
- `Drop` flushes automatically if `flush_writeback()` was not called explicitly (with a debug assertion to catch missing flushes).

This makes `FileIo` bitmap mutations durable and crash-safe without requiring a full mmap.

## AllocSim: allocation simulation for WAL transactions

`AllocSim` (`src/journal.rs#L3930`) simulates allocation against in-memory bitmap copies so that WAL transactions can reserve blocks and emit deterministic `SetDataBitmapRange` / `SetInodeBitmap` ops before any on-disk bitmap is touched.

```rust
pub(crate) struct AllocSim {
    inode_bitmap: Vec<u8>,
    data_bitmap: Option<Vec<u8>>,
    sb: Option<SuperBlock>,
    data_start: u64,
    block_count: u64,
    usable_inodes: u64,
    free_inode_hint: u64,
    free_block_hint: u64,
    fresh_blocks: Vec<u64>,
    fresh_set: FxHashSet<u64>,
    unzeroed_fresh: FxHashSet<u64>,
    pointers: FxHashMap<(u64, usize), u64>,
}
```

- `new_data_only` creates a simulator that only materializes the data bitmap on demand (lazy copy); the inode bitmap is borrowed from the live image until the first inode allocation.
- `alloc_block` / `alloc_contiguous` call `SimpleBlockAllocator` on the simulator's bitmap copy and track `fresh_blocks` for potential rollback within the same transaction.
- `free_contiguous` only recycles blocks that were freshly allocated inside the still-uncommitted transaction; pre-existing committed blocks stay pinned (`1`) until after WAL commit so subsequent allocations in the same transaction never overwrite live pre-commit data.
- After `commit_journal_tx` applies the transaction, `DiskManagerInner` adopts `sim.free_inode_hint` and `sim.free_block_hint` so the live hints stay in sync with the simulated state (`src/disk.rs#L5205`, `src/disk/chunked.rs#L1702`).

## Inode allocation

Inode allocation is a thin wrapper around the same bitmap machinery, but with `start_block_offset = 0` (bit index == inode ID):

- `allocate_inode_internal` (`src/disk.rs#L4251`) takes a `BitmapSliceMut` for the inode bitmap, runs `SimpleBlockAllocator::allocate_bounded` with `usable_inodes` as the upper bound, sets `dirty_bits` for the single bit, flushes, and advances `free_inode_hint`.
- `free_inode_internal` clears the bit, updates `free_inode_hint` downward if the freed ID is smaller, and flushes.
- Usable inode count is `superblock.usable_inode_count()` = `min(inode_count, inode_table_capacity(), MAX_TRACKED_INODES)` (`src/superblock.rs#L560`).

## Data block allocation

Data block allocation uses `start_block_offset = data_block_start`:

- `alloc_block` (`src/journal.rs#L3950`) calls `SimpleBlockAllocator::allocate_bounded` with `block_count` as the limit, tracks the fresh block, and advances `free_block_hint` (wrapping to `data_start` at the end).
- `free_data_blocks_internal` (`src/disk.rs#L4323`) iterates the blocks to free, records `min_freed`/`max_freed`, sets a narrowed dirty range covering the span, flushes, and updates `free_block_hint = min(free_block_hint, min_freed)`.
- `alloc_contiguous` / `free_contiguous` operate similarly but on runs of blocks.

## Bounded vs. unbounded allocation

All public allocator methods come in bounded and unbounded variants:

| Method | Bounded? | Use case |
|--------|----------|----------|
| `allocate_with_hint` | No (wraps full bitmap) | General allocation where any free bit is valid |
| `allocate_bounded` | Yes (limit = `max_block_exclusive`) | Inode allocation (cap at `usable_inodes`), data allocation (cap at `block_count`) |
| `allocate_contiguous` | No (wraps full bitmap) | Contiguous runs when the whole data area is available |
| `allocate_contiguous_bounded` | Yes (limit = `max_block_exclusive`) | Chunked file allocation where runs must stay inside the data area |

The bounded variants clamp the hint into `[0, limit)` and wrap only inside that range.

## Fragmentation analysis (used by defragmentation)

`analyze_fragmentation` (`src/disk/maintenance.rs#L321`) inspects the data bitmap via `for_each_data_bitmap_chunk`, which works for both contiguous mmap slices and paged `FileIo` bitmaps. It uses `FragmentationScanState` to stream 64-bit words and compute:

- `used_blocks` — total allocated blocks
- `free_runs` — number of separate contiguous free sequences
- `largest_free_run` — size of the largest contiguous free chunk
- `total_gap_size` — sum of all free run lengths
- `avg_gap_size = total_gap_size / free_runs`
- `fragmentation_ratio = (free_runs - 1) / max(free_blocks - 1, 1)`

When `fragmentation_ratio` exceeds a threshold (default 0.25), the auto-defrag coordinator triggers an in-place defragmentation pass. See [Defragmentation](../architecture/defragmentation.md) for details.

## Interaction with journaling (WAL)

On journaled images (`has_journal_layout()`):

- The journal reserves a metadata WAL ring between the data bitmap and the inode table (`src/superblock.rs#L660`).
- Allocation operations (block, inode, contiguous) are staged through `AllocSim` which emits `SetDataBitmapRange` / `SetInodeBitmap` ops.
- `commit_journal_tx` writes the ops to the journal ring, then `apply_journal_ops` replays them against the live bitmaps.
- Durability modes (`Strict`, `RangeAsync`, `LegacyWholeMmapAsync`) control when payload and bitmap ranges are `fsync`/`fdatasync`ed relative to the WAL commit.

## Defragmentation allocation patterns

Both defragmentation modes use the allocator:

- **Safe (out-of-place)**: Copies the image, wipes the data bitmap (`fill(0)`), re-marks only preserved directory blocks, then sequentially rewrites files using `write_data_with_filters` which allocates contiguously via `alloc_contiguous`.
- **In-place (journaled COW)**: Builds `RelocUnit` plans, uses an in-memory `alloc_bm_bytes` mirror to pick free target ranges, copies payload blocks, stages `SetDataBitmapRange` alloc/free ops for destination/source, and commits through the journal. After each round, the mirror is updated (clear source, set dest).

See [Defragmentation](../architecture/defragmentation.md) for the full pipeline.

## Invariants and failure semantics

- **Bitmap consistency**: A block is allocated iff its bit is `1`. `Bitmap` operations are the single source of truth; all other code must go through `SimpleBlockAllocator` or `AllocSim`.
- **Hint monotonicity**: `free_block_hint` and `free_inode_hint` only advance forward on allocation; they move backward on free to keep sequential allocation compact. They never skip over allocated bits without scanning.
- **No double-allocation**: `AllocSim.fresh_set` tracks blocks allocated in the current transaction; `free_contiguous` only recycles from `fresh_set`, so committed blocks stay `1` until the WAL commits.
- **Crash safety**: Under `FileIo`, `BitmapSliceMut.flush_writeback` rolls back the in-memory mirror on `pwrite` failure. Under mmap, the kernel guarantees page-level atomicity for 4 KB blocks; `fsync` ordering is controlled by the durability mode.
- **Bounds**: All allocators validate `block_id >= start_block_offset` and `block_id < limit` before touching the bitmap. Out-of-range free is a no-op (best-effort) or error (strict).

## Extension points and configuration

- **StorageMode**: `Mmap` (zero-copy bitmap access) vs `FileIo` (mirrored bitmaps + `BitmapSliceMut` write-through).
- **DurabilityMode**: `Strict` (two-barrier WAL commit with payload flush), `RangeAsync` (async range sync after commit), `LegacyWholeMmapAsync` (full mmap flush).
- **AutoDefragConfig**: `fragmentation_threshold`, `check_interval`, `min_free_blocks`, `allow_journaled` control when background defrag runs.
- **Compression/filters**: Seekable 64K chunks preserve compression level, filter config, and encryption nonce across allocation; non-seekable files recompute on rewrite.
- **Kani proofs**: `src/allocator.rs` and `src/superblock.rs` contain formal verification harnesses for allocation invariants (exhaustion, uniqueness, layout ordering, usable inode count bounds).
