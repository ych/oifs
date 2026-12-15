---
type: "Reference"
title: "Crash Safety Testing"
description: "Documents crash safety validation including power-loss simulation, WAL replay verification, fsck after unclean shutdown, durability mode guarantees, and test scenarios for concurrent operations during crash."
tags: [crash-safety, testing, journal, wal, durability, fsck, power-loss, recovery]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-9aac3242153060207ee25af4
    resource: repo://tests/crash_safety_test.rs
  - id: openwiki-source-98b522e99a54bc6a6d310073
    resource: repo://tests/crash_vfs_power_loss_test.rs
  - id: openwiki-source-c38ddb3214a8af6e330ff8e3
    resource: repo://tests/data_integrity_regressions_test.rs
  - id: openwiki-source-2ec9751b57600f8825a045e7
    resource: repo://tests/wal_and_concurrency_regressions_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

OIFS ensures crash safety through a combination of memory-mapped I/O, explicit flushing mechanisms, automatic flushing on object drop, journal-based write-ahead logging (WAL) for metadata, and structural consistency checking (fsck). This page documents the test scenarios and mechanisms that verify data persistence across system crashes and power loss events.

## Durability Policies

OIFS provides configurable durability modes that control when and how modifications are synchronized to physical storage ([repo://src/disk.rs#L207-L241](repo://src/disk.rs#L207-L241)):

- **Lazy (Default)**: Updates reside in the OS page cache and survive process crashes but require explicit flush or drop for power-loss safety. Provides highest write throughput.
- **RangeAsync**: Asynchronously flushes only modified byte ranges per mutation via `msync(MS_ASYNC)`, balancing safety and performance.
- **Strict**: Synchronously flushes modified byte ranges via `msync(MS_SYNC)` on every mutation, guaranteeing physical storage persistence before returning.
- **LegacyWholeMmapAsync**: Asynchronously flushes the entire memory map after each mutation (pre-P3.3 behavior).

The current durability mode is accessible via [`DiskManager::durability_mode`] and can be modified at runtime ([repo://src/disk.rs#L1937-L1955](repo://src/disk.rs#L1937-L1955)).

### Crash Guarantees by Durability Mode

| Mode | Process Crash Safety | Power-Loss Safety | Ordering Guarantees |
|------|---------------------|-------------------|---------------------|
| **Lazy** | ✅ (OS page cache) | ❌ Requires explicit `flush()` or `Drop` | None |
| **RangeAsync** | ✅ | ⚠️ Async `msync` — may lose recent mutations | Per-mutation range ordering |
| **Strict** | ✅ | ✅ Sync `msync` — all mutations durable on return | Full per-mutation ordering |
| **LegacyWholeMmapAsync** | ✅ | ⚠️ Async full-map flush | Coarse-grained |

## Crash Safety Mechanisms

### Explicit Flush

The [`DiskManager::flush`] method forces synchronization of all pending changes to disk. Tests verify that data written before an explicit flush persists after reopening the filesystem image ([repo://tests/crash_safety_test.rs#L7-L50](repo://tests/crash_safety_test.rs#L7-L50)).

### Implicit Flush on Drop

The [`DiskManagerInner::Drop`] implementation flushes the journal region first (if journaled), then calls `MmapMut::flush` on the backing storage ([repo://src/disk.rs#L836-L870](repo://src/disk.rs#L836-L870)). This ensures data persistence even without an explicit flush, and the journal region is flushed first so the log describing pending metadata does not lag behind the metadata itself. This is validated by the `test_drop_flush` test ([repo://tests/crash_safety_test.rs#L53-L85](repo://tests/crash_safety_test.rs#L53-L85)).

```rust
impl Drop for DiskManagerInner {
    fn drop(&mut self) {
        let (flush_journal, flush_backing) =
            Self::should_sync_on_drop(self.read_only, self.superblock.has_journal_layout());
        // The journal region goes out first: on shutdown the log describing pending
        // metadata must not lag behind the metadata itself.
        if flush_journal {
            let bs = self.superblock.block_size as u64;
            if let Some(start) = DiskManager::journal_region_start(&self.superblock) {
                let len = DiskManager::journal_region_len(bs)
                    .min(self.backing.len().saturating_sub(start));
                let _ = self.backing.flush_range(start, len);
            }
        }
        // Flush any pending changes to disk when dropped
        if flush_backing {
            let _ = self.backing.flush();
        }
    }
}
```

### Range-Based Synchronization

When using `RangeAsync` or `Strict` durability modes, mutations trigger synchronization of only the specific byte ranges that were modified via `sync_mutation_ranges` ([repo://src/disk.rs#L547-L690](repo://src/disk.rs#L547-L690)), including:
- Inode bitmap updates
- Data bitmap updates
- Modified inode ranges
- Allocated data blocks
- Directory data blocks (for new directories)

This minimizes unnecessary I/O while ensuring crash consistency.

```rust
pub fn sync_mutation_ranges(&self, ranges: &[(usize, usize)]) -> Result<(), DiskManagerError> {
    if self.read_only {
        return Ok(());
    }
    // ...
}
```

### Journal-Based Write-Ahead Logging (WAL)

All metadata mutations on journaled filesystems are first recorded in a circular ring buffer (the WAL) before being applied in-place. The journal uses CRC32C-checked frames, epoch-based fencing to discard stale transactions, and a two-phase commit where the journal header (head/tail/tx_seq/cleanly_unmounted) is persisted atomically after frame data ([repo://src/journal.rs#L1814-L1867](repo://src/journal.rs#L1814-L1867)).

## WAL Replay Verification Methodology

### Automatic Recovery on Mount

When opening a journaled image, OIFS automatically recovers the WAL *before* the `DiskManager` is published, so no caller can ever observe a filesystem mid-replay ([repo://src/disk.rs#L3019-L3085](repo://src/disk.rs#L3019-L3085)). The recovery runs in three phases ([repo://src/disk.rs#L3559-L3650](repo://src/disk.rs#L3559-L3650)):

1. **Phase 1 — Validate & Decode**: Takes a snapshot of the journal region and scans frames in sequence, validating each frame's CRC32C checksum and monotonic transaction sequence number. Frames whose `master_epoch` falls below the fencing threshold (stale "zombie" frames from a previous master epoch) are silently discarded via `should_replay_frame_epoch` ([repo://src/journal.rs#L1127-L1130](repo://src/journal.rs#L1127-L1130)).

2. **Phase 2 — Redo**: Replays the collected `MetadataOp` operations directly against the image (coalesced under `FileIo`). Operations include `WriteInode`, `WriteBlockSlice`, `SetBitmapRange` (inode/data bitmaps), `MkDir`, `RmDir`, `Truncate`, and `Grow`. After replay, the backing storage is flushed to ensure replayed metadata is durable *before* resetting the WAL header.

3. **Phase 3 — Reset Ring**: Tombstones ring offset 0 (zeroing `TX_HEADER_LEN` bytes) to prevent torn subsequent header updates from resurrecting old frames, then resets `head = tail = 0`, sets `cleanly_unmounted = true`, and persists the clean header.

### Epoch-Based Filtering

The journal header stores a `master_epoch` that increments on each successful mount with write access. During recovery, only frames with `master_epoch == 0` (legacy) or `>= min_valid_epoch` are replayed. This discards transactions from a previous "zombie" writer that held the fencing lock but was preempted ([repo://src/journal.rs#L1127-L1130](repo://src/journal.rs#L1127-L1130), [repo://src/journal.rs#L1899-L1925](repo://src/journal.rs#L1899-L1925)).

### Checkpointing

After a successful flush, callers advance the journal tail (`checkpoint_to` / `checkpoint_to_if_unwrapped`) to discard transactions whose in-place effects are now durable. In `Strict` mode, the ring auto-checkpoints before wrapping over uncheckpointed frames ([repo://tests/wal_and_concurrency_regressions_test.rs#L64-L105](repo://tests/wal_and_concurrency_regressions_test.rs#L64-L105)).

### Idempotent Replay

All `MetadataOp` variants are designed to be idempotent when applied in-place (e.g., bitmap set/clear operations, inode writes, block data overwrites). This allows safe re-replay after a crash during recovery itself ([repo://tests/journal_test.rs#L236](repo://tests/journal_test.rs#L236)).

## Crash VFS Power-Loss Simulation Design

The `crash_vfs_power_loss_test.rs` module implements an exhaustive crash VFS power-loss simulator inspired by SQLite and littlefs testing methodologies ([repo://tests/crash_vfs_power_loss_test.rs](repo://tests/crash_vfs_power_loss_test.rs)).

### Trace Collection

Using `oifs::storage::crash_sim`, the test records every exact `pwrite(2)`, `set_len(2)`, and `sync_data(2)` barrier issued by `StorageMode::FileIo + DurabilityMode::Strict` into a `FileIoTraceEvent` log ([repo://tests/crash_vfs_power_loss_test.rs#L1-L50](repo://tests/crash_vfs_power_loss_test.rs#L1-L50)).

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
enum FileIoTraceEvent {
    Write { offset: u64, data: Vec<u8> },
    SetLen { new_len: u64 },
    Sync,
}
```

### Workload Coverage

The traced workload exercises all major Strict WAL operations on both plain and encrypted images:
- Inline file create
- Large ordered-mode write
- Seekable 64K compressed writes
- WriteBatch (mkdir + create + rename + delete)
- Truncate shrink & expand
- Online defragmentation
- In-place grow + post-grow write

### Crash Injection Strategies

For each valid commit point (a snapshot of the filesystem state after each atomic operation), the test verifies that the filesystem recovers to *one of* the valid states ([repo://tests/crash_vfs_power_loss_test.rs#L263-L380](repo://tests/crash_vfs_power_loss_test.rs#L263-L380)):

1. **Exhaustive Prefix Cuts**: Replays the trace event-by-event, mounting and running `verify_integrity()` (fsck) after every mutation event to confirm that any power-loss prefix yields a valid state.

2. **Intra-Barrier Reordering & Drops**: Groups events by `Sync` barriers (epochs). Within each epoch, tests:
   - **Last-only**: Only the final write in the barrier hits disk
   - **Random subsets**: Randomly reordered and dropped writes within the epoch

3. **512-Byte Torn Sector Truncations**: For every write, simulates partial writes at 512-byte atomic disk sector boundaries. For WAL ring frames, also tests 32-byte sub-sector truncations (the transaction header size) ([repo://tests/crash_vfs_power_loss_test.rs#L330-L360](repo://tests/crash_vfs_power_loss_test.rs#L330-L360)).

4. **Encrypted WAL**: The same injection strategies run against Argon2id-encrypted images, verifying full password derivation on every recovery mount ([repo://tests/crash_vfs_power_loss_test.rs#L377-L420](repo://tests/crash_vfs_power_loss_test.rs#L377-L420)).

### Real SIGKILL Subprocess Test

A live child worker writes self-checksumming payloads in `Strict` mode (both `Mmap` and `FileIo`) and is abruptly sent `SIGKILL`. The test verifies WAL recovery and fsck cleanliness after the kill ([repo://tests/crash_vfs_power_loss_test.rs#L565-L641](repo://tests/crash_vfs_power_loss_test.rs#L565-L641)).

```rust
fn sigkill_worker_helper() {
    // Runs in child process, writes self-checksumming "OIFS_CHK:<seq>:<crc32c>:<payload>" files
    // in a loop until SIGKILL
}

#[test]
fn test_real_subprocess_sigkill_strict_wal_recovery() {
    // Spawns worker, waits for readiness signal, sleeps randomly, sends SIGKILL,
    // then opens image and verifies integrity + payload checksums
}
```

## Data Integrity Regression Suites

The `data_integrity_regressions_test.rs` file validates bit-flip corruption detection, FSCK repair verification, and filter pipeline correctness ([repo://tests/data_integrity_regressions_test.rs](repo://tests/data_integrity_regressions_test.rs)).

### Journaled Double-Indirect to Direct Shrink Transitions

The `test_journaled_double_indirect_shrink_preserves_data_and_fsck` test creates a file large enough to require double-indirect blocks (>522 blocks), then shrinks it through the double→single→direct block transitions while verifying data integrity and fsck cleanliness after each step ([repo://tests/data_integrity_regressions_test.rs#L77-L117](repo://tests/data_integrity_regressions_test.rs#L77-L117)):

```rust
// Incompressible 530 blocks -> Double Indirect
dm.write_data(fid, 0, &big, CompressionMode::Always).unwrap();
assert!(dm.verify_integrity().unwrap().is_clean);

// Shrink within double-indirect (525 blocks)
dm.write_data_truncated(fid, &mid, CompressionMode::Always).unwrap();
assert!(dm.verify_integrity().unwrap().is_clean);

// Shrink across DOUBLE_SPAN -> SINGLE_SPAN boundary (100 blocks)
dm.write_data_truncated(fid, &small_sib, CompressionMode::Always).unwrap();
assert!(dm.verify_integrity().unwrap().is_clean, "journaled double->single shrink must leave DIB pruned cleanly");

// Shrink down to direct blocks (5 blocks)
dm.write_data_truncated(fid, &tiny, CompressionMode::Always).unwrap();
assert!(dm.verify_integrity().unwrap().is_clean);
```

### Filtered Read Path Verification

The `test_uncompressed_filtered_read_at_and_splice` test validates that delta, shuffle, and bitshuffle filters (without compression) correctly unapply across all read paths ([repo://tests/data_integrity_regressions_test.rs#L118-L183](repo://tests/data_integrity_regressions_test.rs#L118-L183)):

- `read_data`
- `read_at`
- `FileReadHandle::read_at`
- `read_at_async`

It also verifies that `splice_range_to` into an unfiltered destination uses **LogicalReencode** (decoding + re-encoding) rather than raw block copy ([repo://tests/data_integrity_regressions_test.rs#L170-L183](repo://tests/data_integrity_regressions_test.rs#L170-L183)).

### Chunk Read Cache Invalidation

The `test_non_journaled_seekable_overwrite_invalidates_chunk_read_cache` test ensures that in-place overwrites of seekable-compressed files (FLAG_RAW chunks of identical length) correctly invalidate the `ChunkReadCache` ([repo://tests/data_integrity_regressions_test.rs#L184-L239](repo://tests/data_integrity_regressions_test.rs#L184-L239)).

### Encrypted Seekable Sparse Expansion

The `test_encrypted_seekable_sparse_expansion_and_gap_write` test validates gap-skipping writes and truncate-expand behavior on encrypted seekable-compressed files, including saturated chunk boundary edge cases ([repo://tests/data_integrity_regressions_test.rs#L240-L310](repo://tests/data_integrity_regressions_test.rs#L240-L310)).

### Concurrent Cache Coherency

The `test_data_page_cache_concurrent_resize_clear_coherency` test stresses concurrent cache resizing during active reads/writes to verify no torn reads or stale data ([repo://tests/data_integrity_regressions_test.rs#L311-L380](repo://tests/data_integrity_regressions_test.rs#L311-L380)).

### Allocator Wraparound

The `test_allocator_hint_wraparound_no_false_nospace` test exercises the free block hint wrapping around the data bitmap edge, ensuring no false ENOSPC when holes exist strictly before the hint ([repo://tests/data_integrity_regressions_test.rs#L381-L447](repo://tests/data_integrity_regressions_test.rs#L381-L447)).

## WAL & Concurrency Regression Tests

The `wal_and_concurrency_regressions_test.rs` file validates Strict mode journal ring wrap behavior and async task panic safety ([repo://tests/wal_and_concurrency_regressions_test.rs](repo://tests/wal_and_concurrency_regressions_test.rs)).

### Strict Journal Ring Wrap with Auto-Checkpoint

The `test_strict_journal_ring_wrap_checkpoints_instead_of_dropping` test creates 450 small files in Strict mode, which triggers journal ring wrap. The implementation must auto-checkpoint before overwriting uncheckpointed frames, even with zero explicit `flush()` calls ([repo://tests/wal_and_concurrency_regressions_test.rs#L64-L105](repo://tests/wal_and_concurrency_regressions_test.rs#L64-L105)).

The test snapshots raw bytes while the filesystem is still open (simulating abrupt power loss / process kill *before* `Drop` runs), then recovers from that snapshot and verifies all files are present with correct data and fsck clean:

```rust
// Snapshot raw bytes while open (simulating abrupt power loss / process kill before Drop)
let raw_snapshot = std::fs::read(&img).unwrap();
drop(dm);

std::fs::write(&crashed, &raw_snapshot).unwrap();
let dm_rec = DiskManager::open_journaled(&crashed, 0).unwrap();
// ... verify all 450 files recovered correctly
let report = dm_rec.verify_integrity().unwrap();
assert!(report.is_clean, "unhealthy after recovery: {report:?}");
```

### Async Task Panic Clean Propagation

The `test_async_task_poll_panics_cleanly_on_worker_panic` test verifies that polling an `OifsAsyncTask` whose worker thread panicked propagates the panic cleanly rather than hanging ([repo://tests/wal_and_concurrency_regressions_test.rs#L105-L140](repo://tests/wal_and_concurrency_regressions_test.rs#L105-L140)).

### Concurrent Same-Second Writers & Blob Cache Consistency

The `test_concurrent_same_second_writers_and_async_blob_cache_consistency` test spawns multiple writer threads that overwrite the same files within the same second (so `modified_at` stays identical), verifying that the async blob cache returns consistent bytes without mixing/stale data ([repo://tests/wal_and_concurrency_regressions_test.rs#L140-L214](repo://tests/wal_and_concurrency_regressions_test.rs#L140-L214)).

## FSCK-After-Crash Validation Procedures

### Integrity Verification API

The [`DiskManager::verify_integrity`] method runs a full structural consistency check (fsck), returning an [`IntegrityReport`] with fields:
- `is_clean`: Overall pass/fail
- `orphan_inodes`: Allocated inodes not reachable from root
- `leaked_blocks`: Data blocks marked allocated but not referenced
- `missing_blocks`: Referenced blocks marked free
- `cross_linked_blocks`: Blocks referenced by multiple inodes
- `corrupted_inodes`: Inodes failing CRC32C validation

### Validation in Crash Tests

Every crash simulation test (VFS prefix cuts, intra-barrier reordering, torn sectors, SIGKILL) invokes `verify_integrity()` after recovery and asserts `report.is_clean`. Additionally, the recovered filesystem state is captured via recursive directory walk and compared against the set of valid atomic commit points ([repo://tests/crash_vfs_power_loss_test.rs#L100-L130](repo://tests/crash_vfs_power_loss_test.rs#L100-L130)).

```rust
fn assert_crash_image_valid_with_dm(dm: DiskManager, valid_states: &[FsSnapshot], label: &str) {
    let report = dm
        .verify_integrity()
        .unwrap_or_else(|e| panic!("[{label}] verify_integrity failed: {e}"));
    assert!(
        report.is_clean,
        "[{label}] fsck not clean after crash recovery: orphans={:?}, leaked={:?}, missing={:?}, cross={:?}, corrupted={:?}",
        report.orphan_inodes,
        report.leaked_blocks,
        report.missing_blocks,
        report.cross_linked_blocks,
        report.corrupted_inodes
    );

    let recovered = snapshot_fs(&dm);
    assert!(
        valid_states.iter().any(|st| st == &recovered),
        "[{label}] recovered filesystem state does not match any valid atomic commit point!"
    );
}
```

### Self-Checksumming Payloads

The SIGKILL worker test embeds CRC32C checksums in every written file payload (`OIFS_CHK:<seq>:<crc32c>:<body>`), enabling end-to-end data integrity verification beyond structural fsck ([repo://tests/crash_vfs_power_loss_test.rs#L475-L510](repo://tests/crash_vfs_power_loss_test.rs#L475-L510)).

## Test Execution

```bash
# Run all crash safety tests
cargo test --test crash_safety_test
cargo test --test crash_vfs_power_loss_test
cargo test --test data_integrity_regressions_test
cargo test --test wal_and_concurrency_regressions_test
cargo test --test journal_test
```

The VFS power-loss tests are computationally intensive (exhaustive prefix cuts × reordering × torn sectors) and may take several minutes. The real SIGKILL test requires Unix signal support and spawns subprocesses.
