---
type: architecture
title: Block & Inode Allocation
description: Documents the bitmap-based block allocator (SimpleBlockAllocator), inode allocator, free space tracking, allocation strategies (hints, contiguous runs), multi-block bitmap layout (v3), hardware-accelerated tzcnt scanning, BitmapSliceMut write-through mirrors for FileIo mode, and allocation simulation for WAL transactions.
tags: [allocation, bitmap, indirect-blocks, hint, alloc-sim, contiguous, journaling, v3-layout]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
---

## Responsibility and ownership

Block and inode allocation is centralized in `SimpleBlockAllocator` (`src/allocator.rs`) operating on 4 KB bitmap slices. The `DiskManagerInner` (`src/disk.rs`) owns the actual bitmap slices in the mmapped image (or in-memory mirrors under `FileIo` mode) and drives allocation through cached search hints stored in `free_block_hint` and `free_inode_hint`. Every allocation, deallocation, directory write, and indirect-block expansion on the write path goes through this machinery, so it is the single authority over which physical blocks are free or in use.

For journaled images, allocation is first simulated against in-memory bitmap copies via `AllocSim` (`src/journal.rs`) before any on-disk metadata is mutated. `AllocSim` mirrors `SimpleBlockAllocator` semantics exactly (same hint handling, same "first free bit at or after hint" rule), so the IDs it predicts are the IDs the real allocator will hand out when the transaction is applied.

## On-disk bitmap representation (v3 multi-block layout)

A bitmap is a flat bit array stored in one or more 4 KB blocks. Bit `0` means free and bit `1` means allocated. `SuperBlock` (`src/superblock.rs`) records where each bitmap lives and how many blocks each spans:

- Inode bitmap starts at `inode_bitmap_block` (block 1 in legacy layout; spans `inode_bitmap_blocks()` blocks in v3), tracking inodes from ID 0.
- Data bitmap starts at `data_bitmap_block` (block 2 in legacy; spans `data_bitmap_blocks()` blocks in v3), tracking data blocks starting at `data_block_start`.

The v3 layout computes `inode_bitmap_blocks = inode_count.div_ceil(BITMAP_BLOCK_BITS).max(1)` and `data_bitmap_blocks` derived from the recorded `data_block_start` and `inode_table_block` offsets. Bit index mapping: for the data bitmap, the bit index for a given `block_id` is `block_id - data_block_start`. The inode bitmap uses a direct 0-based index (inode ID == bit index).

Two views wrap the raw bytes:

- `BitmapRef` (`src/bitmap.rs`) — read-only view used for analysis, scanning, and fsck.
- `Bitmap` (`src/bitmap.rs`) — mutable view that forwards `set`/`clear` and delegates search helpers to a `BitmapRef`.

Under `StorageMode::FileIo`, the on-disk bitmaps are mirrored in memory (`FileBacking.inode_bitmap` / `data_bitmap` in `src/storage.rs`). Mutable access is provided through `BitmapSliceMut` (see below).

## 64-bit word scanning and hardware `tzcnt`

The bitmap deliberately processes 64 bits (8 bytes) per CPU word instead of bit by bit. The key operations in `BitmapRef` all use `chunks_exact(8)` (via `as_chunks::<8>()`):

- `find_first_free_from` (`src/bitmap.rs#L29`) masks out bits before the search start with `(1u64 << bit_in_chunk) - 1`, then locates the first zero bit using `(!masked_word).trailing_zeros()` — a single hardware `tzcnt` instruction on x86/ARM.
- `for_each_set_bit` (`src/bitmap.rs#L206`) iterates set bits with `word &= word - 1` to clear the lowest set bit each cycle, yielding only as many iterations as there are allocated blocks.
- `analyze_fragmentation` (`src/disk/maintenance.rs#L313`) special-cases whole words equal to `0` (all free) or `u64::MAX` (all used) so densely packed regions are scanned in constant time via `FragmentationScanState::feed_slice`.

These optimizations deliver 11×–13.4× faster free-block scans and ~7.4× fsck speedup over bit-by-bit scanning.

## Allocation hints for amortized O(1) sequential allocation

Before hints, allocating many blocks sequentially re-scanned the bitmap from bit 0 every time, producing O(N²) behavior. `allocate_with_hint` (`src/allocator.rs#L38`) accepts an optional hint block ID and translates it to a bit index (`hint - start_block_offset`) before calling `find_next_free_wrapped`.

`DiskManagerInner` keeps two hints and advances them after each allocation:

- `allocate_block` reads `free_block_hint`, allocates, then sets `free_block_hint = blk + 1` (`src/disk.rs#L7561`).
- Inode allocation in `create_entry_internal` reads `free_inode_hint`, allocates, then sets `free_inode_hint = new_inode_id + 1` (`src/disk.rs#L3235`).

When a hint points past the end of the bitmap, `find_next_free_wrapped` (`src/bitmap.rs#L208`) wraps around and searches from bit 0 for a bit below the hint, so allocation is guaranteed to find space whenever one exists. Freeing a block updates the hint downward (`min_freed < free_block_hint`), keeping sequential allocation compact (`src/disk.rs#L3315`).

## Contiguous-run allocation for seekable 64K chunks

Seekable 64 KiB chunked files (`INODE_FLAG_SEEKABLE_64K`) require each chunk to occupy a contiguous run of physical blocks so that a chunk can be read with a single I/O operation. `SimpleBlockAllocator::allocate_contiguous` (`src/allocator.rs#L154`) finds the first run of `count` consecutive free bits starting from a hint, using `BitmapRef::find_contiguous_free_wrapped` (`src/bitmap.rs#L208`). The allocator scans 64-bit words and skips entirely used words in O(1), then checks candidate runs bit-by-bit only when a mixed word is encountered.

The write path (`commit_prepared_chunked_write` in `src/disk/chunked.rs#L1472`) stages through `AllocSim`:

1. For each chunk, `sim.alloc_contiguous(backing, prepared.blocks_needed)` reserves a contiguous run in the simulator's data-bitmap copy (`src/journal.rs#L3944`).
2. The run is recorded in the WAL via `SetDataBitmapRange { start_block, count, allocated: true }` (coalesced from individual `SetDataBitmap` ops).
3. Payload bytes are written into the newly allocated blocks in the mmap.
4. Old chunk blocks (if any) are freed via `sim.free_contiguous` and `SetDataBitmapRange { allocated: false }`.
5. The inode's chunk-entry pointer is updated to point at the new run (`sim_set_logical_chunk_entry` emits a `WriteBlockSlice` for the pointer table entry).

This guarantees that every seekable chunk maps to a single contiguous physical extent, eliminating intra-chunk seeks.

## BitmapSliceMut: write-through mirrors for FileIo mode

Under `StorageMode::FileIo` there is no mmap; the filesystem image is accessed via `pread`/`pwrite`. To keep bitmap mutations coherent, `DiskManagerInner` provides mutable access through `BitmapSliceMut` (`src/storage.rs#L1279`):

```rust
pub(crate) struct BitmapSliceMut<'a> {
    slice: &'a mut [u8],
    file_writeback: Option<(&'a File, u64, &'a MetadataBlockCache)>,  // (file handle, file offset of bitmap start, block cache)
    dirty_range: Option<(usize, usize)>,     // narrowed byte range [start..end)
}
```

- `inode_bitmap_slice_mut()` and `data_bitmap_slice_mut()` on `ImageBacking` return a `BitmapSliceMut` borrowing the in-memory mirror.
- Mutations through `DerefMut` modify the in-memory copy; `flush_writeback()` explicitly persists the dirty byte range to disk via `pwrite`, rolls back on failure, and synchronizes the `MetadataBlockCache`.
- `Drop` calls `flush_writeback()` automatically (with a debug assertion that no explicit dirty range remains unflushed), making it safe to use in RAII patterns.
- Under `StorageMode::Mmap`, `BitmapSliceMut` is a zero-cost wrapper: `file_writeback` is `None` and `flush_writeback()` is a no-op.

## Allocation simulation for WAL transactions (`AllocSim`)

`AllocSim` (`src/journal.rs#L3840`) mirrors the on-disk allocator state entirely in memory for the duration of a single journaled transaction:

- **Bitmaps**: Copies of the inode and data bitmaps (lazy for data-only transactions).
- **Hints**: `free_inode_hint`, `free_block_hint` captured from `DiskManagerInner` at transaction start.
- **Fresh-block tracking**: `fresh_blocks`, `fresh_set`, `unzeroed_fresh` record blocks newly allocated inside this transaction so they can be recycled if freed before commit without touching the on-disk bitmap.
- **Pointer cache**: `pointers` maps `(parent_blk, entry_idx) -> child_blk` for indirect blocks allocated in this transaction, avoiding re-reads.

Key operations:
- `alloc_inode()` / `free_inode()` — bounded by `usable_inodes` (inode table capacity).
- `alloc_block()` / `alloc_contiguous()` — bounded by `block_count`; advance hints.
- `free_contiguous()` — only recycles blocks that were freshly allocated in this transaction; updates `free_block_hint` downward.
- `is_data_block()` — verifies `block_id ∈ [data_block_start, block_count)` for both parent indirect blocks and child payload blocks.
- `sim_get_or_alloc_block()` / `sim_set_logical_chunk_entry()` — stage pointer modifications into WAL ops (`WriteBlockSlice`).

On commit, `AllocSim` hints are copied back to `DiskManagerInner` (`src/disk.rs#L4094`), and the staged `MetadataOp`s are written to the journal ring then applied in place.

## Defragmentation and maintenance interactions

`analyze_fragmentation` (`src/disk/maintenance.rs#L156`) streams the data bitmap via `for_each_data_bitmap_chunk` (which yields one contiguous slice on Mmap/eager FileIo, or 4 KiB pages on lazy FileIo) into `FragmentationScanState`, which computes:

- `used_blocks`, `free_blocks`, `free_runs`, `largest_free_run`, `total_gap_size`
- `avg_gap_size = total_gap_size / free_runs`
- `fragmentation_ratio = (free_runs - 1) / (free_blocks - 1)`

The in-place defragmenter (`defragment_inplace_journaled_cow`) relocates file extents to larger free runs, updates indirect pointers, and adjusts bitmaps — all staged through `AllocSim` for journaled images so each relocation is a single WAL transaction. `BitmapSliceMut` ensures bitmap mutations are durable on `FileIo` without an mmap.
