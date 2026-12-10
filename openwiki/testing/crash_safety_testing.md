---
type: "Reference"
title: "Crash Safety Testing"
description: "Documents crash safety validation including power-loss simulation, WAL replay verification, fsck after unclean shutdown, durability mode guarantees, and test scenarios for concurrent operations during crash."
tags: [crash-safety, testing, journal, wal, durability, fsck, power-loss, recovery]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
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

When a filesystem is created with journaling enabled, metadata mutations (`create_file`, `delete_file`, `mkdir`, ...) are first recorded as checksummed transactions in a fixed-size circular ring buffer, flushed to stable storage, and only then applied in place. On crash recovery, durable-but-unapplied transactions are replayed (Redo) automatically, without a full-image `fsck` scan ([repo://src/journal.rs#L1-L120](repo://src/journal.rs#L1-L120)).

Key properties:
- **Backward compatible**: The `SuperBlock` struct is unchanged; journaled images are identified by geometry and a magic word in the journal header block.
- **Idempotent redo**: Every `MetadataOp` encodes an absolute post-image write, never a relative delta. Replaying any number of times yields the same state.
- **Torn-write detection**: Each frame carries a CRC32C (Castagnoli) checksum over header+payload plus a trailing commit marker (`0xDEAD_BEEF`). Partially written frames fail validation and are discarded during recovery.

## Crash VFS Power-Loss Simulation Test Harness

The primary crash safety validation lives in `tests/crash_vfs_power_loss_test.rs` ([repo://tests/crash_vfs_power_loss_test.rs](repo://tests/crash_vfs_power_loss_test.rs)). It uses the internal `crash_sim` module ([repo://src/storage.rs#L176-L290](repo://src/storage.rs#L176-L290)) to record every exact `pwrite(2)`, `set_len(2)`, and `sync_data(2)` barrier issued by `StorageMode::FileIo + DurabilityMode::Strict`.

### Trace Collection (`crash_sim`)

The `crash_sim` module provides thread-local tracing of file I/O operations when activated via `start_file_io_trace(path)`. It records three event types ([repo://src/storage.rs#L176-L290](repo://src/storage.rs#L176-L290)):

```rust
pub enum FileIoTraceEvent {
    Write { offset: u64, data: Vec<u8> },
    Sync,
    SetLen { new_len: u64 },
}
```

Tracing is enabled only for the specific target file (matched by device+inode identity), ensuring other I/O doesn't pollute the trace. The `FileIoTraceGuard` returned by `start_file_io_trace` automatically stops tracing on drop.

### Strict Workload Generation

The test harness runs a comprehensive workload covering all major `Strict` WAL code paths via `run_strict_workload_with_trace` ([repo://tests/crash_vfs_power_loss_test.rs#L180-L270](repo://tests/crash_vfs_power_loss_test.rs#L180-L270)):

1. **Small WAL-inline create** (< 8 KiB) — single transaction
2. **Ordered-mode large write** (> 8 KiB) + `write_data_truncated` atomic replacement
3. **Seekable 64K write** — create + payload write as two distinct commit points
4. **Explicit WriteBatch** — mkdir + create + rename + delete in one transaction
5. **Truncate** shrink & expand
6. **Online defragmentation**
7. **In-place grow** + post-grow write

After each step, a canonical filesystem snapshot is recorded as a valid atomic commit point.

### Verification Strategy

The test replays the recorded trace against a copy of the base image and verifies at each point:

1. **fsck cleanliness** — `DiskManager::verify_integrity()` reports no orphans, leaked blocks, missing blocks, cross-linked blocks, or corrupted inodes
2. **State validity** — The recovered filesystem state (directory tree + file contents) matches one of the recorded valid snapshots

```rust
fn assert_crash_image_valid_with_dm(dm: DiskManager, valid_states: &[FsSnapshot], label: &str) {
    let report = dm.verify_integrity().unwrap_or_else(|e| panic!(...));
    assert!(report.is_clean, ...);
    let recovered = snapshot_fs(&dm);
    assert!(valid_states.iter().any(|st| st == &recovered), ...);
}
```

### Test Scenarios

#### 1. Exhaustive Prefix Cuts (`test_crash_vfs_exhaustive_prefix_cuts_all_strict_operations`)

Applies the trace events sequentially (0..N) to the base image, mounting and verifying after every state-mutating event ([repo://tests/crash_vfs_power_loss_test.rs#L272-L295](repo://tests/crash_vfs_power_loss_test.rs#L272-L295)). This simulates a crash/power loss occurring at any point in the I/O sequence.

#### 2. Adversarial Intra-Barrier Fault Injection (`test_crash_vfs_intra_barrier_reordering_drops_and_512b_torn_sectors`)

Within each **sync epoch** (the writes between two `Sync` barriers), the test injects three classes of faults ([repo://tests/crash_vfs_power_loss_test.rs#L297-L380](repo://tests/crash_vfs_power_loss_test.rs#L297-L380)):

- **Case A — Last-write-only**: Only the final write in the epoch reaches disk; all prior writes in that barrier are dropped.
- **Case B — Random subset drops with reordering**: 6 variants per epoch. A random subset of writes is kept and applied in a shuffled order (simulating out-of-order flush due to disk controller or OS reordering).
- **Case C — Torn writes**: 
  - 512-byte atomic disk sector truncations for all writes
  - Additional 32-byte sub-sector truncations for writes targeting the WAL ring frames
  - Each torn write is tested with both `0x00` and `0xFF` fill patterns for the truncated suffix

The WAL ring region is identified dynamically from the superblock:
```rust
let wal_ring_start = (sb.journal_header_block() + 1) * BLOCK_SIZE as u64;
let wal_ring_end = wal_ring_start + JOURNAL_RING_BLOCKS * BLOCK_SIZE as u64;
```

#### 3. Encrypted Image Power-Loss (`test_crash_vfs_encrypted_wal_strict_power_loss`)

Repeats the prefix-cut and intra-barrier fault injection against an encrypted image ([repo://tests/crash_vfs_power_loss_test.rs#L382-L500](repo://tests/crash_vfs_power_loss_test.rs#L382-L500)). Verification uses the derived encryption key directly (bypassing Argon2id for speed) and also validates the first/last states through full password derivation.

#### 4. Real SIGKILL Subprocess Test (`test_real_subprocess_sigkill_strict_wal_recovery`)

Spawns a live child worker that continuously writes self-checksumming payloads in `Strict` mode (both `Mmap` and `FileIo`), then abruptly sends `SIGKILL` ([repo://tests/crash_vfs_power_loss_test.rs#L540-L641](repo://tests/crash_vfs_power_loss_test.rs#L540-L641)). After each kill:
- Reopens the image
- Runs `verify_integrity()` — must be clean
- Validates every file's embedded CRC32C self-checksum

This exercises the full end-to-end path: live WAL commits → kernel page cache → abrupt process termination → journal recovery on next mount.

## Additional Crash Safety Regression Tests

### `crash_safety_test.rs` ([repo://tests/crash_safety_test.rs](repo://tests/crash_safety_test.rs))

- **`test_flush_persistence`**: Explicit `flush()` + reopen verifies data durability
- **`test_drop_flush`**: Write + drop (no explicit flush) verifies `Drop` impl persistence
- **`test_block_overflow_safety_does_not_return_superblock`**: Boundary checks on block access

### `wal_and_concurrency_regressions_test.rs` ([repo://tests/wal_and_concurrency_regressions_test.rs](repo://tests/wal_and_concurrency_regressions_test.rs))

- **`test_write_data_journaled_cow_preserves_old_data_on_enospc`**: COW overwrite fails with ENOSPC must not corrupt live data
- **`test_strict_journal_ring_wrap_checkpoints_instead_of_dropping`**: 450 small files in Strict mode — snapshots raw bytes mid-operation, recovers and validates all files + fsck clean
- **`test_async_task_poll_panics_cleanly_on_worker_panic`**: Background task panic handling

### `data_integrity_regressions_test.rs` ([repo://tests/data_integrity_regressions_test.rs](repo://tests/data_integrity_regressions_test.rs))

- Truncate expand/shrink block alignment preservation across all storage/journal modes
- Double-indirect shrink preserves data and fsck
- Filtered reads and splice operations
- Chunk read cache invalidation on seekable overwrite

## Extending Failure Scenarios

To add new crash simulation scenarios:

1. **Add a new trace event type** in `crash_sim` ([repo://src/storage.rs#L176-L290](repo://src/storage.rs#L176-L290)) if a new I/O primitive needs recording (e.g., `fallocate`, `ioctl`)

2. **Extend `apply_trace_event`** in the test file to handle the new event during replay

3. **Add a new test function** following the pattern of the existing three intra-barrier cases:
   - Clone the durable base image
   - Apply the adversarial transformation
   - Call `assert_crash_image_valid`

4. **Add new workload operations** to `run_strict_workload_with_trace` to exercise new code paths

5. **For SIGKILL scenarios**, add a new worker variant in `sigkill_worker_helper` that exercises the target operation, and add a corresponding round in `test_real_subprocess_sigkill_strict_wal_recovery`

The test harness is designed so that **any sequence of `FileIoTraceEvent` can be adversarially mutated** (prefix cut, reorder, subset, torn write) and the verification logic (`fsck` + state equivalence to valid snapshots) remains the same.

## Related Documentation

- [DiskManager & Persistence](../architecture/disk_manager_and_persistence.md) — Durability modes, flush mechanisms, atomic rename
- [Metadata WAL & Journaling](../architecture/journal.md) — WAL protocol, frame layout, recovery, CRC32C
- [Integrity Checking & fsck](../architecture/integrity_checking_fsck.md) — Structural verification after recovery
- [Testing & Verification](../operations/testing_and_verification.md) — General testing strategy and CI integration
