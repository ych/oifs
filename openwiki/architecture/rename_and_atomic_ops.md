---
type: architecture
title: Rename & Atomic Operations
description: Documents the atomic POSIX rename implementation with WAL transactions, SIV re-encryption for cross-directory moves on encrypted filesystems, FUSE_RENAME/RENAME2 opcode handling, and the MetadataOp journal framing for create/delete/mkdir/rename.
tags: [rename, wal, encryption, fuse, journaling, atomic-operations]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
---

# Rename & Atomic Operations

This page documents the atomic POSIX rename implementation in OIFS, covering the FUSE opcode handling, the WAL transaction structure using `MetadataOp` variants, SIV filename re-encryption when moving across directories on encrypted filesystems, and the single-transaction atomicity guarantees for rename, create, delete, and mkdir operations.

## FUSE Opcode Handling

### FUSE_RENAME (Legacy)

The legacy `FUSE_RENAME` opcode (value `23` on Linux) carries only `newdir: u64` followed by two NUL-terminated names. The macOS FUSE implementation may extend this to 16 bytes with an optional flags field.

```rust
// src/fuse.rs:3734-3762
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
// src/fuse.rs:3763-3790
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
// src/fuse.rs:2674-2690
fn map_rename_flags(platform: FuseAbiPlatform, raw_flags: u32) -> Result<u32, i32> {
    // Returns FUSE_RENAME_NOREPLACE (1) when raw_flags == 1, else 0.
    // Rejects any other bits with EINVAL.
}
```

The FUSE dispatcher layer (`OifsFuseState::rename`) validates that only `0` or `FUSE_RENAME_NOREPLACE` are accepted; all other flag combinations return `EINVAL`.

## Core Rename Implementation

### Public API

Three entry points in `DiskManager` (`src/disk.rs`):

- `rename(old_parent, old_name, new_parent, new_name)` – POSIX overwrite semantics.
- `rename_detailed(...)` – Returns `RenameOutcome` with moved inode ID, file type, and any overwritten destination `(inode_id, file_type)`.
- `rename_noreplace(...)` – `RENAME_NOREPLACE` semantics; fails with `EEXIST` if destination exists.

All three acquire the exclusive write lock, validate filenames, ensure capacity (2 inodes, 0 blocks for rename), and delegate to `rename_internal`.

### Atomic Rename Internals (`rename_internal`)

The core algorithm (lines 9283–9850 in `disk.rs`) executes under a single `DiskManagerInner` write lock:

1. **Load & validate parents** – Both `old_parent_inode_id` and `new_parent_inode_id` must be directories.
2. **Resolve stored filenames** – `stored_filename()` returns the on-disk name: on encrypted filesystems this is the SIV-encrypted `_e_` ciphertext bound to the parent directory's inode ID; on unencrypted filesystems it is the plaintext name.
3. **Locate source entry** – SipHash lookup in `old_parent`'s directory blocks yields `(src_inode_id, src_phys_blk)`.
4. **POSIX no-op check** – Renaming an entry onto itself within the same directory succeeds unless `no_replace` is set.
5. **Directory cycle prevention** – If source is a directory, a BFS walk (`is_ancestor_dir`) rejects moves into self or any descendant.
6. **Destination handling** – If destination exists:
   - `no_replace` → `EEXIST`
   - Same inode → no-op success
   - Type mismatch (file vs directory) → `EISDIR` / `ENOTDIR`
   - Non-empty target directory → `ENOTEMPTY`
   - Collect target's blocks for later freeing.
7. **Stage directory block post-images in memory** – A `BTreeMap<u64, Vec<u8>>` accumulates modified directory blocks:
   - Remove old entry from `src_phys_blk`
   - If overwriting, remove target entry from its block
   - Serialize new `DirectoryEntry { inode: src_inode_id, hash: new_hash, name: new_stored }`
   - Find free slot in `new_parent`'s existing blocks (accounting for staged removals); if none, allocate a new directory block via `AllocSim`.
8. **Build journal transaction** (`journal_ops: Vec<MetadataOp>`):
   - If overwriting: `SetInodeBitmap { dst_inode_id, allocated: false }` + `SetDataBitmapRange` for all target blocks.
   - `WriteBlockSlice` for each modified directory block (minimal diff via `minimal_diff_block_slice_op`; fresh blocks use `minimal_fresh_block_slice_op`).
   - `WriteInode` post-images for `old_parent` and `new_parent` (updated `modified_at`, `size` if grown).
9. **Commit & sync** – `commit_and_sync_journal_tx` with `JournalTxSync` describing which bitmaps/inodes/payloads to flush.
10. **Cache refresh** – Update `dir_cache` shards for both parents (remove old stored name, insert new stored name; on encrypted FS also update plain map). Invalidate overwritten destination's caches and bump its `inode_gen`.

### SIV Filename Re-encryption on Encrypted Filesystems

When a file/directory moves across directories on an encrypted filesystem, its directory entry's filename must be re-encrypted because the SIV construction binds the ciphertext to the parent directory's inode ID (used as associated data). This happens in `stored_filename`:

```rust
// src/disk.rs:3325-3345
fn stored_filename<'a>(
    guard: &DiskManagerInner,
    parent_inode_id: u64,
    name: &'a str,
) -> Result<std::borrow::Cow<'a, str>, DiskManagerError> {
    if let Some(key) = &guard.encryption_key {
        let enc = crate::encryption::encrypt_filename_for_scheme(
            key,
            parent_inode_id,
            name,
            guard.superblock.encryption_version,
        )?;
        Ok(std::borrow::Cow::Owned(enc))
    } else {
        Ok(std::borrow::Cow::Borrowed(name))
    }
}
```

During rename, `old_stored = stored_filename(old_parent, old_name)` and `new_stored = stored_filename(new_parent, new_name)` are computed. The new directory entry is written with `new_stored`; the old entry (with `old_stored`) is removed. Payload AEAD is **not** re-encrypted because it is bound to the file's own `inode_id`, which does not change.

### MetadataOp Journal Framing

The rename transaction is expressed as a sequence of `MetadataOp` variants (defined in `src/journal.rs`), all **absolute post-images** (idempotent redo):

| Variant | Purpose in Rename |
|---------|-------------------|
| `SetInodeBitmap { inode_id, allocated: false }` | Free overwritten target inode |
| `SetDataBitmapRange { start_block, count, allocated: false }` | Free overwritten target's data blocks |
| `WriteBlockSlice { block_id, offset, data }` | Update directory blocks (remove old, remove target, insert new) |
| `WriteInode { inode_id, inode_bytes }` | Persist updated parent inodes (`modified_at`, `size`) |

Operations are **coalesced** before commit (`coalesce_ops`): adjacent `SetDataBitmap` merges into `SetDataBitmapRange`; contiguous/overlapping `WriteBlockSlice` on the same block merge; duplicate `WriteInode` for the same inode deduplicates to the last. The coalesced list is encoded into a WAL frame with CRC32C (Castagnoli) over `tx_seq || payload_len || payload` and a trailing `0xDEAD_BEEF` commit marker.

### Two-Phase Commit & Durability

`commit_and_sync_journal_tx` (src/disk.rs:3638) implements the commit point:

1. **Strict durability** (`DurabilityMode::Strict`):
   - Stage frame into journal ring (without advancing Block 0 `head`)
   - **Barrier #1**: `msync` the frame payload + any wrap-around zero-padding to stable storage
   - Update Block 0 journal header `head` with new `JournalState`
   - **Barrier #2**: `msync` Block 0 header
2. **Non-Strict** (`Lazy`, `RangeAsync`, `LegacyWholeMmapAsync`): Single append without intermediate barriers; durability relies on OS writeback or explicit `flush()`.

After the WAL frame is durable, `apply_journal_ops` writes the post-images in-place. The `on_applied` callback updates allocation hints (`free_block_hint`, `free_inode_hint`) from the `AllocSim` used during staging. Finally, `maybe_checkpoint` advances the journal `tail` to `head` if the ring is not wrapped, discarding replayed transactions.

## Cross-Device Rename Fallback

OIFS operates on a **single image file**; there is no in-kernel cross-device rename. The FUSE daemon never receives a request spanning two different OIFS mounts. If a userspace caller attempts `renameat2(..., RENAME_EXCHANGE)` across mount points, the VFS layer returns `EXDEV` and the caller must fall back to copy+unlink. The FUSE opcode handler does not implement `RENAME_EXCHANGE` or `RENAME_WHITEOUT` flags—only `RENAME_NOREPLACE` is accepted.

## Interaction with Directory SipHash Indexing

The `DirCache` (sharded `DirIndex`) maintains two maps per directory:

- `plain: HashMap<String, (inode_id, hash)>` – plaintext name → inode (encrypted FS only)
- `stored: HashMap<String, (inode_id, phys_blk, hash)>` – on-disk name (ciphertext or plaintext) → inode + block

On rename:

- **Old parent shard**: `plain.remove(old_name)`, `stored.remove(old_stored)`, `may_have_holes = true`, clear `tail_offset` if it pointed to the modified block.
- **New parent shard**: `plain.insert(new_name, (src_inode_id, hash))`, `stored.insert(new_stored, (src_inode_id, inserted_phys_blk, new_hash))`, update `tail_offset` if appending to tail block.
- Overwritten destination inode is removed from `inode_cache`, `dir_cache`, and payload caches; its `inode_gen` is bumped.

This ensures subsequent lookups hit the updated cache without rescanning directory blocks.

## Batch Rename (WriteBatch)

`WriteBatch::rename` (src/disk/batch.rs:132) queues a `BatchOp::Rename` alongside creates, deletes, and mkdirs. On `commit()`:

1. All operations are **pre-validated** (filenames, collisions, directory cycles, non-empty dirs, type mismatches) in `validate_batch_semantics` against a simulated directory state.
2. Prepared operations execute under a single write lock.
3. On journaled images, a **single WAL transaction** commits all operations atomically via `JournalBatchOverlay`.
4. On non-journaled images, `InPlaceBatchState` tracks dirty ranges for `RangeAsync`/`Strict` durability.

This provides atomic multi-operation batches (e.g., "rename A→B, create C, delete D" all succeed or none).

## Error Paths Summary

| Condition | Errno |
|-----------|-------|
| Read-only mount | `EROFS` |
| Invalid flags (not 0 or `NOREPLACE`) | `EINVAL` |
| Source not found | `ENOENT` |
| Source parent not a directory | `ENOTDIR` |
| Destination parent not a directory | `ENOTDIR` |
| Move directory into self/descendant | `EINVAL` |
| `NOREPLACE` and destination exists | `EEXIST` |
| Overwrite file with directory | `EISDIR` |
| Overwrite directory with file | `ENOTDIR` |
| Overwrite non-empty directory | `ENOTEMPTY` |
| Disk full (alloc failure) | `ENOSPC` |
| I/O error / corruption | `EIO` |

## Crash Recovery Guarantees

- **Journaled images**: On next mount, `JournalRing::recover` replays every valid frame from `tail` to `head` in order. Each `MetadataOp` is an absolute post-image write, so redo is idempotent and repeatable. A crash between WAL commit and in-place apply leaves the transaction in the ring; recovery reapplies it. A crash during WAL write leaves a torn frame (fails CRC32C or missing commit marker); recovery stops before it.
- **Non-journaled images**: No atomicity guarantee; a crash mid-rename can leave directory entries in inconsistent state (both old and new present, or neither). `fsck` detects and repairs such inconsistencies.

## Sequence Diagram: Rename on Encrypted Journaled Filesystem

```mermaid
sequenceDiagram
    participant FUSE as FUSE Dispatcher
    participant DM as DiskManager
    participant Inner as DiskManagerInner (write lock)
    participant Journal as JournalRing
    participant Backing as ImageBacking (mmap/file)

    FUSE->>DM: rename(old_p, old_n, new_p, new_n, flags)
    DM->>Inner: rename_internal()
    Inner->>Inner: Load parents, validate directories
    Inner->>Inner: stored_filename(old_p, old_n) → old_stored (SIV encrypt)
    Inner->>Inner: stored_filename(new_p, new_n) → new_stored (SIV encrypt)
    Inner->>Inner: Locate source entry (SipHash lookup)
    Inner->>Inner: Check cycles, destination conflicts
    Inner->>Inner: Stage directory block post-images in BTreeMap
    Inner->>Inner: Build MetadataOp[] (bitmaps, block slices, inodes)
    Inner->>Journal: commit_and_sync_journal_tx(ops, sync)
    alt Strict durability
        Journal->>Backing: Stage frame (no head advance)
        Journal->>Backing: msync frame + wrap_pad (Barrier #1)
        Journal->>Backing: Update Block 0 header (head, tx_seq)
        Journal->>Backing: msync Block 0 (Barrier #2)
    else Non-Strict
        Journal->>Backing: Append frame + header in one go
    end
    Inner->>Backing: apply_journal_ops() (in-place writes)
    Inner->>Inner: on_applied() → update free hints
    Inner->>Inner: Refresh dir_cache shards (both parents)
    Inner->>Inner: Invalidate overwritten inode caches
    DM-->>FUSE: Ok(())
```
