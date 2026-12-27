---
type: workflow
title: Defragmentation Workflow
description: Step-by-step guide to analyzing filesystem fragmentation, executing safe out-of-place defragmentation, running in-place WAL-atomic defragmentation, and configuring the background auto-defrag coordinator while maintaining data integrity.
tags: [defragmentation, fragmentation-analysis, safe-mode, in-place-mode, atomic-rename, wal, auto-defrag, workflow]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-26T14:30:39.595Z
sources:
  - id: openwiki-source-466dba2e8868026185b26560
    resource: repo://src/auto_defrag.rs
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-7d8517379a7d69084d77cf05
    resource: repo://src/disk/resize.rs
  - id: openwiki-source-a249d539653d0c5ebcb1b76c
    resource: repo://tests/defrag_seekable_chunk_test.rs
  - id: openwiki-source-bb40fa17bd09d24ebba1a72a
    resource: repo://tests/defrag_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-26T14:30:39.595Z" }
---

## Fragmentation Analysis

Before defragmentation, analyze the current layout to quantify fragmentation and determine if action is needed.

### Running Analysis

Analysis is performed via the `analyze_fragmentation` method on a `DiskManager` instance. This method scans the data bitmap in 64-bit word chunks (via the streaming `FragmentationScanState`) to compute free-block statistics without modifying the filesystem.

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

**Evidence:** [`analyze_fragmentation`](repo://src/disk/maintenance.rs#L213-L224) is the public entry point; the streaming 64-bit word scanner and ratio calculation live in [`FragmentationScanState::feed_slice`/`finish`](repo://src/disk/maintenance.rs#L251-L368) and [`analyze_fragmentation_parts`](repo://src/disk/maintenance.rs#L370-L388).

---

## Safe Defragmentation Execution (Out-of-Place Rebuild)

OIFS performs safe defragmentation via an out-of-place rebuild to guarantee safety against crashes or power loss. The default `DefragMode::Safe` plans a physical relayout, streams data runs into a locked temporary sibling image, verifies integrity, and atomically swaps the live handle.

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

`defragment` validates that the canonicalized `source_path` matches the opened backing image and (for a custom `output_path`) that the output resides in the same directory as the image and cannot directly overwrite it; it refuses read-only handles with `DiskManagerError::ReadOnly`.

The `defragment` method returns a `DefragStats` struct containing:
- `files_processed`: Number of regular files defragmented
- `bytes_moved`: Total bytes rewritten (`blocks_relocated * BLOCK_SIZE`)
- `blocks_freed`: Approximate free runs eliminated (`frag_before.free_runs - frag_after.free_runs`)
- `frag_before`: Fragmentation ratio prior to defragmentation
- `frag_after`: Fragmentation ratio after defragmentation

**Evidence:** [`defragment` mode dispatch and path validation](repo://src/disk/maintenance.rs#L564-L629), [`DefragStats`](repo://src/disk.rs#L305-L318), and the [`defrag` CLI subcommand](repo://src/bin/oifs.rs#L2138-L2160).

### Safe Mode Pipeline

The safe defragmentation pipeline (`defragment_safe`) executes in these stages:

```mermaid
sequenceDiagram
    participant User
    participant DM as DiskManager
    participant Plan as Relayout Plan
    participant Temp as Temp Image
    User->>DM: defragment(DefragMode::Safe)
    DM->>DM: quiesce dirty ranges, flush, checkpoint WAL
    DM->>Plan: collect allocated inodes, plan_physical_relayout
    DM->>Temp: create locked temp file .name.defrag.pid.seq.tmp
    DM->>Temp: copy Block 0 verbatim
    DM->>Temp: stream coalesced runs via 1 MiB scratch
    DM->>Temp: write rewritten indirect blocks
    DM->>Temp: write inode slots and compacted bitmaps
    DM->>Temp: write clean WAL region, sync_all
    DM->>Temp: open new backing, validate geometry, fsck
    alt fsck clean
        DM->>Temp: rename temp onto live path
        DM->>DM: swap backing, reset caches and hints
    else fsck failed
        DM->>Temp: remove temp via drop guard
    end
```

**Caption:** Safe defragmentation pipeline: plan, stream into a locked sibling image, verify, then atomically rename and hot-swap the live handle.

1. **Quiesce and plan** — Drains pending async durability ranges, flushes the backing, and (on journaled images) checkpoints the WAL ring to `used() == 0`. It then collects all allocated inode IDs from the inode bitmap and builds a [`PhysicalRelayoutPlan`](repo://src/disk/resize.rs#L432-L441) via [`plan_physical_relayout`](repo://src/disk/resize.rs#L469-L719), which assigns new contiguous targets starting at `data_block_start` for every live data block, directory block, seekable 64K chunk run, xattr block, and indirect pointer table, recording coalesced `(old_start, new_start, count)` copy runs and rewritten inode slots.

2. **Locked temp image creation** — Creates a private temporary file named `.{image}.defrag.{pid}.{seq}.tmp` with `create_new` + `O_NOFOLLOW` + mode `0o600`, sized to the full image length, and holds an exclusive `HeldFileLock` on it continuously until the atomic rename so no external process can mount an unlocked swap target.

3. **Streaming copy** — Copies Block 0 verbatim (preserving `SuperBlock`, `header_mac`, and `KeyslotTable`), then streams the planned coalesced physical runs from the original backing into the temp file with a bounded 1 MiB scratch buffer via [`copy_relayout_runs`](repo://src/disk/resize.rs#L442-L465) — sparse holes, timestamps, and pre-encoded compressed/encrypted frames are preserved because payload bytes are moved verbatim.

4. **Metadata rewrite** — Writes the rewritten indirect pointer blocks, all allocated inode slots (v1, v2, v3, and mid-migration formats) via `build_inode_post_image`, and compacted inode/data bitmaps. The new data bitmap marks exactly `[0..total_used_data)` relative bits as allocated, leaving one contiguous free tail.

5. **WAL region and fsync** — On journaled images, writes a clean WAL region (`mark_clean_shutdown`) into the temp image and then `sync_all`s the file.

6. **Pre-swap verification** — Opens the temp image as a new `ImageBacking`, re-validates the superblock geometry, and runs the structural fsck (`verify_integrity_parts`) **before** any swap. If fsck is not clean, the drop guard removes the temp file and the original image remains untouched.

7. **Atomic swap and live-handle refresh** — On success, renames the temp file onto the live image path, syncs the parent directory, unlocks and closes the old file, and hot-swaps the in-memory `backing`/`superblock`/`keyslots`, resetting `free_block_hint` to `plan.next_target`, `free_inode_hint` to 0, rebuilding the inode cache, clearing the directory and payload caches, and bumping all inode generations. The original image's blocks are only replaced after verification passes, and there is no `.old` backup file — rollback is simply "temp file deleted, original untouched".

**Evidence:** [`defragment_safe`](repo://src/disk/maintenance.rs#L635-L833).

---

## In-Place WAL-Atomic Defragmentation (COW)

For scenarios where a full image copy is impractical, OIFS provides `DefragMode::InPlace`, which reorganizes blocks directly within the live image using **WAL-atomic round-based copy-on-write** on journaled images.

### Command-line Execution

```bash
oifs --image /path/to/image.img defrag --mode inplace
```
⚠️ **Warning**: In-place mode directly modifies the image. The CLI prints a warning and waits 3 seconds before proceeding to allow cancellation.

### Programmatic Execution

```rust
use oifs::disk::{DefragMode, DiskManager};

let dm = DiskManager::open("/path/to/image.img", 0)?;
let stats = dm.defragment("/path/to/image.img", DefragMode::InPlace, None)?;
```

### How In-Place Defragmentation Works

**Entry point:** [`defragment_inplace_on`](repo://src/disk/maintenance.rs#L847-L966) — shared by manual invocation and the auto-defrag coordinator.

1. **Already-compacted short-circuit** — If all used blocks occupy a contiguous prefix (single free run at the tail), the pass returns immediately with zero work, avoiding a pointless rewrite.

2. **Quiesce (journaled images)** — Drains pending async ranges, flushes dirty pages, and checkpoints the WAL ring to `used() == 0`.

3. **Single-pass inode collection** — Collects all allocated inodes in one pass into directory, file, and "other" buckets without thrashing `inode_cache`.

4. **Contiguous target assignment** — Assigns targets sequentially from `data_block_start`: directory blocks first (payloads → indirects), then file blocks (including seekable 64K chunk runs), building `old_to_new` for every block. Cross-linked or out-of-bounds blocks abort with `InvalidData` corruption errors.

5. **Journaled round-based COW passes** ([`defragment_inplace_journaled_cow`](repo://src/disk/maintenance.rs#L1220-L1984)):
   - Each **RelocUnit** is a contiguous run — a single block or a whole seekable chunk run — owned by an inode slot or an indirect-block slot.
   - Each round selects units whose targets are **currently free** in an in-memory bitmap mirror, bounded by a WAL payload budget of half the journal ring (`max_payload_per_tx`).
   - When every target is occupied (a cycle), the **cycle breaker** evacuates the smallest blocker to a free scratch run disjoint from the pinned goal's target range.
   - Payload blocks are copied to free destinations and flushed (Strict mode) **before** any metadata changes.
   - Metadata ops are staged — `WriteInode`, `WriteBlockSlice` pointer updates, `SetDataBitmapRange` alloc/free flips, indirect-block resealing — then committed as one bounded WAL transaction (`commit_journal_tx`) and applied in-place via `apply_journal_ops`.
   - The bitmap mirror and unit positions update, the WAL ring is checkpointed, and rounds repeat until every unit reaches its target. `free_block_hint` is reset to `next_target` and the dir cache is remapped/cleared.

6. **Final verification** — Runs `verify_integrity_on` (fsck) on the live handle before returning `DefragStats`.

**On non-journaled images**, in-place defrag falls back to **cycle-aware block permutation** ([`defragment_inplace_legacy`](repo://src/disk/maintenance.rs#L971-L1216)): it copies blocks with a single-block scratch rotation to break cycles, rewrites inode and indirect pointers, rebuilds the data bitmap as a contiguous prefix, and flushes according to `DurabilityMode`. This path has **no crash safety** — a mid-permutation crash can leave the image inconsistent.

### Seekable 64K Chunked Files

Both safe and in-place paths preserve seekable chunk structure:
- **Planning/collection** expands `ChunkEntry` runs into constituent blocks and assigns one contiguous run of equal length.
- **Rebase** constructs a new `ChunkEntry` with `start_block = target_start`, preserving `block_count`, `flags`, and `compressed_len`.
- Verified by `defrag_seekable_chunk_test.rs` for both safe and in-place modes.

---

## Auto-Defragmentation Coordinator

The background coordinator periodically measures fragmentation and triggers in-place passes when warranted.

### Configuration (`AutoDefragConfig`)

| Field | Default | Purpose |
|-------|---------|---------|
| `enabled` | `false` | Master switch; `set_auto_defrag` starts/stops the worker |
| `fragmentation_threshold` | `0.25` | Trigger ratio. NaN → default; clamped to `[0.0, 1.0]` |
| `check_interval` | `300s` | Period between measurements. Raised to `10ms` minimum (`MIN_CHECK_INTERVAL`) |
| `min_free_blocks` | `0` | Skip pass if free blocks < this (avoids stalling on near-full images) |
| `allow_journaled` | `true` | If `false`, skips passes on WAL-enabled images |

### Enabling Auto-Defrag

**CLI (global flag):**
```bash
oifs --image disk.img --auto-defrag 0.30 --defrag-interval 600 ls
```
This starts the coordinator with a 0.30 fragmentation threshold and 10-minute check interval. In `--read-only` mode the CLI prints a warning and does not enable the coordinator.

**Programmatic:**
```rust
use oifs::auto_defrag::AutoDefragConfig;
use oifs::disk::DiskManager;

let dm = DiskManager::open("disk.img", 0)?;
dm.set_auto_defrag(AutoDefragConfig::new(0.30)
    .with_check_interval(std::time::Duration::from_secs(600))
    .with_min_free_blocks(16384)  // ~64 MiB at 4 KiB blocks
);
```

### Disabling Auto-Defrag

```rust
dm.set_auto_defrag(AutoDefragConfig::default());  // enabled = false
// or
dm.stop_auto_defrag();
```

### Monitoring Auto-Defrag

```rust
let stats = dm.auto_defrag_stats();
println!(
    "Checks: {}, Passes: {}, Skipped: {}, Errors: {}",
    stats.checks, stats.passes, stats.skipped, stats.errors
);
if let Some(last_pass) = stats.last_pass {
    println!("Last pass: {} files, {:.2} -> {:.2} frag",
        last_pass.files_processed, last_pass.frag_before, last_pass.frag_after);
}
if let Some(err) = stats.last_error {
    println!("Last skip/error: {}", err);
}
```

The `AutoDefragStats` structure exposes:
- `checks`: Number of fragmentation measurements performed
- `passes`: Number of defragmentation passes that actually ran
- `skipped`: Number of passes skipped (below threshold, too full, or journaled with `allow_journaled=false`)
- `errors`: Number of passes that failed
- `last_fragmentation_ratio`: Fragmentation ratio measured by the most recent check
- `last_pass`: Statistics of the most recent successful pass (`DefragStats`)
- `last_error`: Message describing the most recent skip or failure

### Worker Behavior

The daemon thread ([`run_worker`](repo://src/auto_defrag.rs#L341-L372)):
1. Holds only `Weak<InnerLock>` — exits cleanly when the last `DiskManager` drops
2. Waits on `Condvar` with timeout = `check_interval` (wakes on config change)
3. On each tick ([`run_once`](repo://src/auto_defrag.rs#L254-L296)):
   - Measures fragmentation via `analyze_fragmentation_on`
   - Skips if ratio < threshold, free blocks < `min_free_blocks`, or journaled + `!allow_journaled` ([`skip_reason`](repo://src/auto_defrag.rs#L304-L336))
   - Runs `defragment_inplace_on` (WAL-atomic COW on journaled images)
   - Records stats: `checks`, `passes`, `skipped`, `errors`, `last_fragmentation_ratio`, `last_pass`, `last_error`

### Threshold Guidance

| Threshold | Behavior |
|-----------|----------|
| 0.10–0.15 | Aggressive; keeps free space highly contiguous for seekable 64K workloads |
| **0.25 (default)** | Balanced; triggers before fragmentation impacts allocation latency |
| 0.40+ | Conservative; only defragments when free space severely scattered |

### Scheduling Considerations

- Every pass takes the **inner write lock** for the entire pass, serializing against all metadata mutations; no two passes can overlap
- On journaled images, each round commits a bounded WAL transaction, so pass duration scales with `used_blocks` but is broken into crash-safe rounds
- Set `min_free_blocks` to at least the largest file expected to be written contiguously (e.g., `16384` for 64 MiB files at 4 KiB blocks)
- Auto-defrag is **not enabled** on read-only handles (`set_auto_defrag` returns early when `is_read_only() && config.enabled`; the CLI warns in `--read-only` mode)

---

## CLI Reference Summary

| Command | Description |
|---------|-------------|
| `oifs -i img analyze` | Output fragmentation metrics (total/used/free blocks, free runs, largest run, avg gap, fragmentation ratio) |
| `oifs -i img defrag` | Safe defragmentation (default) |
| `oifs -i img defrag --mode safe` | Explicit safe mode |
| `oifs -i img defrag --mode inplace` | In-place WAL-atomic COW defragmentation (prints warning, waits 3s) |
| `oifs -i img --auto-defrag 0.25 --defrag-interval 300 cmd` | Enable background auto-defrag with threshold 0.25, 5-min interval |

**JSON output** (`--json`):
- `analyze`: `{"ok": true, "total_blocks": ..., "fragmentation_ratio": ...}`
- `defrag`: `{"ok": true, "files_processed": ..., "bytes_moved": ..., "frag_before": ..., "frag_after": ...}`

---

## Invariants and Failure Semantics

| Invariant | Enforced by |
|-----------|-------------|
| Original image unmodified until pre-swap fsck passes | Safe defrag builds in a locked temp file; drop guard deletes temp on any failure |
| Journaled in-place defrag never loses data on crash | Payload copies flush before metadata commits; each round checkpoints the WAL |
| Seekable `ChunkEntry` runs stay contiguous | Whole runs relocate as single `RelocUnit`s / coalesced copy runs with rebased `start_block` |
| Auto-defrag never keeps a `DiskManager` alive | Worker holds `Weak<InnerLock>`; exits when upgrade fails |
| No hot loop regardless of config | `MIN_CHECK_INTERVAL = 10ms` enforced in `sanitized()` |
| `NaN` threshold never reaches worker | Replaced by `DEFAULT_FRAGMENTATION_THRESHOLD` in `sanitized()` |

### Failure Modes

- **Safe defrag**: Any I/O error, verification failure, or rename error triggers temp-file removal via the `DefragTempPathGuard` drop guard; the original image remains untouched.
- **In-place COW**: A crash mid-round leaves the WAL holding the committed transaction for that round only; on replay the round's updates are reapplied (idempotent) and the next round starts from the new state.
- **Legacy in-place**: A crash mid-permutation can leave the image inconsistent. Only used on non-journaled images.
- **Auto-defrag**: Errors increment `errors` and store `last_error`; the worker continues on the next tick.

### Focused Tests

- `tests/defrag_test.rs` — Safe and in-place end-to-end: alternate file deletion creates real gaps, `analyze_fragmentation` asserts multiple free runs, defrag is run, files are re-read from a reopened image and must match byte-for-byte, and fsck must be clean.
- `tests/defrag_seekable_chunk_test.rs` — Both modes must preserve seekable 64K chunked file content and keep fsck clean.
