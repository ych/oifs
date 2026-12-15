---
type: "Reference"
title: "Defragmentation"
description: "Documents online defragmentation: fragmentation analysis, extent relocation, CoW-aware compaction, and the auto-defrag coordinator."
tags: ["defragmentation", "fragmentation-analysis", "copy-on-write", "wal", "auto-defrag", "seekable-chunks"]
openwiki_generated: true
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-a249d539653d0c5ebcb1b76c
    resource: repo://tests/defrag_seekable_chunk_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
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

### 1. Snapshot creation

The entire active image file is copied byte-for-byte directly from the `ImageBacking` using `read_exact_at` / `file_write_all_at` ([`defragment_safe`](repo://src/disk/maintenance.rs#L582-L604)), not via `std::fs::copy`. The destination defaults to `.{name}.defrag.{pid}.{seq}.tmp` when no output path is provided. This guarantees that if the defragmentation process is killed mid-stream, the original image file remains untouched and uncorrupted.

### 2. Inode scan and metadata preservation

The temporary image is opened via `DiskManager::open_with_key_and_storage_mode` ([`defragment_safe`](repo://src/disk/maintenance.rs#L606)), preserving the encryption key and storage mode from the original image. Using [`BitmapRef::for_each_set_bit`](repo://src/bitmap.rs#L94-L108), all allocated inode indices are collected from `inode_bitmap_block` ([`defragment_safe`](repo://src/disk/maintenance.rs#L612-L618)):

- **Directories**: Directory blocks cannot simply be moved without updating parent pointer graphs, so directory block addresses are harvested via `collect_inode_block_layout` and staged in `directory_blocks` ([`defragment_safe`](repo://src/disk/maintenance.rs#L620-L624)).
- **Regular Files**: For each file with `size > 0` or any allocated blocks, the file's exact compression status (`CompressionMode::Always`, `CompressionMode::Never`, or `CompressionMode::Seekable`) and pre-compression filter configuration ([`FilterConfig`]: `typesize`, `delta`, `shuffle`, `bitshuffle`) are recorded ([`defragment_safe`](repo://src/disk/maintenance.rs#L626-L635)). **Seekable 64K chunked files** are detected by `INODE_FLAG_SEEKABLE_64K` and their `CompressionMode::Seekable` config is preserved.
- **Inode Reset**: The inode on disk is zeroed out (`size = 0`, `compressed_size = 0`, `blocks = [0; 12]`, `triple_indirect = 0`) via `write_inode` ([`defragment_safe`](repo://src/disk/maintenance.rs#L637-L644)), freeing the blocks for contiguous reassignment.

### 3. Bitmap reset

The entire data bitmap of the temporary image is wiped using `bitmap_slice.fill(0)` ([`defragment_safe`](repo://src/disk/maintenance.rs#L662)). Then, only the preserved directory block IDs (`directory_blocks`) are re-marked as allocated ([`defragment_safe`](repo://src/disk/maintenance.rs#L664-L671)). All other data blocks become completely free and unallocated.

### 4. Contiguous file rewrite (streaming, bounded memory)

Files are streamed one-by-one from the original (still-locked) image into the temporary image using `read_data_internal` and `write_data_with_filters` ([`defragment_safe`](repo://src/disk/maintenance.rs#L684-L692)). This avoids loading entire files into memory and preserves the exact compression mode and filter configuration recorded in step 2. Seekable 64K chunked files are rewritten using their `CompressionMode::Seekable` path, which allocates contiguous runs for each chunk via `allocate_contiguous`.

### 5. Flush, verify, and atomic swap

The temporary image is flushed, its fragmentation is re-measured, and a full `verify_integrity` (fsck) pass runs ([`defragment_safe`](repo://src/disk/maintenance.rs#L694-L712)). Only if the filesystem is clean does the atomic rename proceed: the temp file is opened with `O_NOFOLLOW`, its identity verified against the original snapshot, then `std::fs::rename` swaps it into place ([`defragment_safe`](repo://src/disk/maintenance.rs#L714-L754)). The parent directory is synced, and the live `DiskManager` handle reloads from disk (`reload_from_disk`), clearing all caches and bumping inode generations. On any verification failure, the temp file is unlinked and the original image is left completely untouched.

## In-place WAL-atomic defragmentation (COW)

[`defragment_inplace_on`](repo://src/disk/maintenance.rs#L707-L812) reorganizes blocks directly within the live image. On journaled images it uses a **round-based copy-on-write** algorithm; on non-journaled images it falls back to a **legacy cycle-aware permutation** with no crash safety.

### Journaled path: round-based COW with WAL transactions

[`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1028-L1784) executes as follows:

```mermaid
sequenceDiagram
    participant DM as DiskManager
    participant WAL as Journal Ring
    participant BM as Bitmap Mirror
    DM->>DM: Quiesce (drain async, flush, checkpoint WAL)
    DM->>DM: Collect all inodes, assign contiguous targets
    loop Each Round
        DM->>BM: Select relocatable units with FREE targets
        DM->>DM: Copy payload blocks to free destinations
        DM->>DM: Flush destination blocks (Strict mode)
        DM->>WAL: Stage metadata ops (pointer updates, bitmap flips)
        DM->>WAL: Commit single bounded transaction
        DM->>DM: Apply via apply_journal_ops
        DM->>BM: Advance in-memory allocation bitmap mirror
        DM->>DM: Sync metadata per DurabilityMode
        DM->>WAL: Checkpoint WAL ring
    end
    DM->>DM: Verify integrity (fsck)
```

**Phase 0 – Quiesce**  
Drains pending async ranges, flushes dirty pages, and checkpoints the WAL ring to `used() == 0` so the ring is clean before the first round ([`defragment_inplace_on`](repo://src/disk/maintenance.rs#L725-L748)).

**Phase 1 – Target assignment**  
All allocated inodes are collected in one pass (directories first, then regular files, then others) without thrashing `inode_cache` ([`defragment_inplace_on`](repo://src/disk/maintenance.rs#L750-L780)). For each inode, `collect_inode_block_layout` expands all block pointers—including **seekable 64K `ChunkEntry` runs**—into their constituent physical blocks ([`collect_inode_block_layout`](repo://src/disk/maintenance.rs#L337-L430)). Contiguous target addresses are assigned sequentially from `data_block_start`, building an `old_to_new` map for every block (payload and indirect).

**Phase 2 – Round-based COW passes**  
Each **RelocUnit** represents a contiguous run (single block or multi-block seekable chunk run) with its current start, block count, target start, owner metadata, and optional `chunk_entry` ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1040-L1070)). The algorithm maintains an in-memory `alloc_bm_bytes` mirror of the data bitmap.

- **Unit selection**: Iterates pending units; selects those whose target range is currently free in the bitmap mirror and whose estimated WAL payload fits within half the journal ring.
- **Cycle breaking**: If all remaining units have occupied targets, picks a **pinned goal** and evacuates the smallest blocker to a high-address scratch run disjoint from the goal's target range using `find_free_run_avoiding`.
- **Payload copy**: Copies each selected unit's blocks to its free destination via `copy_block`; flushes destination ranges in Strict mode.
- **WAL staging**: Stages metadata ops into a single transaction:
  - Pointer updates: `WriteInode` for inode direct/SIB/DIB/TIB slots; `WriteBlockSlice` for indirect block slots. For seekable chunks, the new slot value is a rebuilt `ChunkEntry` with `start_block = target_start`, preserving `block_count`, `flags`, `compressed_len`.
  - Bitmap flips: `SetDataBitmapRange { start, count, allocated: true }` for destinations; `allocated: false` for sources.
  - Indirect block relocations: staged as full-block `WriteBlockSlice` when the indirect block itself moves.
- **Commit & apply**: Commits the bounded WAL transaction, applies via `apply_journal_ops`, updates the in-memory bitmap mirror, and updates `RelocUnit.curr_start` and `chunk_entry` to the new location.
- **Sync & checkpoint**: Syncs metadata ranges per `DurabilityMode`; checkpoints the WAL ring (full checkpoint in Strict mode, header-only otherwise) before the next round reuses the freed source blocks.

**Phase 3 – Finalization**  
Updates `free_block_hint`, remaps directory cache block IDs via `remap_dir_cache_and_clear_payloads`, bumps inode generations, clears payload caches, and runs `verify_integrity` before returning.

### Non-journaled path: legacy cycle-aware permutation

[`defragment_inplace_legacy`](repo://src/disk/maintenance.rs#L819-L1026) assigns targets identically, then performs a direct block permutation using a single scratch buffer to rotate cycles. It rebuilds the data bitmap as a contiguous prefix `[0..used_blocks)`. **No crash safety**: a mid-permutation crash can leave the image inconsistent. This path is only used on non-journaled images.

## Seekable 64K chunked files and defragmentation

Files created with `CompressionMode::Seekable { chunk_size: 65536, ... }` set `INODE_FLAG_SEEKABLE_64K` on their inode. Their pointer slots (direct, SIB, DIB, TIB) store packed `ChunkEntry` values instead of raw block IDs. A `ChunkEntry` encodes `(start_block: u32, block_count: u16, flags: u8, compressed_len: u32)` in 64 bits.

### Handling during defragmentation

Both defragmentation paths treat seekable files specially:

1. **Collection** (`collect_inode_block_layout`, [`repo://src/disk/maintenance.rs#L337-L430`](repo://src/disk/maintenance.rs#L337-L430)):  
   When `is_seekable` is true, each non-zero pointer slot is decoded as a `ChunkEntry`. The run `start_block .. start_block + block_count` is expanded into individual block IDs for target planning, with boundary validation against the data area.

2. **Target assignment** (journaled: [`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1100-L1180); legacy: [`defragment_inplace_legacy`](repo://src/disk/maintenance.rs#L860-L890)):  
   A new contiguous run of equal `block_count` is allocated at the next target address. The `old_to_new` map records the mapping for every block in the run. A parallel `old_entry_to_new` (legacy) or `RelocUnit.chunk_entry` (journaled) records the new packed `ChunkEntry` value with `start_block = target_start`, preserving `block_count`, `flags`, `compressed_len`.

3. **Rewrite** (safe: [`defragment_safe`](repo://src/disk/maintenance.rs#L626-L635); journaled: WAL `WriteInode`/`WriteBlockSlice` with rebuilt `ChunkEntry`):  
   The inode's pointer slot is updated to the new packed value. In the journaled path, the `chunk_entry` field of `RelocUnit` carries the new `ChunkEntry` through the round, and the staged WAL op writes the rebuilt 64-bit value.

4. **Verification**: `defrag_seekable_chunk_test.rs` exercises both safe and in-place modes, confirming content preservation and fsck cleanness after relocation ([`repo://tests/defrag_seekable_chunk_test.rs`](repo://tests/defrag_seekable_chunk_test.rs)).

### Chunk table compaction (`shift_table_collapse`)

When a seekable file is truncated or a range is punched, [`shift_table_collapse`](repo://src/disk/transfer.rs#L3800-L3900) shifts the logical chunk-entry table left to remove gaps, and `punch_table_slot` frees the corresponding physical extents via `SetDataBitmapRange { allocated: false }`. This keeps the chunk table dense and avoids fragmentation within the file's logical layout.

## Auto-defragmentation coordinator

The background [`AutoDefragController`](repo://src/auto_defrag.rs) runs a daemon thread that periodically measures fragmentation and triggers in-place passes.

### Configuration (`AutoDefragConfig`)

| Field | Default | Purpose |
|-------|---------|---------|
| `enabled` | `false` | Master switch; `set_auto_defrag` starts/stops the worker |
| `fragmentation_threshold` | `0.25` | Trigger ratio. `NaN` → default; clamped to `[0.0, 1.0]` in `sanitized()` |
| `check_interval` | `300s` | Period between measurements. Raised to `10ms` minimum (`MIN_CHECK_INTERVAL`) in `sanitized()` |
| `min_free_blocks` | `0` | Skip pass if free blocks < this (avoids stalling on near-full images) |
| `allow_journaled` | `true` | If `false`, skips passes on WAL-enabled images |

### Worker behavior

The worker holds only `Weak<InnerLock>` and exits cleanly when the last `DiskManager` is dropped ([`run_worker`](repo://src/auto_defrag.rs#L323-L368)). On each tick:

1. Measures fragmentation via `analyze_fragmentation_on`.
2. Skips if ratio < threshold, free blocks < `min_free_blocks`, or journaled + `!allow_journaled`.
3. Runs `defragment_inplace_on` (WAL-atomic COW on journaled images).
4. Records stats: `checks`, `passes`, `skipped`, `errors`, `last_fragmentation_ratio`, `last_pass`, `last_error`.

### Threshold guidance

| Threshold | Behavior |
|-----------|----------|
| 0.10–0.15 | Aggressive; keeps free space highly contiguous for seekable 64K workloads |
| **0.25 (default)** | Balanced; triggers before fragmentation impacts allocation latency |
| 0.40+ | Conservative; only defragments when free space severely scattered |

### Scheduling considerations

- Worker takes the **inner write lock** for the entire pass, serializing against all metadata mutations.
- On journaled images, each round commits a WAL transaction; pass duration scales with `used_blocks` but is broken into bounded transactions.
- Set `min_free_blocks` to at least the largest file expected to be written contiguously (e.g., `16384` for 64 MiB files at 4 KiB blocks).
- Auto-defrag is **automatically disabled** on read-only mounts.

## Cross-image CoW extent migration (transfer/splice subsystem)

While defragmentation rewrites blocks within a single image, the **transfer/splice subsystem** ([`src/disk/transfer.rs`](repo://src/disk/transfer.rs)) provides a 3-tier **zero-copy CoW extent cloning** pipeline used by `transfer_file_to`, `splice_range_to`, and `clone_image`:

```mermaid
flowchart TD
    A[Transfer Request] --> B{Encrypted?}
    B -->|Yes| C[Logical Re-encode]
    B -->|No| D[Plan Splice Partition]
    D --> E[Head: Logical RW]
    D --> F[Body: 3-Tier Fast Path]
    D --> G[Tail: Logical RW]
    F --> H{Tier 1: Reflink}
    H -->|Supported| I[ioctl FICLONERANGE]
    H -->|EOPNOTSUPP/ENOTTY/EXDEV/ENOSYS| J{Tier 2: copy_file_range}
    J -->|Supported| K[In-kernel copy]
    J -->|No| L[Tier 3: RawBlockCopy]
    L --> M[pread/pwrite extents]
```

### Three tiers

1. **Tier 1 — Reflink** (`TransferMethod::Reflink`): Linux `ioctl(FICLONERANGE)` clones extents between two `.img` files on Btrfs, XFS (`reflink=1`), bcachefs, NFSv4.2, Lustre Lreflink. Zero-copy, zero-space, CoW semantics.
2. **Tier 2 — CopyFileRange** (`TransferMethod::CopyFileRange`): Linux `copy_file_range(2)` copies data in-kernel without userspace bounce buffers (ext4, cross-OST Lustre).
3. **Tier 3 — RawBlockCopy** (`TransferMethod::RawBlockCopy`): Portable `pread`/`pwrite` of raw compressed extents, skipping Zstd decompression, inverse SIMD filters, and re-compression.

### Encryption boundary

If either source or destination image is encrypted (independent Argon2id salts, inode-bound AEAD AAD), the pipeline forces `TransferMethod::LogicalReencode` (decrypt + re-encrypt) because raw extents are bound to the source inode's encryption context.

### Splice partition (Head/Body/Tail)

`plan_splice_partition` aligns sub-range copies to 4 KiB (uncompressed) or 64 KiB (seekable) boundaries. The aligned `Body` uses the 3-tier fast path; unaligned `Head`/`Tail` use logical read-modify-write. `shift_table_collapse` and `punch_table_slot` implement `CollapseRange` / `PunchHole` trim modes by shifting logical pointer/chunk tables left and freeing removed extents.

### Relevance to defragmentation

Although the in-place defragmenter copies blocks via `copy_block` (not reflink), the same `ChunkEntry` rebase logic, logical run coalescing (`coalesce_logical_runs`), and indirect block pointer rewriting are shared. A future optimization could use `FICLONERANGE` to clone a file's extents into a temporary image during safe defrag, but the current bounded-memory stream-rewrite is simpler and works on all storage backends.

## Integrity verification (`verify_integrity` / fsck)

[`DiskManager::verify_integrity`](repo://src/disk/maintenance.rs#L1590-L1595) performs a structural consistency check equivalent to `fsck`. It traverses the directory tree from the root inode, records all referenced inodes and data blocks in compact `u64` bitsets, and compares against the on-disk allocation bitmaps ([`verify_integrity_on`](repo://src/disk/maintenance.rs#L1597-L1780)).

### Five corruption categories

| Category | `FsckReport` field | Definition |
|----------|-------------------|------------|
| Orphan Inodes | `orphan_inodes` | Allocated in inode bitmap, not referenced by any directory |
| Leaked Blocks | `leaked_blocks` | Allocated in data bitmap, not mapped by any inode |
| Missing Blocks | `missing_blocks` | Referenced by inode, but free in data bitmap (**critical**) |
| Cross-Linked Blocks | `cross_linked_blocks` | Block mapped by > 1 inode (**critical**) |
| Corrupted Inodes | `corrupted_inodes` | Allocated inode fails format decoding or CRC32C verification |

`is_clean` is true only when all five vectors are empty. The CLI command `oifs fsck` and IPC `IpcRequest::VerifyIntegrity` expose this report.

## Invariants and failure semantics

| Invariant | Enforced by |
|-----------|-------------|
| Original image unmodified until atomic rename succeeds | Safe defrag copies to temp first; rollback on any failure |
| Journaled in-place defrag never loses data on crash | WAL orders payload copies before metadata commits; checkpoint retires each round |
| Seekable `ChunkEntry` runs stay contiguous | `allocate_contiguous` for new runs; `RelocUnit.block_count` moves whole run atomically |
| Auto-defrag never keeps a `DiskManager` alive | Worker holds `Weak<InnerLock>`; exits on upgrade failure |
| No hot loop regardless of config | `MIN_CHECK_INTERVAL = 10ms` enforced in `sanitized()` |
| `NaN` threshold never reaches worker | Replaced by `DEFAULT_FRAGMENTATION_THRESHOLD` in `sanitized()` |

### Failure modes

- **Safe defrag**: Any I/O error, verification failure, or rename error triggers rollback (temp unlinked). Active handle is **not** reloaded.
- **In-place COW**: Crash mid-round leaves WAL with committed transaction for that round only. On replay, round's updates are reapplied (idempotent) and next round starts from new state.
- **Legacy in-place**: Crash mid-permutation can leave image inconsistent. Only used on non-journaled images.
- **Auto-defrag**: Errors increment `errors` and store `last_error`; worker continues on next tick.
