---
type: architecture
title: Rename & Atomic Operations
description: Documents the atomic POSIX rename implementation with WAL transactions, SIV re-encryption for cross-directory moves on encrypted filesystems, FUSE_RENAME/RENAME2 opcode handling, CAS-based generation conflict detection, write lease protocol, and the MetadataOp journal framing for create/delete/mkdir/rename.
tags: [rename, wal, encryption, fuse, journaling, atomic-operations, cas, write-lease]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-c93d4941efcf178c83bc9fe8
    resource: repo://src/shared_lock.rs
  - id: openwiki-source-570fbb4f04f46180da6b56fb
    resource: repo://src/shared_volume.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Rename & Atomic Operations

This page documents the atomic POSIX rename implementation in OIFS, covering the FUSE opcode handling, the WAL transaction structure using `MetadataOp` variants, SIV filename re-encryption when moving across directories on encrypted filesystems, CAS-based generation conflict detection, the write lease protocol for concurrent write exclusion, and the single-transaction atomicity guarantees for rename, create, delete, and mkdir operations.

## FUSE Opcode Handling

### FUSE_RENAME (Legacy)

The legacy `FUSE_RENAME` opcode (value `23` on Linux) carries only `newdir: u64` followed by two NUL-terminated names. The macOS FUSE implementation may extend this to 16 bytes with an optional flags field.

```rust
// src/fuse.rs:3829-3858
FuseOpcode::Rename => {
    let Some(newdir) = read_u64_le(payload, 0) else {
        return FuseOutHeader::error_frame(unique, -libc::EINVAL);
    };
    // On Linux, `fuse_rename_in` is 8 bytes (`newdir: u64`).
    // On macOS (macFUSE 4.x/5.x), `fuse_rename_in` may be 16 bytes
    // (`newdir: u64, flags: u32, padding: u32`) when `FUSE_RENAME` carries flags.
    let (raw_flags, names_slice) = if platform == FuseAbiPlatform::MacOs
        && payload.len() > 16
        && payload[12..16] == [0, 0, 0, 0]
        && (payload[8] == 0 || payload[9..12] == [0, 0, 0])
    {
        (read_u32_le(payload, 8).unwrap_or(0), &payload[16..])
    } else {
        (0, &payload[8..])
    };
    let flags = match map_rename_flags(platform, raw_flags) {
        Ok(f) => f,
        Err(e) => return FuseOutHeader::error_frame(unique, e),
    };
    let (old_name, new_name) = match parse_fuse_two_names(names_slice) {
        Ok(pair) => pair,
        Err(e) => return FuseOutHeader::error_frame(unique, e),
    };
    match self.rename(dm, hdr.nodeid, old_name, newdir, new_name, flags) {
        Ok(()) => FuseOutHeader::ok_frame(unique, &[]),
        Err(e) => FuseOutHeader::error_frame(unique, e),
    }
}
```

The macOS-specific path parses a 16-byte header (`newdir: u64`, `flags: u32`, `padding: u32`) and extracts flags from bytes 8–11 when the padding bytes 12–15 are zero and the upper flag bytes 9–11 are zero (allowing only the low byte to carry flags).

### FUSE_RENAME2 (Modern, with Flags)

The modern `FUSE_RENAME2` opcode (value `28` on Linux) uses a fixed 16-byte header (`newdir: u64, flags: u32, padding: u32`) followed by the two names. The only flag currently supported is `FUSE_RENAME_NOREPLACE` (bit 0).

```rust
// src/fuse.rs:3860-3888
FuseOpcode::Rename2 => {
    let (Some(newdir), Some(raw_flags)) =
        (read_u64_le(payload, 0), read_u32_le(payload, 8))
    else {
        return FuseOutHeader::error_frame(unique, -libc::EINVAL);
    };
    if payload.len() < 16 {
        return FuseOutHeader::error_frame(unique, -libc::EINVAL);
    }
    let flags = match map_rename_flags(platform, raw_flags) {
        Ok(f) => f,
        Err(e) => return FuseOutHeader::error_frame(unique, e),
    };
    let (old_name, new_name) = match parse_fuse_two_names(&payload[16..]) {
        Ok(pair) => pair,
        Err(e) => return FuseOutHeader::error_frame(unique, e),
    };
    match self.rename(dm, hdr.nodeid, old_name, newdir, new_name, flags) {
        Ok(()) => FuseOutHeader::ok_frame(unique, &[]),
        Err(e) => FuseOutHeader::error_frame(unique, e),
    }
}
```

Flag validation is centralized in `map_rename_flags`:

```rust
// src/fuse.rs:2725-2745
fn map_rename_flags(platform: FuseAbiPlatform, raw_flags: u32) -> Result<u32, i32> {
    // Bit 0: FUSE_RENAME_NOREPLACE (RENAME_EXCL on Linux)
    // Bits 1+: reserved / RENAME_EXCHANGE (not implemented)
    if raw_flags & !1 != 0 {
        return Err(-libc::EINVAL);
    }
    Ok(raw_flags)
}
```

Unsupported flags (including `RENAME_EXCHANGE` = bit 1) are rejected with `-EINVAL` — the kernel-side `RENAME_EXCHANGE` atomic swap operation is not implemented.

## POSIX Rename Semantics

`DiskManager::rename_detailed` (and the `no_replace` variant `rename_noreplace`) implement full POSIX `renameat2` semantics inside a single exclusive write lock acquisition. The core logic lives in `rename_internal` (`src/disk.rs:10755`).

### Validation Rules

| Scenario | Behavior |
|----------|----------|
| Source and destination are the same entry (`same_parent && old_name == new_name`) | No-op success unless `RENAME_NOREPLACE` is set, then `-EEXIST` |
| Destination exists, `RENAME_NOREPLACE` set | `-EEXIST` |
| Source is directory, destination is non-directory | `-ENOTDIR` |
| Source is non-directory, destination is directory | `-EISDIR` |
| Destination is non-empty directory | `-ENOTEMPTY` |
| Moving directory into itself or a descendant | `-EINVAL` (cycle prevention) |
| Regular file → regular file (overwrite) | Atomic replace: victim inode & blocks freed, source entry moved |
| Directory → empty directory (overwrite) | Atomic replace: victim inode & blocks freed, source entry moved |

### Cycle Prevention

When the source is a directory, a BFS ancestor check (`is_ancestor_dir`) walks the destination directory tree to ensure the source is not being moved into its own subtree. The check is skipped for same-parent renames unless the names are identical.

```rust
// src/disk.rs:10819-10828
if src_inode.mode == crate::inode::FileType::Directory
    && (src_inode_id == new_parent_inode_id
        || (!same_parent
            && Self::is_ancestor_dir(guard, src_inode_id, new_parent_inode_id)?))
{
    return Err(DiskManagerError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "Cannot move a directory into itself or its subdirectory",
    )));
}
```

## Cross-Directory Rename on Encrypted Filesystems

On encrypted images, directory entry names are stored as deterministic AEAD ciphertexts bound to the **parent directory inode ID** (`parent_inode`). This means a cross-directory rename **must recompute the filename ciphertext** because the SIV nonce and AAD both incorporate `parent_inode`.

### SIV Filename Encryption

- **v1/v2 (XChaCha20-Poly1305)**: 192-bit BLAKE2b SIV; nonce = `BLAKE2b(key, parent_inode, plaintext)[:12]`.
- **v3 (AES-256-GCM-SIV, default)**: RFC 8452 deterministic AEAD; nonce = `"OFN3" || parent_inode (8 bytes)`; AAD = `_e_` prefix.

```rust
// src/encryption.rs:1430-1470
pub fn encrypt_filename_for_scheme(
    key: &EncryptionKey,
    parent_inode: u64,
    name: &str,
    scheme: u8,
) -> Result<String, EncryptionError>
```

During cross-directory rename, `stored_filename` is called for both source and destination parents, producing different ciphertexts for the same plaintext name. The **payload blocks are never re-encrypted** — only the directory entry name changes. The inode ID and its encryption nonce (for file payload) remain unchanged.

### Test Verification

`test_rename_encrypted_cross_directory_recomputes_siv_without_touching_payload` (`tests/rename_test.rs:165`) confirms:
1. Source inode ID and payload block pointers are preserved.
2. Ciphertext filename in destination directory differs from source.
3. Decryption after remount yields original plaintext.

## CAS-Based Generation Conflict Detection (Lost-Update Prevention)

Every inode carries a persistent **generation counter** (`Inode::generation`, `u64`) that is atomically incremented on every metadata or data mutation. This enables optimistic concurrency control for conditional writes (CAS — Compare-And-Swap) across threads and processes.

### Inode Generation Counter

```rust
// src/inode.rs:236
pub fn bump_generation(&mut self) {
    self.generation = self.generation.wrapping_add(1);
}
```

The counter starts at `0` for legacy records and becomes `1` on the first mutation. It wraps at `u64::MAX` (a wrap collision would require 2^64 writes to the same inode). The generation is persisted in the on-disk inode record (format v5, byte offset 183–191) and is covered by the inode's CRC32C checksum.

### Generation Check Primitive

```rust
// src/disk.rs:8204-8215
pub(crate) fn check_expected_generation(
    inode_id: u64,
    expected: Option<u64>,
    inode: &Inode,
) -> Result<(), DiskManagerError> {
    if let Some(expected) = expected
        && expected != inode.generation
    {
        return Err(DiskManagerError::GenerationConflict {
            inode_id,
            expected,
            found: inode.generation,
        });
    }
    Ok(())
}
```

### Two-Phase CAS Validation

Conditional write entry points (e.g., `write_if_unchanged`, `set_xattr_if_unchanged`) perform the generation check **twice**:

1. **Stage 1 (fast fail)**: Under a shared read lock, the current inode is read and its generation compared to `expected`. If mismatched, the operation returns `GenerationConflict` immediately without acquiring exclusive locks.
2. **Stage 3 (commit-point recheck)**: After acquiring the exclusive write lock (and any parent directory locks), the inode is re-read and the generation is verified again. A concurrent writer cannot slip between the two checks because the exclusive lock serializes all mutations.

This double-check pattern ensures linearizability: the CAS operation appears to take effect at a single instant between the two verifications.

### Public CAS Entry Points

| Operation | Method | Returns |
|-----------|--------|---------|
| Conditional data write | `DiskManager::write_if_unchanged` / `write_if_unchanged_with_filters` | New generation (`u64`) on success |
| Conditional xattr set/remove | `DiskManager::set_xattr_if_unchanged` / `remove_xattr_if_unchanged` | New generation (`u64`) on success |
| Shared writer CAS commit | `SharedFileWriter::commit_if_generation` | New generation (`u64`) on success |

All return `DiskManagerError::GenerationConflict { inode_id, expected, found }` on mismatch, enabling callers to retry with the fresh generation value.

## Write Lease Protocol (InodeWriteLease)

On shared volumes (NFS, Lustre, multi-process local access), exclusive write access to an inode is mediated by a **per-inode write lease** (`InodeWriteLease`) that combines an in-process sharded mutex with a kernel byte-range lock (`F_WRLCK` / `F_OFD_SETLK`). The lease is acquired before any metadata or data mutation and held until the transaction commits and the WAL is flushed.

### Lease Acquisition

```rust
// src/shared_lock.rs:624-680
pub(crate) fn acquire_inode_write(
    self: &Arc<Self>,
    inode_id: u64,
    range: ByteRange,
    behavior: OpenWriteBehavior,
    timeout: Duration,
) -> Result<InodeWriteLease, DiskManagerError>
```

The lease covers a 256-byte **inode slot** (Level 1 lock). Acquisition steps:
1. Attempt in-process state machine transition (`WriteBeginStep::AcquireKernel` or `Busy`).
2. If `Busy` and `OpenWriteBehavior::WaitTimeout`, park on a condition variable until the current writer releases or `lock_timeout` expires.
3. On `AcquireKernel`, issue a blocking `F_WRLCK` on the inode slot's byte range (offset `inode_id * 256` in the metadata region). The kernel lock ensures cross-process exclusion even on NFSv3/v4.
4. Return an `InodeWriteLease` RAII guard that holds the kernel lock and the in-process `has_writer` flag.

### Lease Release

```rust
// src/shared_lock.rs:683-695
fn release_inode_write(&self, file: &File, inode_id: u64, range: ByteRange) {
    unlock_range_raw(file, range);  // Kernel unlock FIRST
    let shard = &self.leases[hash_u64_shard(inode_id)];
    let mut map = crate::lock_unpoisoned(&shard.map);
    if let Some(entry) = map.get_mut(&inode_id) {
        entry.state.finish_write_release();  // Clear has_writer
        if entry.state.is_idle() { map.remove(&inode_id); }
    }
    shard.cv.notify_all();  // Wake same-process waiters
}
```

**Ordering invariant**: The kernel byte-range lock is released **before** the in-process `has_writer` flag is cleared. This prevents a race where a new writer in the same process could acquire the in-process mutex, see `has_writer == false`, skip the kernel lock, and proceed while the previous writer's kernel lock is still held.

### Coherence Modes

| Mode | Behavior |
|------|----------|
| `LocalFast` | No mandatory `fdatasync` on lease release; relies on local page cache coherence. |
| `NetworkStrict` | On write lease release, dirty data is flushed to the server via `sync_data()` so remote nodes observe committed bytes. On Linux, also issues `posix_fadvise(POSIX_FADV_DONTNEED)` when an inode's generation advances to mitigate NFSv3 1-second `mtime` aliasing. |

The coherence mode is configured per-volume via `SharedDiskOptions::coherence` (default `Auto` detects NFS/Lustre via `fstatfs`).

## Directory Entry Atomic Swap

The rename operation achieves **atomic directory entry replacement** by staging all directory block post-images in memory, building a single WAL transaction, and committing it under the exclusive write lease. The swap is never visible partially — readers either see the old entry or the new entry, never an intermediate state.

### Staging Mechanism

1. **Load affected directory blocks** into a `BTreeMap<u64, Vec<u8>>` (`modified_blocks`), keyed by physical block ID. If source and destination entries reside in the same block, mutations compose onto the same buffer.
2. **Remove old entry** from its source block using `remove_entry_in_block_bytes`.
3. **Remove existing destination entry** (if overwriting) from its block.
4. **Serialize new entry** (with recomputed SIV ciphertext for cross-directory moves) into `entry_bytes`.
5. **Find or allocate destination slot**: scan existing blocks of the destination parent for free space (accounting for staged removals); if none, allocate a new directory block and append it to the parent inode.
6. **Insert new entry** into the chosen block at the computed offset.
7. **Seal blocks** with CRC32C (if `metadata_crc` enabled) and bump parent inode `generation` and `modified_at`.

### Single-Transaction Commit

All staged mutations are encoded into a canonical-order `MetadataOp` sequence and committed via `commit_and_sync_journal_tx` (see [Single-Transaction WAL Atomicity](#single-transaction-wal-atomicity)). Because the WAL frame is written and flushed **atomically** (with a trailing `TX_COMMIT_MARKER`), the on-disk state transitions from "old entry present" to "new entry present" in a single durable step.

### Cache Invalidation (Post-Commit)

After the WAL transaction commits and is applied in-place, the in-memory `DirCache` is updated **inside the write lock** to maintain coherence:

- **Source parent**: `stored` entry for old name removed; `may_have_holes = true`; `tail_offset` cleared if the modified block was the tail.
- **Destination parent** (if different): new `stored` entry inserted with new ciphertext name, hash, and target block; `may_have_holes = true` if overwriting; `tail_offset` cleared if new block allocated or victim block was tail.
- **Encrypted filesystems**: `plain` map (plaintext → `(inode_id, hash)`) updated in parallel for both parents.
- **Overwritten victim inode**: removed from `inode_cache`, `dir_cache`, payload caches invalidated; `bump_inode_gen(dst_inode_id)` advances the generation slot to prevent stale CAS retries.

```rust
// src/disk.rs:11163-11240 (abridged)
if same_parent {
    // Update single parent's cache in place
    ...
} else {
    // Update both parents' caches
    ...
    if let Some((dst_inode_id, _, _, _)) = dst_info {
        guard.inode_cache.remove(dst_inode_id);
        guard.dir_cache.remove(dst_inode_id);
        guard.invalidate_payload_caches(dst_inode_id);
        guard.bump_inode_gen(dst_inode_id);
    }
}
```

## Single-Transaction WAL Atomicity

On journaled images (`SuperBlock::has_journal_layout()`), the entire rename executes as **one WAL transaction** appended to the journal ring, flushed to stable storage, then applied in place. The transaction is built in `rename_internal` (lines 11000–11150) and committed via `commit_and_sync_journal_tx`.

### MetadataOp Journal Framing

The WAL uses a **canonical phase order** for `MetadataOp` variants, enforced by `coalesce_ops` and validated by `is_already_coalesced`:

| Phase | Variant | Purpose |
|-------|---------|---------|
| 1 | `SetInodeBitmap` | Inode allocation bits (allocate new, free victim) |
| 2 | `SetDataBitmap` / `SetDataBitmapRange` | Data block allocation bits (coalesced into ranges) |
| 3 | `WriteBlockSlice` | Directory block post-images (deduped, minimal diffs) |
| 4 | `WriteInode` | Inode record post-images (deduped) |

This ordering guarantees that bitmap frees precede block reuse within the same transaction, and that inode post-images reflect the final state after all block mutations.

**Frame structure:** Each transaction is encoded as a CRC32C-protected frame with a trailing commit marker:

```
Legacy frame (TX_MAGIC = "WALT"): 20-byte header + payload + 4-byte commit marker
  magic(4) | tx_seq(8) | payload_len(4) | crc32c(4) | payload... | TX_COMMIT_MARKER(4)

Epoch-fenced frame (TX_MAGIC_V2 = "WAL2"): 28-byte header + payload + 4-byte commit marker
  magic(4) | tx_seq(8) | master_epoch(8) | payload_len(4) | crc32c(4) | payload... | TX_COMMIT_MARKER(4)
```

The CRC32C covers `tx_seq || master_epoch(if v2) || payload_len || payload` — exactly the bytes a torn write can corrupt. The magic and checksum field itself are excluded so the checksum can be stored inline. The trailing `TX_COMMIT_MARKER` (`0xDEAD_BEEF`) is written only after the payload is fully written, providing an additional torn-write detection signal.

```rust
// src/journal.rs:1157-1190 (encode_frame_with_epoch)
pub fn encode_frame_with_epoch(tx_seq: u64, master_epoch: u64, ops: &[MetadataOp]) -> Vec<u8> {
    let target_ops = if is_already_coalesced(ops) { ops } else { coalesce_ops(ops.to_vec()) };
    let hdr_len = if master_epoch > 0 { TX_HEADER_V2_LEN } else { TX_HEADER_LEN };
    // ... write header, payload, CRC, commit marker
}

// src/journal.rs:1060-1140 (is_already_coalesced validates canonical phase order)
pub(crate) fn is_already_coalesced(ops: &[MetadataOp]) -> bool {
    let mut phase = 0u8;
    for op in ops {
        let op_phase = match op {
            MetadataOp::SetInodeBitmap { .. } => 1,
            MetadataOp::SetDataBitmap { .. } | MetadataOp::SetDataBitmapRange { .. } => 2,
            MetadataOp::WriteBlockSlice { .. } => 3,
            MetadataOp::WriteInode { .. } => 4,
        };
        if op_phase < phase { return false; }
        phase = op_phase;
    }
    true
}
```

**Epoch fencing:** The v2 frame includes a `master_epoch` tag. On recovery, `should_replay_frame_epoch` discards stale frames whose epoch is less than the minimum durable epoch (`0 < frame_epoch < min_epoch`), while legacy frames (`master_epoch == 0`) always replay. This prevents "zombie" transactions from a previous incarnation of the image from being replayed after a resize or reformat.

```rust
// src/journal.rs:1123-1131
pub const fn should_replay_frame_epoch(frame_epoch: u64, min_epoch: u64) -> bool {
    frame_epoch == 0 || frame_epoch >= min_epoch
}
```

### MetadataOp Variants in Rename Transaction

The rename transaction builds `journal_ops` in canonical order:

```rust
// src/disk.rs:11050-11130 (abridged)
// 1. SetInodeBitmap — marks victim inode free (if overwriting existing destination)
if let Some((dst_inode_id, _, ref dst_blocks, _)) = dst_info {
    journal_ops.push(MetadataOp::SetInodeBitmap { inode_id: dst_inode_id, allocated: false });
    // 2. SetDataBitmapRange — marks victim data blocks free (coalesced into ranges)
    for &blk in dst_blocks {
        push_data_bitmap_op(&mut journal_ops, blk, 1, false);
    }
}
// 3. WriteBlockSlice — post-image of all modified directory blocks
for (&blk_id, blk_data) in &modified_blocks {
    if allocated_new_block && blk_id == inserted_phys_blk { ... }
    else if let Ok(Some(diff_op)) = guard.backing.with_block(blk_id, |old| {
        minimal_diff_block_slice_op(blk_id, old, blk_data) }) { ... }
    else { journal_ops.push(MetadataOp::WriteBlockSlice { block_id: blk_id, offset: 0, data: blk_data.clone() }); }
}
// 4. WriteInode — full 256-byte post-image for both parent directories
let old_parent_img = Self::build_inode_post_image(guard, old_parent_inode_id, &old_parent)?;
journal_ops.push(MetadataOp::WriteInode { inode_id: old_parent_inode_id, inode_bytes: Box::new(old_parent_img) });
if let Some(ref np) = new_parent_opt {
    let new_parent_img = Self::build_inode_post_image(guard, new_parent_inode_id, np)?;
    journal_ops.push(MetadataOp::WriteInode { inode_id: new_parent_inode_id, inode_bytes: Box::new(new_parent_img) });
}
```

### Durability Modes

| Mode | Commit Behavior |
|------|-----------------|
| `Strict` | WAL frame + payload flushed together before `head` advances; single `fsync` barrier. |
| `RangeAsync` | WAL frame synced; payload ranges (`inode_bitmap`, `data_bitmap`, inode records, modified directory blocks) queued for async `msync`. |
| `LegacyWholeMmapAsync` | Whole mmap region flushed asynchronously after WAL commit. |

The `JournalTxSync` struct controls which bitmaps and inode IDs participate in the post-commit sync.

### Crash Recovery Guarantees

Because every `MetadataOp` is an **absolute post-image** write (never a relative delta), the journal replay (redo) is **idempotent**:

- **Crash before WAL flush** → filesystem unchanged (transaction never durable).
- **Crash during in-place apply** → on next mount, `JournalRing::recover` replays the durable transaction from WAL, producing identical state.
- **Partial in-place apply** → replay overwrites with correct post-images; no `fsck` scan required.

Recovery path: `DiskManager::open_with_options` → `recover_journal` → `JournalRing::recover_with_min_epoch` → `apply(op)` for each `MetadataOp` in order.

## Rename Outcome

`RenameOutcome` (`src/disk.rs:241`) is returned to callers:

```rust
pub struct RenameOutcome {
    pub moved_inode_id: u64,
    pub moved_file_type: FileType,
    pub overwritten: Option<(u64, FileType)>, // (victim_inode_id, victim_type) if replaced
}
```

The `overwritten` field enables callers (e.g., FUSE layer) to report the replaced inode or trigger cache invalidation in higher layers.

## Comparison with Other Atomic Operations

| Operation | WAL Transaction | Key MetadataOps |
|-----------|-----------------|-----------------|
| `create_file` / `mkdir` | Single transaction | `SetInodeBitmap` (new), `WriteBlockSlice` (dir), `WriteInode` (new inode + parent) |
| `delete_file` / `rmdir` | Single transaction | `SetInodeBitmap` (victim), `SetDataBitmapRange` (victim blocks), `WriteBlockSlice` (dir), `WriteInode` (parent) |
| `rename` (this page) | Single transaction | As above, plus two `WriteInode` for both parents |
| `create_file_with_data` (Strict) | Single transaction | All of create + `WriteBlockSlice` for payload blocks (≤ 8 KiB inlined) |

All metadata mutations on journaled images **must** go through the WAL; an unjournaled path modifying the same metadata would leave a stale transaction that could roll back the newer change on recovery.

## Mermaid: Rename Transaction Flow

```mermaid
flowchart TD
    A[rename_detailed acquires write lock] --> B[rename_internal validation]
    B --> C{Same parent?}
    C -->|Yes| D[Load source dir block]
    C -->|No| E[Load source & dest dir blocks]
    D --> F[Stage dir block post-images in BTreeMap]
    E --> F
    F --> G[Build journal_ops in canonical order]
    G --> H1[SetInodeBitmap victim inode]
    H1 --> H2[SetDataBitmapRange victim blocks]
    H2 --> H3[WriteBlockSlice modified dir blocks]
    H3 --> H4[WriteInode old_parent]
    H4 --> H5[WriteInode new_parent if cross-dir]
    H5 --> I[commit_and_sync_journal_tx]
    I --> J{WAL flush OK?}
    J -->|Yes| K[apply_journal_ops in place]
    K --> L[Update in-memory caches]
    L --> M[Return RenameOutcome]
    J -->|No| N[Abort, no on-disk change]
    N --> O[Return error]
```
