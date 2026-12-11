---
type: workflow
title: Defragmentation Workflow
description: Step-by-step guide to analyzing filesystem fragmentation, executing safe defragmentation, running in-place WAL-atomic defragmentation, and configuring the background auto-defrag coordinator while maintaining data integrity.
tags: [defragmentation, fragmentation-analysis, safe-mode, in-place-mode, atomic-rename, wal, auto-defrag, workflow]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-11T00:48:14.755Z
sources:
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-bb40fa17bd09d24ebba1a72a
    resource: repo://tests/defrag_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-11T00:48:14.755Z" }
---

## Fragmentation Analysis

Before defragmentation, analyze the current layout to quantify fragmentation and determine if action is needed.

### Running Analysis

Analysis is performed via the `analyze_fragmentation` method on a `DiskManager` instance. This method scans the data bitmap in 64-bit word chunks to compute free-block statistics without modifying the filesystem.

**Programmatic (Rust):**
```rust
use oifs::disk::DiskManager;

let dm = DiskManager::open("/path/to/image.img", 0)?;
let stats = dm.analyze_fragmentation()?;
println!(
    "Free runs: {}, Largest free run: {}, Fragmentation ratio: {:.2}",
    stats.free_runs, stats.largest_free_run, stats.fragmentation_ratio
);
```

**Command-line (via `oifs`):**
```bash
oifs --image /path/to/image.img analyze
```
The `analyze` subcommand outputs fragmentation metrics including the fragmentation ratio (0.0 = optimal, 1.0 = maximally fragmented).

### Interpreting Results

The `FragmentationStats` structure provides:
- `total_blocks`: Total data blocks in the filesystem
- `used_blocks`: Number of allocated data blocks
- `free_blocks`: Number of free data blocks
- `free_runs`: Number of contiguous free block sequences. Higher values indicate more scattered free space.
- `largest_free_run`: Size of the largest contiguous free block chunk (in blocks).
- `avg_gap_size`: Average size of free runs (total gap size / free_runs).
- `fragmentation_ratio`: Computed as `(free_runs - 1) / max(free_blocks - 1, 1)`. A ratio > 0.25 typically warrants defragmentation (this is the default auto-defrag threshold).

**Evidence:** [`analyze_fragmentation_internal`](repo://src/disk/maintenance.rs#L150-L255) performs the 64-bit word scanning and ratio calculation.

---

## Safe Defragmentation Execution (Out-of-Place Rebuild)

OIFS performs defragmentation via an out-of-place rebuild to guarantee safety against crashes or power loss. The default `DefragMode::Safe` creates a temporary copy, rewrites files contiguously, and uses an atomic rename to swap images.

### Command-line Execution

Initiate safe defragmentation with the `defrag` subcommand:
```bash
oifs --image /path/to/image.img defrag
```
To explicitly specify safe mode:
```bash
oifs --image /path/to/image.img defrag --mode safe
```
Progress and results are printed to stdout, including:
- Files processed
- Fragmentation ratio before/after
- Bytes moved

### Programmatic Execution

```rust
use oifs::disk::{DefragMode, DiskManager};

let dm = DiskManager::open("/path/to/image.img", 0)?;
let stats = dm.defragment("/path/to/image.img", DefragMode::Safe, None)?;
println!(
    "Defragged {} files. Fragmentation: {:.2} -> {:.2}",
    stats.files_processed, stats.frag_before, stats.frag_after
);
```

The `defragment` method returns a `DefragStats` struct containing:
- `files_processed`: Number of regular files defragmented
- `bytes_moved`: Total bytes rewritten
- `blocks_freed`: Approximate free runs eliminated (`frag_before.free_runs - frag_after.free_runs`)
- `frag_before`: Fragmentation ratio prior to defragmentation
- `frag_after`: Fragmentation ratio after defragmentation

**Evidence:** [`DefragStats`](repo://src/disk.rs#L230-L242) and [`defragment`](repo://src/disk/maintenance.rs#L508-L570).

### Safe Mode Implementation Details

Safe defragmentation (`defragment_safe`) follows a multi-phase process:

1. **Quiesce and Snapshot**: Drains pending async writes, flushes the backing, and checkpoints the WAL (if journaled). Takes an exclusive write lock and copies the entire image byte-for-byte to a temporary file (`.<name>.defrag.<pid>.<seq>.tmp`).

2. **Collect Metadata**: Opens the temporary copy, reads all allocated inodes, extracts directory blocks (to preserve parent-pointer graphs), and collects file data, compression mode, and filter configuration for each regular file. Inodes are cleared of block pointers in the temp image.

3. **Clear and Reinitialize Bitmap**: Clears the data bitmap in the temp image and re-marks only the preserved directory blocks as allocated. All other blocks become free for contiguous reassignment.

4. **Stream Files Contiguously**: Writes each file's data sequentially from the original (locked) image into the temp image using the original compression mode and filter settings. Uses sequential hint-based allocation (`free_block_hint`) starting from the first data block.

5. **Verify Integrity**: Flushes the temp image, runs fragmentation analysis and a full `fsck` (`verify_integrity`) on the temp image. Aborts if either check fails.

6. **Atomic Swap**: Opens the temp file with `O_NOFOLLOW`, validates its identity, acquires an exclusive lock, then atomically renames:
   - Original image → `<original>.old`
   - Temp image → Original image
   The parent directory is synced. The live `DiskManager` handle is then swapped to the new backing in-place.

---

## In-Place WAL-Atomic Defragmentation

`DefragMode::InPlace` performs defragmentation directly within the existing image file without creating a temporary copy. It is faster and uses less disk space but requires the image to be WAL-enabled (journaled) for crash safety.

### Command-line Execution

```bash
oifs --image /path/to/image.img defrag --mode inplace
```

**Warning**: In-place mode directly modifies the image. The CLI prints a warning and waits 3 seconds before proceeding, allowing cancellation with Ctrl+C.

### Programmatic Execution

```rust
use oifs::disk::{DefragMode, DiskManager};

let dm = DiskManager::open("/path/to/image.img", 0)?;
let stats = dm.defragment("/path/to/image.img", DefragMode::InPlace, None)?;
println!(
    "Defragged {} files. Fragmentation: {:.2} -> {:.2}",
    stats.files_processed, stats.frag_before, stats.frag_after
);
```

### In-Place Implementation Details

The in-place path has two variants depending on whether the image has a WAL journal:

#### Legacy In-Place (Non-Journaled)
Uses a cycle-aware permutation algorithm to move blocks directly to their target locations:
1. Collects all active inodes and computes contiguous target locations for all payload and indirect blocks.
2. Builds a permutation map from old block IDs to new block IDs.
3. Executes block moves using a cycle-breaking algorithm with a scratch block to resolve dependency cycles.
4. Updates inode block pointers and indirect block contents in-place.
5. Rebuilds the data bitmap via `set_range` on the used block prefix.
6. Updates `free_block_hint`, remaps directory cache entries, bumps inode generations, and clears payload caches.

#### WAL-Atomic In-Place (`defragment_inplace_journaled_cow`)
This is the crash-safe in-place mode used when the image has a journal layout (`superblock.has_journal_layout()`). It uses a **round-based copy-on-write (COW) protocol** with WAL transactions:

1. **Pre-defrag Quiesce**: Drains pending async ranges, flushes dirty pages, checkpoints the WAL ring to head (clearing it).

2. **Build Relocation Units**: Scans all inodes and creates `RelocUnit` entries for each block run (including seekable 64K `ChunkEntry` spans) and each indirect block. Computes target locations sequentially from `data_block_start`. Directory blocks are placed first, then regular files.

3. **Round-Based COW Loop**: While units remain that need moving:
   - **Select Batch**: Chooses a set of units whose target ranges are currently free in an in-memory allocation bitmap mirror. Batch size is bounded so the WAL transaction fits in half the journal ring.
   - **Cycle Breaker**: If no unit can move (target occupied by another pending unit), evicts a blocker to a "scratch" free run disjoint from a pinned goal's target range.
   - **Copy Payloads**: Copies source blocks to free destination blocks. In `Strict` durability mode, flushes destination ranges before WAL commit.
   - **Stage WAL Ops**: Builds metadata operations without modifying live state:
     - `WriteInode` for inodes with updated direct/indirect pointers
     - `WriteBlockSlice` for indirect block pointer updates
     - `SetDataBitmapRange` (allocate destination, free source)
   - **Commit WAL**: Commits a single bounded transaction governed by `DurabilityMode`.
   - **Apply Ops**: Applies metadata updates in-place via the exact WAL op applier (`apply_journal_ops`).
   - **Update Mirrors**: Updates in-memory allocation bitmap, unit current locations, and indirect block indices.
   - **Sync & Checkpoint**: Syncs metadata ranges (data bitmap, inodes, indirect blocks) per `DurabilityMode`. Checkpoints the WAL ring (sync in `Strict` mode, async otherwise) before the next round reuses freed source blocks.

4. **Finalize**: Updates `free_block_hint`, remaps directory cache, bumps inode generations, clears payload caches. Runs `verify_integrity` to confirm consistency.

**Key Safety Properties**:
- Payload moves (block copies) are ordered before metadata commits via WAL.
- Each round's WAL transaction is bounded to half the journal ring capacity.
- Freed source blocks are only reused in subsequent rounds after the WAL is checkpointed.
- Works with all `DurabilityMode` settings (`Lazy`, `RangeAsync`, `Strict`, `LegacyWholeMmapAsync`).

---

## Background Auto-Defragmentation Coordinator

The `AutoDefragController` runs a background worker thread that periodically measures fragmentation and triggers in-place defragmentation passes when thresholds are exceeded.

### Configuration

Configure via `AutoDefragConfig` (defined in [`auto_defrag.rs`](repo://src/auto_defrag.rs)):

| Field | Default | Description |
|-------|---------|-------------|
| `enabled` | `false` | Whether the coordinator is running |
| `fragmentation_threshold` | `0.25` | Ratio above which a pass is triggered (`(free_runs - 1) / (free_blocks - 1)`) |
| `check_interval` | `300s` | How often to measure fragmentation (min 10ms) |
| `min_free_blocks` | `0` | Minimum free blocks required before a pass |
| `allow_journaled` | `true` | Allow defragmenting WAL-enabled images |

The configuration is sanitized on install: `NaN` threshold → `0.25`, interval < 10ms → 10ms, threshold clamped to `[0.0, 1.0]`.

### CLI Integration

Enable auto-defrag from the command line:
```bash
oifs --image /path/to/image.img --auto-defrag[=0.30] --defrag-interval 600 <command>
```

- `--auto-defrag` without a value uses the default threshold (0.25).
- `--auto-defrag=0.30` sets a custom threshold.
- `--defrag-interval` sets the check interval in seconds (default 300).
- Auto-defrag is disabled in `--read-only` mode with a warning.

### Programmatic Configuration

```rust
use oifs::auto_defrag::AutoDefragConfig;
use oifs::disk::DiskManager;

let dm = DiskManager::open("/path/to/image.img", 0)?;

// Enable with default threshold (0.25), 5-minute interval
dm.set_auto_defrag(AutoDefragConfig::new(0.25).with_check_interval(Duration::from_secs(300)));

// Enable with custom threshold, 10-minute interval, require 1000 free blocks
dm.set_auto_defrag(
    AutoDefragConfig::new(0.30)
        .with_check_interval(Duration::from_secs(600))
        .with_min_free_blocks(1000)
        .with_allow_journaled(true)
);
```

### Coordinator Behavior

The worker thread:
1. Holds only a `Weak<Arc<InnerLock>>` — exits cleanly when the last `DiskManager` clone is dropped.
2. Takes the inner **write lock** for each pass, serializing against metadata mutations.
3. On each tick:
   - Measures fragmentation via `analyze_fragmentation_on`.
   - Skips if: ratio below threshold, free blocks below minimum, or journaled with `allow_journaled = false`.
   - Runs `defragment_inplace_on` (WAL-atomic on journaled images, legacy permutation otherwise).
   - Updates stats: `checks`, `passes`, `skipped`, `errors`, `last_fragmentation_ratio`, `last_pass` (DefragStats), `last_error`.

### Statistics and Monitoring

Retrieve coordinator statistics:
```rust
let stats = dm.auto_defrag_stats();
println!("Checks: {}, Passes: {}, Skipped: {}, Errors: {}", 
    stats.checks, stats.passes, stats.skipped, stats.errors);
if let Some(last) = stats.last_pass {
    println!("Last pass: {} files, {} bytes moved, frag {:.2} -> {:.2}",
        last.files_processed, last.bytes_moved, last.frag_before, last.frag_after);
}
```

**Evidence:** [`AutoDefragConfig`](repo://src/auto_defrag.rs#L12-L85), [`AutoDefragController`](repo://src/auto_defrag.rs#L160-L230), [`run_worker`](repo://src/auto_defrag.rs#L300-L345).

---

## CLI Defrag Command Reference

| Flag | Values | Default | Description |
|------|--------|---------|-------------|
| `--mode` | `safe`, `inplace` | `safe` | Defragmentation mode |
| `--auto-defrag[=THRESHOLD]` | float (0.0-1.0) | disabled | Enable background coordinator |
| `--defrag-interval` | seconds | `300` | Background check interval |

### Example Outputs

**Safe mode (non-JSON):**
```
Starting defragmentation in Safe mode...

✅ Defragmentation complete!
Files processed:     5
Bytes moved:         204800 bytes (200.00 KB)
Fragmentation:
  Before:            42.00%
  After:             0.00%
  Improvement:       42.00%
```

**In-place mode (non-JSON):**
```
Starting defragmentation in InPlace mode...
⚠️  WARNING: In-place mode directly modifies the image!
⚠️  Data loss may occur if interrupted. Press Ctrl+C to cancel.
(waiting 3 seconds...)

✅ Defragmentation complete!
Files processed:     6
Bytes moved:         153600 bytes (150.00 KB)
Fragmentation:
  Before:            38.50%
  After:             0.00%
  Improvement:       38.50%
```

**JSON output:**
```json
{
  "ok": true,
  "files_processed": 5,
  "bytes_moved": 204800,
  "frag_before": 0.42,
  "frag_after": 0.0
}
```

---

## Key Types Summary

| Type | Location | Purpose |
|------|----------|---------|
| `FragmentationStats` | `disk.rs` | Fragmentation metrics from analysis |
| `DefragMode` | `disk.rs` | `Safe` (default) or `InPlace` |
| `DefragStats` | `disk.rs` | Results from defragmentation |
| `AutoDefragConfig` | `auto_defrag.rs` | Background coordinator config |
| `AutoDefragStats` | `auto_defrag.rs` | Coordinator runtime counters |

---

## Test Coverage

The test suite validates:
- Fragmentation analysis and safe defragmentation round-trip with data integrity verification (`test_fragmentation_analysis_and_safe_defragmentation`)
- In-place defragmentation on non-journaled images (`test_inplace_defragmentation`)
- In-place WAL-atomic defragmentation on journaled images (`test_inplace_defragmentation_journaled`)
- Self-overlap edge case for seekable 64K files (`repro_journaled_defrag_seekable_self_overlap_no_livelock`)
- Zero-byte compressed file handling (`repro_inplace_defrag_handles_zero_byte_compressed_file`)
- Inode generation bump and cache clearing on error (`repro_m2_defrag_inplace_bumps_inode_gen_and_clears_cache_on_error`)

**Evidence:** [`tests/defrag_test.rs`](repo://tests/defrag_test.rs).
