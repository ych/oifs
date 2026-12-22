---
type: "Reference"
title: "Crash Safety Testing"
description: "Documents crash safety validation including power-loss simulation via fault injection VFS, WAL replay verification, metadata atomicity tests, and the crash_vfs_power_loss_test harness."
tags: [crash-safety, testing, journal, wal, durability, fsck, power-loss, recovery]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-9aac3242153060207ee25af4
    resource: repo://tests/crash_safety_test.rs
  - id: openwiki-source-98b522e99a54bc6a6d310073
    resource: repo://tests/crash_vfs_power_loss_test.rs
  - id: openwiki-source-c38ddb3214a8af6e330ff8e3
    resource: repo://tests/data_integrity_regressions_test.rs
  - id: openwiki-source-909009dd87b5cef658a4786c
    resource: repo://tests/dst_fault_injection_test.rs
  - id: openwiki-source-2ec9751b57600f8825a045e7
    resource: repo://tests/wal_and_concurrency_regressions_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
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

The [`DiskManagerInner::Drop`] implementation flushes the journal region first (if journaled), then calls `MmapMut::flush` on the backing storage ([repo://src/disk.rs#L1019-L1040](repo://src/disk.rs#L1019-L1040)). This ensures data persistence even without an explicit flush, and the journal region is flushed first so the log describing pending metadata does not lag behind the metadata itself. This is validated by the `test_drop_flush` test ([repo://tests/crash_safety_test.rs#L53-L85](repo://tests/crash_safety_test.rs#L53-L85)).

```rust
impl Drop for DiskManagerInner {
    fn drop(&mut self) {
        let fenced = self.fenced_out.load(std::sync::atomic::Ordering::Acquire)
            || (!self.read_only && DiskManager::verify_master_fencing_locked(self).is_err());
        let (flush_journal, flush_backing) = Self::should_sync_on_drop(
            self.read_only || fenced,
            self.superblock.has_journal_layout(),
        );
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
        // Explicitly release the whole-file OFD lock before closing `self.file` so a
        // concurrent `fork() -> execve()` in another thread cannot hold the lock via an
        // inherited duplicate descriptor.
        DiskManager::unlock_whole_file(&self.file);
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

When a filesystem is created with journaling enabled, metadata mutations (`create_file`, `delete_file`, `mkdir`, ...) are first recorded as a checksummed transaction in a fixed-size circular ring buffer, flushed to stable storage, and only then applied in place ([repo://src/journal.rs#L1-L50](repo://src/journal.rs#L1-L50)). A crash therefore always leaves the filesystem in a recoverable state: on the next mount, durable-but-unapplied transactions are replayed (Redo) automatically, without a full-image `fsck` scan.

Key design properties:
- **100% backward compatible**: The [`SuperBlock`] struct is unchanged — a journaled image is distinguished purely by its geometry (`inode_table_block >= 3 + JOURNAL_RESERVED_BLOCKS`) plus a magic word inside the journal header block.
- **Idempotent redo**: Every [`MetadataOp`] is a *post-image* write or an absolute bit set, never an increment or a relative offset. Replaying a transaction any number of times yields the same filesystem state.
- **Torn-write detection**: Each frame carries a CRC32C (Castagnoli) over its header body and payload, plus a trailing commit marker. A partially written frame fails verification and is discarded during recovery.
- **Every metadata mutation must be journaled**: A transaction left pending in the ring becomes *stale* the moment an unjournaled path modifies the same metadata.

#### Journal Geometry

- **Header block**: Block 3 (`JOURNAL_HEADER_BLOCK`) holds a 40-byte persistent header with `head`, `tail`, `tx_seq`, and `cleanly_unmounted` fields.
- **Ring buffer**: 32 blocks (`JOURNAL_RING_BLOCKS`) of transaction frames following the header.
- **First inode table block**: Block 36 (`JOURNAL_INODE_TABLE_BLOCK`) for journaled images (vs block 3 for non-journaled).

#### Transaction Frame Format

Two frame formats are supported:
- **Legacy (`TX_MAGIC` = `"WALT"`)**: 20-byte header (`tx_seq`, `payload_len`, `crc32c`) + payload + 4-byte commit marker (`0xDEAD_BEEF`).
- **Epoch-fenced v2 (`TX_MAGIC_V2` = `"WAL2"`)**: 28-byte header adding `master_epoch` for fencing.

Frames are validated during recovery by checking CRC32C and the commit marker. Corrupt or torn frames are discarded.

#### Commit Protocol (Strict Mode)

Under `DurabilityMode::Strict`, `commit_journal_tx` uses a two-barrier protocol ([repo://src/disk.rs#L4755-L4900](repo://src/disk.rs#L4755-L4900)):

1. **Barrier #1**: Stage the WAL frame into the ring (including any wrap-pad zeroing), flush the frame payload and wrap-pad to stable storage, **before** advancing the Block 0 header `head`.
2. **Barrier #2**: Update Block 0 journal header `head` and `tx_seq`, flush the header block.

This ordering ensures a torn or reordered power-loss write can never advance `head` ahead of unpersisted frames.

#### Non-Strict Path

Under `Lazy`, `RangeAsync`, or `LegacyWholeMmapAsync`, a single-write fast path appends to the ring and flushes the region without the intermediate barrier. `RangeAsync` relies on async `msync` for range durability; `Lazy` requires explicit `flush()` or `Drop`.

### WAL Replay Verification

On mount, if the journal header indicates an unclean shutdown (`cleanly_unmounted == false` or `head != tail`), the recovery path replays all valid transactions between `tail` and `head` ([repo://src/journal.rs#L1892-L1950](repo://src/journal.rs#L1892-L1950)):

```rust
pub fn recover<F>(&mut self, apply: F) -> Result<usize, JournalError>
where
    F: FnMut(&MetadataOp) -> Result<(), JournalError>,
{
    self.recover_with_min_epoch(0, apply)
}
```

The replay walks valid committed frames in ring order using `for_each_valid_frame_in_ring` ([repo://src/journal.rs#L1526-L1580](repo://src/journal.rs#L1526-L1580)), which:
- Validates frame CRC32C and commit marker
- Enforces monotonically increasing `tx_seq` (rejecting torn/stale frames from earlier laps)
- Skips frames whose `master_epoch` is fenced out (`0 < tx.master_epoch < min_epoch`)

Each `MetadataOp` is applied idempotently via `apply_op_in_place` ([repo://src/journal.rs#L1350-L1500](repo://src/journal.rs#L1350-L1500)). Operations include:
- `SetInodeBitmap` / `SetDataBitmap` / `SetDataBitmapRange` — absolute bit sets
- `WriteInode` — full 256-byte inode post-image copy
- `WriteBlockSlice` — payload slice copy into data blocks

Because every operation writes a post-image, replay is idempotent: `apply(op); apply(op)` is indistinguishable from `apply(op)`.

#### Dirty Metadata Recovery

The journal recovers **inode bitmap**, **data bitmap**, **inode tables**, and **directory data blocks** atomically. A crashed transaction that allocated an inode and initialized its directory entry will have both the bitmap bit and the inode post-image in the same WAL transaction. Replay restores both or neither, preserving the invariant that every allocated inode has a valid on-disk image.

#### Inode/Link Consistency

Directory entries are written as `WriteBlockSlice` ops targeting the directory's data blocks. The corresponding inode allocation (`SetInodeBitmap` + `WriteInode`) is in the same transaction. After replay, `fsck` (see below) validates that:
- Every directory entry points to a referenced inode (`mark_inode_referenced`)
- Every referenced inode is reachable from the root directory
- No data block is cross-linked (referenced by multiple inodes)
- No inode or block falls outside the image bounds

This eliminates the need for a separate `fsck` pass to fix link counts or orphan inodes after unclean shutdown — the WAL replay *is* the recovery.

### How Journaling Reduces `fsck` Need

On a non-journaled image, an unclean shutdown may leave bitmaps, inode tables, and directory blocks in an intermediate state, requiring a full-image `fsck` to reconstruct consistency. On a journaled image:

1. **Atomic commit**: Each metadata mutation is a single WAL transaction. Either the entire transaction is durable (and will be replayed) or it is not (and no partial state exists on disk).
2. **Idempotent replay**: Recovery replays the log; no scan of the entire inode table or data bitmap is needed.
3. **Structural validation**: `verify_integrity` (fsck) is still run as a sanity check after recovery, but it *never* finds structural corruption caused by an interrupted metadata update — it only validates that the recovered state is self-consistent.

The `verify_integrity` implementation ([repo://src/disk/maintenance.rs#L2026-L2300](repo://src/disk/maintenance.rs#L2026-L2300)) performs a single-pass reachable tree walk from the root inode, tracking referenced inodes and data blocks in compact bitsets, and reports:
- `orphan_inodes` — allocated but unreachable inodes
- `leaked_blocks` — bitmap-allocated but unreferenced blocks
- `missing_blocks` — referenced blocks not marked in bitmap
- `cross_linked_blocks` — blocks referenced multiple times
- `corrupted_inodes` — inodes with indirect block CRC failures

On a properly journaled image after crash recovery, `report.is_clean` should be `true`.

## DST Fault Injection Framework

The Deterministic Simulation Testing (DST) framework in `oifs::storage::crash_sim` provides systematic fault injection for crash safety validation ([repo://tests/dst_fault_injection_test.rs#L1-L50](repo://tests/dst_fault_injection_test.rs#L1-L50)). It records every exact `pwrite(2)`, `set_len(2)`, and `sync_data(2)` barrier issued by `StorageMode::FileIo + DurabilityMode::Strict`, then replays faults against the trace.

### Fault Injection Primitives

- **`fail_nth`**: Injects an error on the N-th matching I/O operation ([repo://tests/dst_fault_injection_test.rs#L62-L130](repo://tests/dst_fault_injection_test.rs#L62-L130)). Supports:
  - `FaultErrorKind::IoError` — generic I/O error
  - `FaultErrorKind::NoSpace` — ENOSPC simulation
  - `FaultErrorKind::TornWrite { keep_bytes: 512 }` — simulate partial sector write
- **`FaultTarget`**: Filters which operations to fault:
  - `AnyWriteOrSync` — all writes and syncs
  - `WriteOnly` — only writes
  - `ReadOnly` — only reads
- **`start_file_io_trace` / `take_file_io_trace`**: Records the exact sequence of file I/O events (`FileIoTraceEvent::Write`, `SetLen`, `Sync`) for deterministic replay.

### N-th I/O Fault Loop Methodology

Each test operation (inline create, large write, rename, WriteBatch, xattr, truncate, defragment) defines:
- `pre_state` — filesystem state before the operation
- `post_state` — filesystem state after successful completion

The fault loop iterates `n = 1..max_n`, injects a fault at the n-th I/O, reopens the image, runs `verify_integrity`, and asserts the recovered state equals **either** `pre_state` **or** `post_state` — never a divergent intermediate state ([repo://tests/dst_fault_injection_test.rs#L62-L130](repo://tests/dst_fault_injection_test.rs#L62-L130)).

```rust
for n in 1..=max_n {
    // Reset to pre-state image
    // Inject fault at n-th I/O
    // Reopen and verify fsck clean
    // Assert recovered state ∈ {pre_state, post_state}
}
```

The `run_nth_fault_loop_for_op` helper ([repo://tests/dst_fault_injection_test.rs#L62-L130](repo://tests/dst_fault_injection_test.rs#L62-L130)) parameterizes this pattern across operations:
- **Inline small create_file_with_data** (≤ 8 KiB Strict WAL data-journaling path)
- **Large ordered-mode create_file_with_data** (32 KiB)
- **Rename overwriting target with xattr**
- **WriteBatch** (create + delete + rename in single atomic commit)
- **SetXattr + Truncate Seekable 64K + Defragment(InPlace)**

### Torn-Write Simulation

The framework simulates 512-byte atomic disk sector torn writes by truncating a recorded write event to a prefix (512 bytes or 32 bytes for WAL ring frames) and filling the remainder with `0x00` or `0xFF` ([repo://tests/dst_fault_injection_test.rs#L470-L520](repo://tests/dst_fault_injection_test.rs#L470-L520)). This tests:
- CRC32C detection of torn WAL frames (32-byte header truncation)
- Filesystem integrity when data block writes are partially persisted

The `test_systematic_sector_torn_write_recovery_journaled_strict` test ([repo://tests/dst_fault_injection_test.rs#L401-L470](repo://tests/dst_fault_injection_test.rs#L401-L470)) exercises torn writes on:
- Single-transaction Seekable 64K `write_data`
- Single-transaction large raw `create_file_with_data` (32 KiB)

### Seeded DST with Reference Model

Beyond N-th I/O loops, the framework supports seeded deterministic simulation with an in-memory Reference Model (`FsState`) that mirrors the filesystem's directory tree, file contents, and xattrs. The simulation ([repo://tests/dst_fault_injection_test.rs#L600-L800](repo://tests/dst_fault_injection_test.rs#L600-L800)):
1. Executes a random operation sequence against both the real `DiskManager` and the Reference Model
2. At each step, optionally injects faults (power loss, I/O error)
3. After each crash/recovery, compares the real filesystem state to the Reference Model state
4. Verifies `verify_integrity().is_clean` and state equivalence

This provides authoritative equivalence checking for both plaintext and encrypted images.

The `adversarial_power_loss_replays` function ([repo://tests/dst_fault_injection_test.rs#L530-L600](repo://tests/dst_fault_injection_test.rs#L530-L600)) partitions the trace into unsynced intervals strictly between `Sync` barriers, then for each interval:
- **Drops random writes** (simulating power loss before flush)
- **Reorders writes** (simulating out-of-order disk completion)
- **Injects torn writes** (512-byte for data, 32-byte for WAL ring frames)
- Mounts the corrupted image and asserts recovered state matches a valid atomic commit point

The `test_dst_seeded_random_workload_and_power_loss_crash_replay` test ([repo://tests/dst_fault_injection_test.rs#L600-L800](repo://tests/dst_fst_fault_injection_test.rs#L600-L800)) runs 45 steps per seed with operations: create/overwrite files (raw, compressed, seekable), mkdir, set/remove xattr, rename, delete, truncate, defragment — crashing every 7th step.

## Crash VFS Power-Loss Test Harness

The `crash_vfs_power_loss_test` suite ([repo://tests/crash_vfs_power_loss_test.rs](repo://tests/crash_vfs_power_loss_test.rs)) provides exhaustive power-loss simulation using the VFS trace recorded under `Strict` mode.

### Test Scenarios

#### 1. Exhaustive Prefix Cuts (`test_crash_vfs_exhaustive_prefix_cuts_all_strict_operations`)

Records a workload trace covering all major Strict WAL operations ([repo://tests/crash_vfs_power_loss_test.rs#L100-L180](repo://tests/crash_vfs_power_loss_test.rs#L100-L180)):
- Small WAL-inline `create_file_with_data` (≤ 8 KiB)
- Ordered-mode large write (> 8 KiB) with `write_data_truncated`
- Seekable 64K write (two distinct commit points: create + payload)
- `WriteBatch` (mkdir + create + rename + delete in single atomic commit)
- `truncate` shrink & expand
- Online `defragment` (InPlace mode)
- In-place `grow` + post-grow write

Then replays **every prefix** of the trace (0..=N events applied), mounting and verifying each crashed image recovers to a valid atomic commit point.

#### 2. Intra-Barrier Reordering, Drops, and 512B Torn Sectors (`test_crash_vfs_intra_barrier_reordering_drops_and_512b_torn_sectors`)

Groups trace events by `Sync` barriers (epochs). Within each epoch ([repo://tests/crash_vfs_power_loss_test.rs#L200-L350](repo://tests/crash_vfs_power_loss_test.rs#L200-L350)):
- **Case A**: Only the LAST write hits disk (all prior writes in epoch dropped)
- **Case B**: Random subsets with reordered flush (simulating out-of-order disk completion)
- **Case C**: 512-byte torn writes on each write event; 32-byte torn WAL ring frames (header truncation)

#### 3. Encrypted WAL Strict Power Loss (`test_crash_vfs_encrypted_wal_strict_power_loss`)

Repeats the prefix cuts and intra-barrier scenarios against an Argon2id-encrypted image, verifying recovery through full password derivation and direct key access ([repo://tests/crash_vfs_power_loss_test.rs#L350-L500](repo://tests/crash_vfs_power_loss_test.rs#L350-L500)).

#### 4. Real `SIGKILL` Subprocess Recovery (`test_real_subprocess_sigkill_strict_wal_recovery`)

Spawns a live child worker writing self-checksumming payloads in `Strict` mode (both `Mmap` and `FileIo`), abruptly sends `SIGKILL` at randomized intervals, then verifies ([repo://tests/crash_vfs_power_loss_test.rs#L550-L641](repo://tests/crash_vfs_power_loss_test.rs#L550-L641)):
- WAL recovery completes
- `verify_integrity().is_clean`
- All surviving file payloads pass CRC32C self-check

The worker (`sigkill_worker_helper`) continuously:
- Overwrites 12 rotating files with self-checksumming payloads (`OIFS_CHK:<seq>:<crc>:<body>`)
- Every 4th step executes a `WriteBatch` (delete + create)
- Runs until `SIGKILL` terminates it

### Invariants Checked

For every crash image, the harness asserts:
1. **`verify_integrity().is_clean == true`** — no orphans, leaks, missing blocks, cross-links, or corrupted inodes
2. **State equivalence** — recovered filesystem state (directories, files, xattrs) matches one of the valid atomic commit points recorded during the workload
3. **Payload integrity** — self-checksumming file payloads verify CRC32C after recovery

These invariants ensure the WAL provides **crash atomicity** (each operation either fully commits or fully rolls back) and **durability** (committed operations survive power loss).

## Bit-Flip & Hostile Image Fuzz Testing

The `bitflip_corrupt_image_fuzz_test` suite ([repo://tests/bitflip_corrupt_image_fuzz_test.rs](repo://tests/bitflip_corrupt_image_fuzz_test.rs)) validates robustness against arbitrary corruption:

### Targeted Region Bit-Flips

Flips single bits in critical regions across plain, WAL, and encrypted images with Zstd dictionaries ([repo://tests/bitflip_corrupt_image_fuzz_test.rs#L100-L200](repo://tests/bitflip_corrupt_image_fuzz_test.rs#L100-L200)):
- Superblock magic and fields
- Inode and data bitmaps
- WAL header and ring
- Inode table slots (raw and seekable)
- Root directory block
- Data area blocks

Tests both `StorageMode::Mmap` and `StorageMode::FileIo`, asserting no panics, OOMs, or hangs across `open` → `list_dir` → `read_data` → `read_at` → `verify_integrity` → `defragment` → `vacuum`.

### Encrypted Image Corruption

For encrypted images, additionally tests ([repo://tests/bitflip_corrupt_image_fuzz_test.rs#L200-L350](repo://tests/bitflip_corrupt_image_fuzz_test.rs#L200-L350)):
- Ciphertext payload bit-flips → clean decryption failure
- Inode v3 CRC32C corruption → `read_inode` fails, `verify_integrity` reports `corrupted_inodes`
- Argon2id salt/superblock corruption → password derivation handled gracefully
- Wrong key / no key access → clean authentication failure

### CRC-Valid Forged Hostile Inodes

Constructs inodes with valid CRC32C but malicious contents ([repo://tests/bitflip_corrupt_image_fuzz_test.rs#L350-L494](repo://tests/bitflip_corrupt_image_fuzz_test.rs#L350-L494)):
- Block pointers outside image bounds (`block_count`, `block_count + 1`)
- Indirect block pointers targeting superblock/bitmaps/inode table
- Seekable 64K chunks with invalid `chunk_index` or `start_block`
- Directory entries with `inode_id` ≥ `usable_inode_count`

Verifies all such images open safely, `read_inode`/`read_data` return errors cleanly, and `verify_integrity` reports corruption without panicking.

## Related Pages

- [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) — durability modes, flushing, mmap vs FileIo
- [Journal Architecture](../architecture/journal.md) — WAL internals, frame format, recovery algorithm
- [Integration Testing](../testing/integration_testing.md) — broader test strategy
- [Encrypted Workflows](../workflows/encrypted_workflows.md) — encryption and crash safety interaction
- [Fsck Workflow](../workflows/fsck_workflow.md) — structural consistency checking
