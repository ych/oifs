---
type: "Reference"
title: "Online Defragmentation"
description: "Documents online defragmentation: fragmentation analysis, extent relocation, CoW-aware compaction, and the auto-defrag coordinator."
tags: ["defragmentation", "fragmentation-analysis", "copy-on-write", "wal", "auto-defrag", "seekable-chunks"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-a249d539653d0c5ebcb1b76c
    resource: repo://tests/defrag_seekable_chunk_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

## Responsibility and ownership

Defragmentation and space reorganization logic reside entirely within [`DiskManager`](repo://src/disk.rs). It evaluates disk layout health through [`analyze_fragmentation`](repo://src/disk/maintenance.rs#L137-L166), which measures free-block scattering across physical data space. Defragmentation execution is exposed via [`DiskManager::defragment`](repo://src/disk/maintenance.rs#L460-L530), supporting two operational modes:

- `DefragMode::Safe` (default): An out-of-place reorganization in a temporary image followed by transactional verification and a single atomic rename to swap images.
- `DefragMode::InPlace`: Direct WAL-atomic modification of the existing image using round-based copy-on-write (COW) passes on journaled images; directories and files are relocated into currently free blocks with metadata updates committed through the journal. On non-journaled images it falls back to a legacy cycle-aware permutation with no crash safety.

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
    DM->>FS: Byte-for-byte copy to .defrag.tmp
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

### 1. Quiesce and snapshot creation

The live image is prepared by draining pending async ranges, flushing dirty pages, and checkpointing the WAL ring to `used() == 0` ([`defragment_safe`](repo://src/disk/maintenance.rs#L550-L575)). The entire active image file is then copied byte-for-byte directly from the `ImageBacking` using `read_exact_at` / `file_write_all_at` ([`defragment_safe`](repo://src/disk/maintenance.rs#L582-L604)), not via `std::fs::copy`. The destination defaults to `.{name}.defrag.{pid}.{seq}.tmp` when no output path is provided. The temp file is created with `O_CREAT | O_EXCL | O_NOFOLLOW` and locked exclusively so no external process can mount an unlocked swap target. This guarantees that if the defragmentation process is killed mid-stream, the original image file remains untouched and uncorrupted.

### 2. Inode scan and metadata preservation

All allocated inode IDs are collected from `inode_bitmap_block` using `BitmapRef::for_each_set_bit` ([`defragment_safe`](repo://src/disk/maintenance.rs#L610-L618)). [`plan_physical_relayout`](repo://src/disk/resize.rs#L469-L720) is then called to build a `PhysicalRelayoutPlan` that assigns contiguous target addresses for all live data:

- **Directories**: Directory blocks cannot simply be moved without updating parent pointer graphs, so directory block addresses are harvested and staged in the plan's `copy_runs` for verbatim copying.
- **Regular Files**: For each file with `size > 0` or any allocated blocks, the file's exact compression status (`CompressionMode::Always`, `CompressionMode::Never`, or `CompressionMode::Seekable`) and pre-compression filter configuration ([`FilterConfig`]: `typesize`, `delta`, `shuffle`, `bitshuffle`) are recorded in the plan's `updated_inodes`. **Seekable 64K chunked files** are detected by `INODE_FLAG_SEEKABLE_64K` and their `ChunkEntry` pointer slots are expanded into contiguous block runs for target planning.
- **Indirect Blocks**: SIB, DIB, and TIB blocks are also assigned new contiguous addresses and their rewritten contents (with remapped leaf pointers) are staged in `ind_blocks`.

### 3. Temp image initialization

The temporary image is opened via `DiskManager::open_with_key_and_storage_mode` preserving the encryption key and storage mode. Block 0 is copied verbatim from the source ([`defragment_safe`](repo://src/disk/maintenance.rs#L650-L654)). The data bitmap is wiped and only the preserved directory block IDs are re-marked as allocated ([`defragment_safe`](repo://src/disk/maintenance.rs#L662-L671)).

### 4. Data streaming and rewrite

Data runs are streamed via `copy_relayout_runs` ([`resize.rs`](repo://src/disk/resize.rs#L268-L467)) using a bounded 1 MiB scratch buffer. Rewritten indirect blocks are written, then all inode slots are regenerated via `build_inode_post_image` and written with their compacted inode and data bitmaps. If the image is journaled, a clean WAL region is written ([`defragment_safe`](repo://src/disk/maintenance.rs#L690-L710)).

### 5. Verification and atomic swap

The new image is re-opened, its superblock validated, and a full `verify_integrity` (fsck) pass runs. On success, `rename` atomically swaps the temp file over the source, the parent directory is synced, and the manager reloads state from disk ([`defragment_safe`](repo://src/disk/maintenance.rs#L712-L765)).

## In-place defragmentation

[`defragment_inplace`](repo://src/disk/maintenance.rs#L812-L930) reorganizes blocks directly within the existing image file. It operates in two mutually exclusive modes depending on whether the image has a WAL layout (`SuperBlock::has_journal_layout()`).

### Run classification and target planning

Both modes start by collecting all allocated inode IDs from the inode bitmap, then reading each inode via `read_inode_uncached` to avoid cache pollution. Inodes are classified into three buckets:

1. **Directories** (`dir_inodes`): Mode == Directory
2. **Regular files** (`file_inodes`): Mode == File AND (`size > 0` OR `compressed_size > 0` OR any `blocks[i] != 0` OR `triple_indirect != 0` OR `xattr_block != 0`)
3. **Other** (`other_inodes`): Everything else (empty files, symlinks, special files)

Each inode's block layout is collected via [`collect_inode_block_layout`](repo://src/disk/maintenance.rs#L501-L568), which handles:
- Direct blocks (slots 0-9)
- Single indirect (SIB, slot 10)
- Double indirect (DIB, slot 11)
- Triple indirect (TIB, `triple_indirect` field)
- Extended attributes (`xattr_block`)

For **seekable 64K chunked files** (`INODE_FLAG_SEEKABLE_64K`), pointer slots hold packed `ChunkEntry` values. The collector expands each `ChunkEntry` into its constituent contiguous block run and validates that all blocks fall within the data area.

### Journaling WAL-atomic in-place path (`defragment_inplace_journaled_cow`)

This is the default for WAL-enabled images ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1220-L1870)). It uses a **round-based copy-on-write algorithm**:

#### Relocation units

Every movable extent (file data run, directory block, indirect block, xattr block) becomes a `RelocUnit` with:
- `curr_start`: current physical block
- `block_count`: number of contiguous blocks (1 for metadata, run length for seekable chunks)
- `target_start`: desired contiguous target address
- `owner`: enum identifying *what* must be updated when the move completes:
  - `InodeDirect { inode_idx, slot }` — direct pointer in inode
  - `InodeSib { inode_idx }` — SIB pointer in inode
  - `InodeDib { inode_idx }` — DIB pointer in inode
  - `InodeTib { inode_idx }` — TIB pointer in inode
  - `InodeXattr { inode_idx }` — xattr pointer in inode
  - `IndirectSlot { parent_ind_idx, slot_idx }` — slot inside an indirect block
- `chunk_entry`: `Some(ChunkEntry)` if this unit is a seekable-chunk run (so the pointer slot can be rewritten with the new start block)
- `self_ind_idx`: `Some(index)` if this unit *is* an indirect block being moved (so its new address can be recorded for later pointer updates)

Target addresses are assigned sequentially from `data_block_start`:
1. Directory payload blocks and their indirect blocks
2. File payload blocks (including expanded seekable-chunk runs) and their indirect blocks
3. Xattr blocks

#### Round loop

Each round:
1. **Batch selection**: Finds a set of `RelocUnit`s whose *target* blocks are currently free in an in-memory mirror of the data bitmap. The batch size is capped so the resulting WAL transaction payload stays comfortably under half the journal ring capacity.
2. **Cycle breaking**: If no units can move because their targets are occupied by other pending units, the coordinator picks a "goal" unit (prioritizing a pinned goal from the previous round), finds a blocker overlapping the goal's target range, and evacuates the blocker to a scratch free run *disjoint* from the goal's target range. This guarantees progress even in the presence of dependency cycles.
3. **Payload copy**: Copies each selected unit's blocks from `curr_start` to the free `target_start` (or scratch address) using `backing.copy_block`. In `DurabilityMode::Strict`, destination ranges are flushed before the WAL commit.
4. **WAL staging**: Builds a single bounded WAL transaction containing:
   - `WriteInode` ops for every touched inode (with the fully rewritten inode slot)
   - `WriteBlockSlice` ops for every touched indirect block slot that must point to the new data locations
   - `SetDataBitmapRange(alloc=true)` for each newly occupied target run
   - `SetDataBitmapRange(alloc=false)` for each freed source run
   - Indirect block CRC seals via `seal_indirect_blocks_in_ops`
   Ops are coalesced via `coalesce_ops` to reduce transaction overhead.
5. **Commit**: Calls `commit_journal_tx` which writes the transaction to the WAL ring and syncs according to `DurabilityMode`.
6. **Apply**: Calls `apply_journal_ops` to materialize the metadata updates in-place (inode slots, indirect block slices, data bitmap).
7. **In-memory state update**: Updates the bitmap mirror, `curr_start` of moved units, and indirect block address map.
8. **Checkpoint**: Syncs metadata ranges per `DurabilityMode` and retires the WAL ring (`ring.checkpoint()`) so the next round can reuse the now-free source blocks.

The loop terminates when all units have `curr_start == target_start`. Finally, directory cache block IDs are remapped, payload caches cleared, and inode generation counters bumped.

### Legacy non-journaled path (`defragment_inplace_legacy`)

Used when the image has no WAL layout ([`defragment_inplace_legacy`](repo://src/disk/maintenance.rs#L932-L1218)). It builds the same `old_to_new` block mapping via target assignment but then performs a **cycle-aware permutation**:

1. Filters `old_to_new` to only entries where source ≠ destination.
2. Builds `occupied` (source blocks) and `incoming` (destination → source reverse map) sets.
3. Repeatedly:
   - If any source block's destination is currently free (not in `occupied`), moves it directly, freeing the source.
   - Otherwise, picks a cycle leader, reads its block into a one-block scratch buffer, walks the cycle copying each predecessor into its successor's slot, and writes the scratch buffer into the final slot.
4. Updates all inode pointers (`direct`, `SIB`, `DIB`, `TIB`, `xattr`) and indirect block slots using the `old_to_new` map.
5. Rewrites the data bitmap to mark `[0..used_blocks)` allocated.
6. Syncs per `DurabilityMode` (no WAL, no crash safety).

## AutoDefrag controller

The background coordinator lives in [`AutoDefragController`](repo://src/auto_defrag.rs#L165-L195). It owns a `Weak<InnerLock>` so it cannot keep a `DiskManager` alive after the last handle is dropped.

### Configuration (`AutoDefragConfig`)

[`AutoDefragConfig`](repo://src/auto_defrag.rs#L30-L82) controls the coordinator:

| Field | Purpose |
|-------|---------|
| `enabled: bool` | Whether the background worker runs |
| `fragmentation_threshold: f64` | Ratio above which a pass triggers (0.0–1.0, default 0.25) |
| `check_interval: Duration` | How often to measure (min 10 ms, default 300 s) |
| `min_free_blocks: u64` | Skip pass if fewer free blocks (default 0) |
| `allow_journaled: bool` | Allow in-place defrag on WAL-enabled images (default `true`) |

`sanitized()` normalizes the config: `NaN` threshold → default, clamp to `[0,1]`, interval < 10 ms → 10 ms. This prevents a `NaN` threshold from silently defragmenting on every tick (all comparisons against `NaN` are false) and a zero interval from becoming a hot loop.

### Worker loop

`run_worker` ([`auto_defrag.rs`](repo://src/auto_defrag.rs#L342-L398)) sleeps on a `Condvar` with the configured interval, wakes on config change or shutdown, upgrades the `Weak<InnerLock>`, and calls `run_once`.

`run_once` ([`auto_defrag.rs`](repo://src/auto_defrag.rs#L235-L278)):
1. Reads config; returns if disabled.
2. Calls `DiskManager::analyze_fragmentation_on(inner)` to get `FragmentationStats`.
3. Checks skip conditions via `skip_reason`:
   - Ratio below threshold
   - Free blocks below `min_free_blocks`
   - Image is journaled but `allow_journaled == false`
4. If not skipped, calls `DiskManager::defragment_inplace_on(inner)` (which selects the journaled or legacy path automatically).
5. Updates `AutoDefragStats`: `checks`, `passes`, `skipped`, `errors`, `last_fragmentation_ratio`, `last_pass` (`DefragStats`), `last_error`.

### Statistics (`AutoDefragStats`)

[`AutoDefragStats`](repo://src/auto_defrag.rs#L92-L105) accumulates:
- `checks`: number of fragmentation measurements
- `passes`: successful defragmentation passes
- `skipped`: passes skipped (not fragmented enough, too full, journaled but disabled)
- `errors`: failed passes
- `last_fragmentation_ratio`: most recent measurement
- `last_pass`: `DefragStats` of most recent successful pass
- `last_error`: message from most recent skip or failure

### Public API on `DiskManager`

- `auto_defrag_config() -> AutoDefragConfig`
- `set_auto_defrag(config: AutoDefragConfig)` — installs sanitized config; starts/stops worker
- `auto_defrag_stats() -> AutoDefragStats`
- `stop_auto_defrag()` — shuts down worker (also called on `Drop`)

## Integration points

| Component | Role |
|-----------|------|
| [`BitmapRef` / `Bitmap`](repo://src/bitmap.rs) | Streaming bitmap scan for fragmentation analysis |
| [`JournalRing`](repo://src/journal.rs) | WAL transaction commit, checkpoint, and metadata op application for journaled in-place defrag |
| [`plan_physical_relayout`](repo://src/disk/resize.rs#L469) | Safe mode target planning preserving compression/filter config and seekable-chunk runs |
| [`copy_relayout_runs`](repo://src/disk/resize.rs#L268) | Bounded-buffer streaming copy for safe mode |
| [`verify_integrity`](repo://src/disk/maintenance.rs#L2300) | Full fsck run before atomic swap (safe) and after in-place completion |
| `DurabilityMode` | Controls flush behavior (Lazy, RangeAsync, Strict) for both in-place paths |
| `INODE_FLAG_SEEKABLE_64K` | Detects chunked files; `ChunkEntry` expanded during block layout collection |

## Invariants and failure semantics

- **Safe mode**: Original image is never modified until `rename` succeeds. Temp file is locked exclusively (`O_EXCL | O_NOFOLLOW`). On any error, temp is unlinked; original is intact.
- **Journaled in-place**: Every round commits a single WAL transaction. Payload copies complete and are flushed *before* the WAL commit. Metadata updates are applied via the same WAL op applier used by normal mutations. WAL is checkpointed before the next round reuses freed source blocks. Crash between rounds leaves a consistent state (some blocks relocated, metadata committed for those rounds).
- **Legacy in-place**: No journaling, no crash safety. A crash mid-permutation can leave the data bitmap, inode pointers, and indirect blocks in an inconsistent state.
- **Auto-defrag**: Holds the inner write lock for the entire pass, serializing against all other writers. Worker exits when `DiskManager` is dropped (`Weak` upgrade fails).
- **Skip logic**: `allow_journaled = false` prevents background passes on WAL-enabled images, but manual `defragment(DefragMode::InPlace)` still runs the journaled path.
