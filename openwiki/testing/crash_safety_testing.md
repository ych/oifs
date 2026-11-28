---
type: "Reference"
title: "Crash Safety Testing"
description: "Documents crash safety validation including power-loss simulation, WAL replay verification, fsck after unclean shutdown, durability mode guarantees, and test scenarios for concurrent operations during crash."
tags: [crash-safety, testing, journal, wal, durability, fsck, power-loss, recovery]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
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
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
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

The [`DiskManagerInner::Drop`] implementation flushes the journal region first (if journaled), then calls `MmapMut::flush` on the backing storage ([repo://src/disk.rs#L774-L794](repo://src/disk.rs#L774-L794)). This ensures data persistence even without an explicit flush, and the journal region is flushed first so the log describing pending metadata does not lag behind the metadata itself. This is validated by the `test_drop_flush` test ([repo://tests/crash_safety_test.rs#L53-L85](repo://tests/crash_safety_test.rs#L53-L85)).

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

For metadata mutations, OIFS uses a circular ring-buffer WAL (journal) that records transactions before they are applied in-place ([repo://src/journal.rs](repo://src/journal.rs)). On mount, `JournalRing::recover` replays all valid frames from `tail` to `head`, stopping at the first invalid frame (torn write or corruption). The recovery flow is strictly ordered:

1. **Snapshot** — copy the journal region to a local buffer
2. **Validate & Decode** — walk frames from `tail` to `head`, verifying CRC32C and commit marker
3. **Redo Replay** — apply every `MetadataOp` (absolute post-image writes: bitmap bit sets, full inode overwrites, block slice overwrites)
4. **Flush** — `backing.flush()` forces all replayed metadata to stable storage **before** the WAL header is reset
5. **Clean Marker** — write a fresh `JournalState` with `head = 0`, `tail = 0`, `cleanly_unmounted = true` into the header block and flush it

This guarantees that a crash immediately after recovery never drops replayed transactions ([repo://src/disk.rs#L2394-L2440](repo://src/disk.rs#L2394-L2440)).

```mermaid
sequenceDiagram
    participant M as Mount
    participant R as JournalRing::recover
    participant I as ImageBacking
    participant H as Header

    M->>R: snapshot journal region
    R->>R: decode frames from tail to head
    alt frame valid (CRC + marker)
        R->>I: apply_op_in_place(op)
    else frame invalid (torn/corrupt)
        R->>R: stop replay
    end
    R->>I: flush() all replayed metadata
    R->>H: write clean state (head=0, tail=0, cleanly_unmounted=1)
    R-->>M: return tx_count
```

### FSCK Structural Consistency Check

The integrity checker (`DiskManager::verify_integrity`) performs a single-pass set-theoretic verification between bitmap allocation states and directory reachability ([repo://src/disk/maintenance.rs#L1687-L1840](repo://src/disk/maintenance.rs#L1687-L1840)). It detects five corruption categories:

| Category | Definition | Severity |
|----------|------------|----------|
| Orphan Inodes | Allocated in inode bitmap but unreferenced by directories | Medium |
| Leaked Blocks | Allocated in data bitmap but not mapped by any inode | Low |
| Missing Blocks | Referenced by inodes but marked free in bitmap | **Critical** |
| Cross-Linked Blocks | Single block mapped by multiple inodes | **Critical** |
| Corrupted Inodes | Format decoding or CRC32C verification failure | **Critical** |

The `is_clean` flag is true only when all five vectors are empty.

## Crash Safety Test Suite

### 1. `crash_vfs_power_loss_test.rs` — Exhaustive Power-Loss Simulation

This test file (`tests/crash_vfs_power_loss_test.rs`) implements SQLite/littlefs-inspired crash simulation using `oifs::storage::crash_sim` to record every exact `pwrite(2)`, `set_len(2)`, and `sync_data(2)` barrier issued by `StorageMode::FileIo + DurabilityMode::Strict`. It replays exhaustive fault-injection scenarios across all major Strict WAL operations:

#### Test Workflow

```rust
fn run_strict_workload_with_trace(...) -> (Vec<u8>, SuperBlock, Vec<FsSnapshot>, Vec<FileIoTraceEvent>)
```

The workload exercises seven distinct Strict commit points, capturing valid filesystem snapshots after each:

1. **Small WAL-inline create** (< 8 KiB) — inline create_file_with_data
2. **Ordered-mode large write** (> 8 KiB) + crash-atomic `write_data_truncated`
3. **Seekable 64K write** (create + payload write are two distinct Strict commit points)
4. **Explicit WriteBatch** (mkdir + create + rename + delete in one transaction)
5. **Truncate shrink & expand**
6. **Online defragmentation**
7. **In-place grow** + post-grow write

Each operation produces a `FileIoTraceEvent` (Write, SetLen, Sync) recorded by the crash simulator.

#### Exhaustive Prefix Cuts

```rust
#[test]
fn test_crash_vfs_exhaustive_prefix_cuts_all_strict_operations() {
    // Apply events 0..=N sequentially, verifying after each mutating event
    // that the recovered filesystem matches one of the valid atomic commit points
}
```

Verifies that after any prefix of trace events (simulating power loss at any write point), WAL recovery restores the filesystem to a valid state matching one of the captured atomic commit snapshots.

#### Adversarial Intra-Barrier Reordering & Subset Drops

```rust
#[test]
fn test_crash_vfs_intra_barrier_reordering_drops_and_512b_torn_sectors() {
    // Split events into sync epochs (barriers)
    // Within each epoch:
    //   - Case A: Only LAST write persists (all prior writes dropped)
    //   - Case B: Random subsets with reordering (6 variants per epoch)
    //   - Case C: 512-byte torn-sector writes + 32-byte torn WAL ring frames
}
```

Simulates disk controller behavior where only a subset of writes within a barrier window reach the platter, and exercises torn-write detection at both 512-byte sector granularity and 32-byte WAL frame header granularity.

#### Torn-Write Injection Points

- **Data blocks**: 512-byte prefix truncations with `0x00` or `0xFF` fill
- **WAL ring frames**: 32-byte (header-only) and 512-byte truncations
- Both plain and encrypted images are tested (`test_crash_vfs_encrypted_wal_strict_power_loss`)

#### Live SIGKILL Recovery Tests

```rust
#[test]
fn test_crash_vfs_real_sigkill_strict_mmap_and_fileio() {
    // Spawn child worker writing self-checksumming payloads in Strict mode
    // Abruptly send SIGKILL
    // Verify WAL recovery and fsck cleanliness on reopen
}
```

Validates real process-kill scenarios with both `Mmap` and `FileIo` storage modes.

### 2. `data_integrity_regressions_test.rs` — Bit-Flip Detection, Cache Coherency, and FSCK Repair

This test file (`tests/data_integrity_regressions_test.rs`) covers end-to-end regression tests for core data integrity:

#### Bit-Flip Corruption Detection & FSCK Repair

Tests verify that `verify_integrity` detects and reports:
- Single-bit flips in inode records (caught by CRC32C)
- Bitmap corruption (orphan inodes, leaked/missing/cross-linked blocks)
- Chunk reference validation (deduplication detection)

```rust
#[test]
fn test_journaled_double_indirect_shrink_preserves_data_and_fsck() {
    // Writes incompressible data > 522 blocks (enters Double Indirect)
    // Shrinks across DIB->SIB->Direct boundaries
    // Verifies fsck clean after each transition
}
```

#### Cache Coherency Validation

```rust
#[test]
fn test_non_journaled_seekable_overwrite_invalidates_chunk_read_cache() {
    // Warm ChunkReadCache with sub-chunk read_at
    // Overwrite chunk in-place (non-journaled)
    // Verify cache invalidation returns fresh data, not stale
}
```

```rust
#[test]
fn test_concurrent_same_second_writers_and_async_blob_cache_consistency() {
    // 3 concurrent threads overwriting same files within same second
    // modified_at timestamps stay identical
    // Verify decoded_blob_cache returns consistent data, not mixed/stale bytes
}
```

#### Filtered Reads & Splice Re-encoding

```rust
#[test]
fn test_uncompressed_filtered_read_at_and_splice() {
    // Write with delta/shuffle/bitshuffle filters (no compression)
    // read_data, read_at, FileReadHandle::read_at, read_at_async all unapply filters
    // splice_range_to into unfiltered destination uses LogicalReencode (not raw block copy)
}
```

#### Bounded Allocator Wraparound

Tests that the block allocator correctly handles wraparound without corruption when the hint wraps past the end of the bitmap.

### 3. `wal_and_concurrency_regressions_test.rs` — Concurrent Metadata Ops + Crash Injection + Replay

This test file (`tests/wal_and_concurrency_regressions_test.rs`) validates WAL crash-safety under concurrency and session failover:

#### COW ENOSPC Preserves Old Data

```rust
#[test]
fn test_write_data_journaled_cow_preserves_old_data_on_enospc() {
    // Create file with 80 KiB data
    // Attempt 180 KiB COW overwrite (fails ENOSPC)
    // Verify original 80 KiB data intact and fsck clean on reopen
}
```

#### Strict Journal Ring Wrap with Auto-Checkpoint

```rust
#[test]
fn test_strict_journal_ring_wrap_checkpoints_instead_of_dropping() {
    // Create 450 small files in Strict mode (triggers ring wrap)
    // Snapshot raw bytes while open (simulating power loss before Drop)
    // Recover and verify all 450 files present with correct data
}
```

Verifies that Strict mode auto-checkpoints before wrapping over uncheckpointed frames, even without explicit `flush()` calls.

#### Async Task Poll Panic Safety

```rust
#[test]
fn test_async_task_poll_panics_cleanly_on_worker_panic() {
    // Spawn background task that panics
    // Poll must panic cleanly rather than hanging indefinitely
}
```

#### Concurrent Writers + Async Blob Cache Consistency

```rust
#[test]
fn test_concurrent_same_second_writers_and_async_blob_cache_consistency() {
    // 3 threads overwriting standard compressed and seekable files
    // Verify read_data_async returns uniform fill (no mixed/stale bytes)
    // Verify fsck clean after concurrent storm
}
```

#### Session Failover with Canonicalization

```rust
#[test]
fn test_session_failover_keeps_promoted_ipc_server_alive() {
    // Master session creates file, writes data
    // Two client sessions connect
    // Drop master (triggers failover)
    // Client1 writes, Client2 and new Client3 see updated data
    // Verify IPC server survives master exit
}
```

#### Basic Crash Safety Tests

The original `crash_safety_test.rs` provides foundational tests:

```rust
#[test]
fn test_flush_persistence() { ... }     // Explicit flush survives reopen
#[test]
fn test_drop_flush() { ... }            // Implicit drop flush survives reopen
#[test]
fn test_block_overflow_safety_does_not_return_superblock() { ... }
```

## Durability Mode Guarantees Summary

| Operation | Lazy | RangeAsync | Strict | LegacyWholeMmapAsync |
|-----------|------|------------|--------|----------------------|
| Process crash (SIGKILL) | ✅ Page cache | ✅ Page cache | ✅ Page cache | ✅ Page cache |
| Power loss (no flush) | ❌ Lost | ⚠️ May lose recent | ✅ Durable | ⚠️ May lose recent |
| Explicit `flush()` | ✅ | ✅ | ✅ | ✅ |
| Implicit `Drop` flush | ✅ | ✅ | ✅ | ✅ |
| WAL frame durability | Async | Async | Sync per-tx | Async |
| In-place metadata durability | Async | Async | Sync per-tx | Async |
| Checkpoint behavior | Never | Never | Auto at 50% ring | Never |
| Per-mutation `msync` syscalls | 0 | 1 (ASYNC) | 1 (SYNC) | 1 (ASYNC full map) |

### Strict Mode Commit Protocol

Under `DurabilityMode::Strict`, each metadata transaction follows:

1. **WAL Append**: Frame written to ring buffer
2. **WAL Flush**: `flush_range` on frame + header (sync)
3. **In-Place Apply**: Metadata mutations applied to image
4. **In-Place Flush**: `sync_mutation_ranges` on mutated ranges (sync)
5. **Checkpoint**: `checkpoint_to(head_before_apply)` advances tail

If ring usage reaches 50% capacity, `maybe_checkpoint` triggers an automatic flush+checkpoint cycle.

### RangeAsync Batching

Under `DurabilityMode::RangeAsync`, dirty ranges are accumulated in `pending_async_ranges` and drained in coalesced batches outside the write lock, eliminating per-op `msync(MS_ASYNC)` syscall overhead ([repo://src/disk.rs#L654-L730](repo://src/disk.rs#L654-L730)). Batches drain when:
- `RANGE_ASYNC_BATCH_OPS` (default 32) operations accumulated
- `RANGE_ASYNC_BATCH_BYTES` (default 256 KiB) accumulated
- 256 ranges accumulated
- Explicit `flush()` or `Drop`

## Related Pages

- [Metadata WAL / Journaling](../architecture/journal.md) — WAL design, recovery flow, checkpointing
- [Filesystem Integrity Checking (fsck)](../architecture/integrity_checking_fsck.md) — Structural verification phases, corruption categories, remediation
- [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) — Durability modes, flush paths, `commit_journal_ops`
- [Integration Testing](../testing/integration_testing.md) — End-to-end test scenarios
- [Operations: Testing and Verification](../operations/testing_and_verification.md) — Test execution, CI integration
