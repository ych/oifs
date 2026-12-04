---
type: architecture
title: Online Defragmentation and Auto-Defrag
description: How OIFS analyzes filesystem fragmentation using 64-bit bitmap scanning and performs both safe (out-of-place rebuild with atomic rename) and WAL-atomic in-place defragmentation, including ChunkEntry relocation for seekable files, shift_table_collapse for chunk table compaction, and a background auto-defrag coordinator.
tags: [defragmentation, fragmentation, atomic-rename, wal, chunkentry, auto-defrag, contiguous-allocation, filters, shift-table-collapse]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
sources:
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-a249d539653d0c5ebcb1b76c
    resource: repo://tests/defrag_seekable_chunk_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
---

## Responsibility and ownership

Defragmentation and space reorganization logic reside entirely within [`DiskManager`](repo://src/disk.rs). It evaluates disk layout health through [`analyze_fragmentation`](repo://src/disk/maintenance.rs#L137-L166), which measures free-block scattering across physical data space. Defragmentation execution is exposed via [`DiskManager::defragment`](repo://src/disk/maintenance.rs#L460-L480), supporting two operational modes:

- `DefragMode::Safe` (default): An out-of-place reorganization in a temporary image followed by transactional verification and a single atomic rename to swap images.
- `DefragMode::InPlace`: Direct WAL-atomic modification of the existing image using round-based copy-on-write (COW) passes; directories and files are relocated into currently free blocks with metadata updates committed through the journal.

A background [`AutoDefragController`](repo://src/auto_defrag.rs) periodically measures fragmentation and triggers in-place passes when a configurable threshold is exceeded.

## Fragmentation analysis

Before and after defragmentation, [`DiskManager::analyze_fragmentation`](repo://src/disk/maintenance.rs#L137-L166) inspects the filesystem's `data_bitmap_block` using a read-only [`BitmapRef`](repo://src/bitmap.rs).

### 64-bit word scanning

Instead of checking bit by bit, the analyzer slices the bitmap into 8-byte chunks (`chunks_exact(8)`) and decodes them as little-endian 64-bit words via `u64::from_le_bytes` ([`FragmentationScanState::feed_slice`](repo://src/disk/maintenance.rs#L150-L255)):

- `word == 0`: All 64 data blocks are completely free. If not already tracking a free run, increments `free_runs` and extends `current_run_len` by 64.
- `word == u64::MAX`: All 64 blocks are fully allocated. Closes any open free run, recording `largest_free_run` and accumulating `total_gap_size`.
- Mixed word: Uses `word.count_ones()` to quickly tabulate allocated blocks, then iterates through each bit (`0..64`) with bitwise masks to track individual block boundaries and transitions.
- Trailing bits: Any leftover bits (`total_blocks % 64`) are checked at the end using `bitmap.get(i)` ([`FragmentationScanState::feed_slice`](repo://src/disk/maintenance.rs#L235-L250)).

The scanner is streaming and works with both contiguous mmap slices and paged `FileIo` bitmaps via `for_each_data_bitmap_chunk` ([`analyze_fragmentation_internal`](repo://src/disk/maintenance.rs#L274-L300)).

### Metrics and fragmentation ratio

The resulting [`FragmentationStats`](repo://src/disk.rs#L230-L245) tracks:
- `total_blocks`, `used_blocks`, `free_blocks`
- `free_runs`: Number of separate contiguous sequences of free blocks
- `largest_free_run`: The size (in blocks) of the largest contiguous free chunk
- `avg_gap_size`: `total_gap_size / free_runs` (average size of free runs)
- `fragmentation_ratio`: Calculated as:

$$\text{fragmentation\_ratio} = \frac{\text{free\_runs} - 1}{\max(\text{free\_blocks} - 1, 1)}$$

If all free space forms a single contiguous run (`free_runs <= 1`), the ratio is `0.0` (optimal). If every free block is completely isolated (`free_runs == free_blocks`), the ratio approaches `1.0` (maximally fragmented).

## Safe defragmentation pipeline (out-of-place rebuild)

[`defragment_safe`](repo://src/disk/maintenance.rs#L535-L810) reorganizes the filesystem out-of-place to protect against crashes, power failures, or corruption. The process executes across six distinct stages:

```mermaid
sequenceDiagram
    participant User
    participant DM as DiskManager
    participant Temp as Temp Image
    participant FS as Filesystem
    User->>DM: defragment(DefragMode::Safe)
    DM->>FS: fs::copy(source, .defrag.tmp)
    DM->>Temp: Open with preserved encryption key
    DM->>Temp: Scan inodes, preserve directory blocks
    DM->>Temp: Extract file data + compression/filter config
    DM->>Temp: Clear data bitmap (restore only dir blocks)
    DM->>Temp: Reallocate & rewrite files contiguously
    DM->>Temp: Flush
    DM->>FS: rename temp -> source (atomic swap)
    DM->>Temp: Verify (open, fsck)
    alt Verification OK
        DM->>FS: sync parent directory
        DM->>DM: reload_from_disk()
    else Verification Failed
        DM->>FS: unlink temp (original untouched)
    end
```

### 1. Snapshot creation

The entire active image file is copied byte-for-byte via `std::fs::copy` semantics implemented directly on the backing storage ([`defragment_safe`](repo://src/disk/maintenance.rs#L582-L598)). The destination defaults to `.{name}.defrag.{pid}.{seq}.tmp` when no output path is provided. This guarantees that if the defragmentation process is killed mid-stream, the original image file remains untouched and uncorrupted.

### 2. Inode scan and metadata preservation

The temporary image is opened via `DiskManager::open_with_key_and_storage_mode` ([`defragment_safe`](repo://src/disk/maintenance.rs#L606)), preserving the encryption key and storage mode from the original image. Using [`BitmapRef::for_each_set_bit`](repo://src/bitmap.rs#L94-L108), all allocated inode indices are collected from `inode_bitmap_block` ([`defragment_safe`](repo://src/disk/maintenance.rs#L612-L618)):

- **Directories**: Directory blocks cannot simply be moved without updating parent pointer graphs, so directory block addresses are harvested via `collect_inode_block_layout` and staged in `directory_blocks` ([`defragment_safe`](repo://src/disk/maintenance.rs#L620-L624)).
- **Regular Files**: For each file with `size > 0` or any allocated blocks, the file's exact compression status (`CompressionMode::Always`, `CompressionMode::Never`, or `CompressionMode::Seekable`) and pre-compression filter configuration ([`FilterConfig`]: `typesize`, `delta`, `shuffle`, `bitshuffle`) are recorded ([`defragment_safe`](repo://src/disk/maintenance.rs#L626-L635)). **Seekable 64K chunked files** are detected by `INODE_FLAG_SEEKABLE_64K` and their `CompressionMode::Seekable` config is preserved.
- **Inode Reset**: The inode on disk is zeroed out (`size = 0`, `compressed_size = 0`, `blocks = [0; 12]`, `triple_indirect = 0`) via `write_inode` ([`defragment_safe`](repo://src/disk/maintenance.rs#L637-L644)), freeing the blocks for contiguous reassignment.

### 3. Bitmap reset

The entire data bitmap of the temporary image is wiped using `bitmap_slice.fill(0)` ([`defragment_safe`](repo://src/disk/maintenance.rs#L662)). Then, only the preserved directory block IDs (`directory_blocks`) are re-marked as allocated ([`defragment_safe`](repo://src/disk/maintenance.rs#L664-L671)). All other data blocks become completely free and unallocated.

### 4. Sequential file rewrite

Files are streamed one-by-one from the **original** image (still locked in `guard`) into the temporary image ([`defragment_safe`](repo://src/disk/maintenance.rs#L678-L693)). `read_data_internal` reads each file's payload with its original compression and filters applied; `write_data_with_filters` rewrites it contiguously into the temp image using the preserved `comp_mode` and `filter_cfg`. This uses bounded scratch buffers (256 KiB) and never holds more than one file's data in memory.

### 5. Flush and verify

The temporary image is flushed ([`defragment_safe`](repo://src/disk/maintenance.rs#L695)), then its fragmentation is measured (`analyze_fragmentation`) and a full `verify_integrity` (fsck) pass runs ([`defragment_safe`](repo://src/disk/maintenance.rs#L697-L708)). If fsck reports any inconsistency, the temp file is simply unlinked and the original image is left completely untouched.

### 6. Atomic swap

After verification passes, the temp file is opened exclusively with `O_NOFOLLOW`, synced, and atomically renamed over the original image ([`defragment_safe`](repo://src/disk/maintenance.rs#L710-L738)). The parent directory is `sync_all`'d for durability. The `DiskManager` then hot-swaps its internal `file`, `backing`, `superblock`, and caches to the new image — no remount required. **There is no `.old` intermediate rename**; the single `rename(temp, source)` is the atomic commit point, and failure before it leaves the original intact.

## In-place defragmentation (WAL-atomic COW rounds)

[`defragment_inplace_on`](repo://src/disk/maintenance.rs#L817-L930) drives the in-place path. On journaled images it delegates to [`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1157-L1784); on legacy images it uses [`defragment_inplace_legacy`](repo://src/disk/maintenance.rs#L932-L1155).

### Journaled COW round design

Each round performs an **atomic copy-on-write relocation** of a batch of blocks:

1. **Plan units**: All inodes are decoded into [`RelocUnit`](repo://src/disk/maintenance.rs#L1163-L1185) structures. Each unit represents either:
   - A contiguous payload run (direct block, or a `ChunkEntry` run for seekable 64K files)
   - An indirect pointer block (SIB, DIB, TIB)
   Every unit knows its `curr_start` (current physical block), `target_start` (desired contiguous block), `block_count`, and an `owner` enum identifying which inode slot or indirect table entry must be updated.

2. **Select movable batch**: From pending units, pick those whose `target_start..target_start+block_count` is currently free in an **in-memory allocation bitmap mirror** ([`alloc_bm_bytes`](repo://src/disk/maintenance.rs#L1283)), and whose WAL transaction estimate fits within half the journal ring (`max_payload_per_tx`). If no unit qualifies because a target is blocked by another pending unit's *source* range, a **cycle breaker** selects a blocker and evacuates it to scratch space disjoint from a pinned **goal unit**'s target range ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1320-L1390)).

3. **Copy payload**: For each unit in the batch, `copy_block` copies `block_count` blocks from `curr_start` to `target_start` ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1400-L1415)). In `Strict` durability mode, destination ranges are `flush_range` synced before WAL commit.

4. **Stage WAL ops**: Metadata updates are staged into a single transaction:
   - `WriteInode` for inodes whose direct/indirect pointers changed
   - `WriteBlockSlice` for indirect block pointer slots (SIB/DIB/TIB entries)
   - `SetDataBitmapRange` alloc for destination, free for source
   - `ChunkEntry` rewrites embed the new `start_block` while preserving `block_count`, `flags`, `compressed_len` ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1420-L1500))

5. **Commit WAL**: `commit_journal_tx` writes the transaction to the journal ring and, in `Strict` mode, issues a two-barrier durable commit (frame → header) ([`commit_journal_tx`](repo://src/disk.rs#L3510-L3620)). Non-strict modes use a fast append.

6. **Apply in-place**: `apply_journal_ops` replays the same ops against live metadata, updating inode pointers, indirect blocks, and the on-disk data bitmap ([`apply_journal_ops`](repo://src/disk.rs#L3622-L3665)).

7. **Advance mirrors**: The in-memory allocation bitmap (`alloc_bm_bytes`) is updated: clear source range, set destination range; `RelocUnit.curr_start` becomes `target_start`; `indirect_blocks` indices are updated ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1515-L1545)).

8. **Sync metadata & checkpoint**: Modified ranges (data bitmap, inodes, indirect blocks, payload destinations in range-async modes) are synced per `DurabilityMode`. The WAL ring is checkpointed (discarding applied transactions) before the next round ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1550-L1590)).

Rounds repeat until `pending` is empty. Finally, `free_block_hint` is advanced, `dir_cache` block IDs are remapped, and payload/inode caches are invalidated ([`remap_dir_cache_and_clear_payloads`](repo://src/disk/maintenance.rs#L1790-L1805)).

### Legacy in-place path

`defragment_inplace_legacy` builds a complete `old_to_new` permutation map for all blocks, then executes a cycle-aware block permutation using a scratch buffer for cycle leaders ([`defragment_inplace_legacy`](repo://src/disk/maintenance.rs#L932-L1155)). It updates inode pointers, indirect block contents, and the data bitmap in one pass without journaling. This path is used only on non-journaled images.

### Seekable 64K ChunkEntry handling

Seekable files (`INODE_FLAG_SEEKABLE_64K`) store packed `ChunkEntry` values in pointer slots instead of raw block IDs. Both defrag paths expand these entries into contiguous block runs for target planning:

- **Safe path**: `collect_inode_block_layout` expands `ChunkEntry` into individual blocks for the `payload_blocks` list ([`collect_inode_block_layout`](repo://src/disk/maintenance.rs#L186-L212)). When rewriting, the original `ChunkEntry` config (chunk size, flags, compressed length) is preserved in `file_meta_list` and passed to `write_data_with_filters`.

- **Legacy in-place**: `collect_inode_block_layout` expands entries; `old_entry_to_new` maps each packed `ChunkEntry` value to a new packed value with updated `start_block` ([`defragment_inplace_legacy`](repo://src/disk/maintenance.rs#L970-L985)).

- **Journaled in-place**: `RelocUnit.chunk_entry` holds the original entry; the WAL stages a `WriteInode` (for direct slots) or `WriteBlockSlice` (for indirect slots) with the new packed value constructed via `ChunkEntry::new(new_start, block_count, flags, compressed_len)` ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1430-L1450)).

This preserves seekable file semantics: the logical chunk boundaries and compression metadata remain identical, only the physical start block changes.

## Auto-defrag coordinator

[`AutoDefragController`](repo://src/auto_defrag.rs#L169-L215) runs a daemon thread (`oifs-auto-defrag`) that holds a `Weak<InnerLock>` so it never keeps a `DiskManager` alive past its last owner.

### Configuration

[`AutoDefragConfig`](repo://src/auto_defrag.rs#L16-L50) controls:
- `enabled`: Whether the worker runs (default `false`)
- `fragmentation_threshold`: Ratio above which a pass triggers (default `0.25`, clamped to `0.0..=1.0`, `NaN` sanitized to default)
- `check_interval`: Measurement period (default 300s, minimum 10ms to prevent hot loops)
- `min_free_blocks`: Skip pass if fewer free blocks exist (default 0)
- `allow_journaled`: Permit in-place defrag on WAL-enabled images (default `true`)

[`sanitized()`](repo://src/auto_defrag.rs#L68-L82) normalizes the config: replaces `NaN` threshold with default, clamps threshold, raises sub-minimum intervals.

### Worker loop

The worker ([`run_worker`](repo://src/auto_defrag.rs#L330-L385)):
1. Sleeps on a `Condvar` with timeout = `check_interval`, woken early on config change or shutdown.
2. Upgrades `Weak<InnerLock>`; if upgrade fails (manager dropped), exits.
3. Takes a **read lock** and calls `analyze_fragmentation_on` ([`run_once`](repo://src/auto_defrag.rs#L255-L278)).
4. Checks skip conditions ([`skip_reason`](repo://src/auto_defrag.rs#L280-L305)):
   - `fragmentation_ratio < threshold`
   - `free_blocks < min_free_blocks`
   - Journaled image but `allow_journaled == false`
5. If not skipped, takes a **write lock** and calls `defragment_inplace_on` (journaled or legacy path).
6. Records stats: `checks`, `passes`, `skipped`, `errors`, `last_fragmentation_ratio`, `last_pass` (`DefragStats`), `last_error`.

### Shutdown

[`shutdown()`](repo://src/auto_defrag.rs#L234-L240) signals stop, notifies the condvar, and joins the thread. It is called from `DiskManager` drop via the owned `AutoDefragController`, ensuring the worker exits promptly when the last handle closes.

## DefragStats

Both `defragment_safe` and `defragment_inplace_on` return [`DefragStats`](repo://src/disk.rs#L230-L245):

- `files_processed`: Regular files relocated (directories excluded)
- `bytes_moved`: Total payload bytes copied
- `blocks_freed`: Reduction in `free_runs` count (`stats_before.free_runs - stats_after.free_runs`), approximating contiguous free runs gained
- `frag_before`: Fragmentation ratio before defrag
- `frag_after`: Fragmentation ratio after defrag (typically `0.0` when fully compacted)

## Shift-table collapse for chunk tables

[`shift_table_collapse`](repo://src/disk/transfer.rs#L504-L537) is a zero-allocation slice operation that collapses a half-open unit range `[start_unit..start_unit+remove_units)` out of a logical block/chunk pointer table (used by seekable 64K files), shifting trailing entries left and returning removed non-zero entries for block reclamation. The core [`shift_table_collapse_slice`](repo://src/disk/transfer.rs#L498-L528) operates on `&mut [u64]` with no allocations. This is used by punch/truncate paths to compact chunk tables after hole punching or truncation.

## Journal interaction during defrag

- **Safe defrag**: Before snapshotting, the live image's WAL is checkpointed (`checkpoint_journal`, `sync_journal_region`) so the copy captures a clean state ([`defragment_safe`](repo://src/disk/maintenance.rs#L550-L575)). The temp image opens with a fresh WAL; no journal operations are needed during the rebuild since it's a new image. The atomic swap replaces the entire image including its journal region.

- **In-place journaled defrag**: Every round commits a bounded WAL transaction via `commit_journal_tx`. Metadata updates are applied via `apply_journal_ops` *after* commit, ensuring crash recovery replays the same ops. The WAL ring is checkpointed between rounds once the in-place metadata is durable per `DurabilityMode`. In `Strict` mode, `sync_mutation_ranges` flushes all mutated ranges (data bitmap, inodes, indirect blocks, payload destinations) before checkpoint. In range-async modes, dirty pages remain in page cache and the ring is retained for mount-time recovery.

## Invariants and failure semantics

| Scenario | Safe Mode | In-Place Journaled |
|----------|-----------|---------------------|
| Power loss during copy | Original intact; temp discarded | WAL recovery replays committed rounds; uncommitted round lost |
| Power loss during atomic rename | POSIX `rename` is atomic; either old or new image | N/A (no rename) |
| Power loss during metadata apply | N/A (metadata built in temp) | WAL replay re-applies committed tx; idempotent |
| Verification failure | Temp unlinked; original untouched | `verify_integrity` runs after all rounds; failure returns error but image is consistent (WAL ensures metadata matches applied ops) |
| OOM during file rewrite | Bounded 256 KiB scratch; one file at a time | Payload copy is block-at-a-time; WAL transaction bounded by half ring size |

## Extension points

- **Custom defrag modes**: Add variants to `DefragMode` and dispatch in `defragment`.
- **Auto-defrag policies**: `AutoDefragConfig` can be extended with time-of-day windows, I/O priority, or per-mount thresholds.
- **Defrag callbacks**: `DiskManager::defragment` could accept a progress callback for long-running safe defrags.
- **Chunk table compaction**: `shift_table_collapse` is public and can be used by external tools for seekable file maintenance.

## Related pages

- [Block Allocation](../architecture/block_allocation.md) — Contiguous allocation hints used by defrag
- [Journal](../architecture/journal.md) — WAL structure and commit protocol
- [Defragmentation Workflow](../workflows/defragmentation_workflow.md) — Step-by-step operational guide
