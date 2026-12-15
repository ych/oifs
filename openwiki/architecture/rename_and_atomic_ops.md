---
type: architecture
title: Rename & Atomic Operations
description: Documents the atomic POSIX rename implementation with WAL transactions, SIV re-encryption for cross-directory moves on encrypted filesystems, FUSE_RENAME/RENAME2 opcode handling, and the MetadataOp journal framing for create/delete/mkdir/rename.
tags: [rename, wal, encryption, fuse, journaling, atomic-operations]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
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
```

The FUSE engine's `rename` method (`src/fuse.rs:3056-3090`) translates FUSE nodeids to internal inode IDs, handles the `FUSE_RENAME_NOREPLACE` flag, rejects invalid flags, normalizes names, and calls `DiskManager::rename_detailed`. It also updates the parent-tracking and handle caches for overwritten destinations and moved directories.

## DiskManager Rename Implementation

### Entry Points

The public API consists of three methods on `DiskManager`:

- `rename(old_parent, old_name, new_parent, new_name)` — standard POSIX rename with overwrite semantics
- `rename_detailed(...)` — returns `RenameOutcome` with moved inode ID, file type, and any overwritten destination
- `rename_noreplace(...)` — atomic rename only if destination doesn't exist (`RENAME_NOREPLACE`)

All three delegate to `rename_detailed_inner` which performs validation, capacity reservation, and retries once on `NoSpace` with auto-grow.

### Internal Rename Algorithm (`rename_internal`)

The core implementation in `DiskManager::rename_internal` (`src/disk.rs:10196-10550`) operates under a single exclusive write lock (`guard: &mut DiskManagerInner`) and follows this sequence:

1. **Read and validate both parent inodes** — confirm both are directories.
2. **Resolve stored filenames** — on encrypted images, `stored_filename` calls `encrypt_filename_for_scheme` which produces the deterministic SIV-encrypted name for the given parent inode (see [SIV Re-encryption](#siv-re-encryption-for-cross-directory-moves)).
3. **Locate source entry** — finds `(src_inode_id, src_phys_blk)` in the old parent's directory blocks.
4. **POSIX no-op check** — renaming onto itself succeeds (unless `NOREPLACE`).
5. **Cycle prevention** — rejects moving a directory into itself or any descendant via BFS (`is_ancestor_dir`).
6. **Destination existence check** — looks up `new_stored` in new parent; validates overwrite semantics:
   - File→file allowed (atomic replacement)
   - Dir→empty dir allowed
   - Mismatched types fail with `EISDIR`/`ENOTDIR`
   - Non-empty directory overwrite fails with `ENOTEMPTY`
7. **Stage directory block post-images in memory** — uses a `BTreeMap<u64, Vec<u8>>` to compose mutations:
   - Remove source entry from `src_phys_blk`
   - Remove destination entry from `dst_phys_blk` (if overwriting)
   - Serialize new `DirectoryEntry` pointing to `src_inode_id` with `new_stored` name
   - Find or allocate a slot in new parent's directory blocks (reusing freed space from staged removals)
8. **Update parent inode `modified_at` timestamps**
9. **Build WAL transaction** (journaled images only) — constructs `Vec<MetadataOp>` in canonical phase order:
   - `SetInodeBitmap { inode_id: dst_inode_id, allocated: false }` for overwritten destination
   - `SetDataBitmapRange` for each block of the overwritten destination
   - `WriteBlockSlice` for each modified directory block (minimal diffs against old bytes)
   - `WriteInode` for old parent; `WriteInode` for new parent (if different)
10. **Commit transaction** — calls `commit_and_sync_journal_tx` which:
    - Coalesces ops (`coalesce_ops`)
    - Appends CRC32C-protected frame to WAL ring, syncs
    - Applies ops in-place
    - Runs `on_applied` closure to update in-memory caches
    - Syncs mutation ranges per durability mode
11. **Non-journaled fallback** — directly writes modified blocks and inodes, then syncs ranges.

### Atomicity Guarantees

- **Single write lock** — the entire rename executes under `self.inner.write().unwrap()`.
- **Single WAL transaction** — on journaled images, all metadata mutations (source unlink, optional target overwrite + block/inode release, destination link, both parent inode updates) commit in one atomic CRC32C WAL transaction.
- **Crash safety** — a crash before WAL commit leaves filesystem untouched; a crash during apply leaves WAL ahead of image, and mount-time recovery finishes the job. All `MetadataOp` variants are absolute post-images, making redo idempotent.

## SIV Re-encryption for Cross-Directory Moves

On encrypted filesystems, directory entries store filenames as deterministic SIV ciphertexts bound to their parent inode ID. When a file or directory moves across directories, its filename **must be re-encrypted** for the new parent.

### Encryption Mechanism

Two SIV schemes are supported per `encryption_version`:

| Version | Scheme | Nonce Derivation | AAD Binding |
|---------|--------|------------------|-------------|
| v1/v2 | `XChaCha20-Poly1305` | BLAKE2b-512(`OIFS_SIV_FILENAME_V2_XCHACHA20` \| `filename_siv_key` \| `parent_inode` \| `plaintext`) | `parent_inode` (8-byte LE) |
| v3 | RFC 8452 `AES-256-GCM-SIV` | `"OFN3" \| parent_inode` (12 bytes) | `_e_` \| `ciphertext` \| `tag` |

The `stored_filename` helper (`src/disk.rs:3874-3883`) invokes `encrypt_filename_for_scheme` with the **target parent's inode ID** and the current `encryption_version`. This means:

- During rename, `old_stored = encrypt(..., old_parent_inode_id, old_name)` for source lookup
- `new_stored = encrypt(..., new_parent_inode_id, new_name)` for destination insertion
- The source entry (encrypted under old parent) is removed; a new entry (encrypted under new parent) is inserted
- **No payload re-encryption** — file/chunk payload AEAD is bound to `inode_id`, which doesn't change during rename. Only the directory entry's filename ciphertext is recomputed.

### Cache Coherency

After commit, `rename_internal` refreshes `dir_cache` for both parents:
- Old parent: removes `old_stored`; clears `plain` entry for `old_name`
- New parent: inserts `new_stored`; inserts `plain` entry mapping `new_name → (src_inode_id, hash)`

If the destination was overwritten, its inode cache, dir cache, and payload caches are invalidated and its inode generation is bumped.

## MetadataOp Journal Framing

All metadata mutations (create, delete, mkdir, rename, truncate, etc.) on journaled images are staged as a `Vec<MetadataOp>` and committed via `commit_and_sync_journal_tx`.

### MetadataOp Variants

Defined in `src/journal.rs:200-260`:

| Variant | Purpose |
|---------|---------|
| `SetInodeBitmap { inode_id, allocated }` | Set/clear inode allocation bit |
| `SetDataBitmap { block_id, allocated }` | Set/clear single data block bit |
| `SetDataBitmapRange { start_block, count, allocated }` | Set/clear contiguous run of data block bits |
| `WriteInode { inode_id, inode_bytes }` | Overwrite full 256-byte inode record |
| `WriteBlockSlice { block_id, offset, data }` | Overwrite byte range inside a data block (directory entry updates) |

### Canonical Phase Ordering

`commit_and_sync_journal_tx` coalesces operations (`coalesce_ops` in `src/journal.rs:850-950`) into a canonical order that ensures deterministic replay:

1. All `SetInodeBitmap` ops
2. All `SetDataBitmap`/`SetDataBitmapRange` ops (deallocations first, then allocations, merged into maximal runs)
3. All `WriteBlockSlice` ops (merged per block, contiguous slices combined)
4. All `WriteInode` ops (deduplicated by inode_id, last write wins)

The `is_already_coalesced` fast path (`src/journal.rs:1000-1040`) avoids re-coalescing when ops are already in canonical form.

### Transaction Frame Format

Each committed transaction becomes a frame in the circular WAL ring (`src/journal.rs:1060-1140`):

```
Legacy (TX_MAGIC = "WALT"):  [magic:4][tx_seq:8][payload_len:4][crc32c:4][payload...][commit:4]
V2 (TX_MAGIC_V2 = "WAL2"):   [magic:4][tx_seq:8][master_epoch:8][payload_len:4][crc32c:4][payload...][commit:4]
```

- CRC32C (Castagnoli) covers `tx_seq || payload_len || payload` (or `tx_seq || master_epoch || payload_len || payload` for V2)
- `TX_COMMIT_MARKER` (0xDEAD_BEEF) written **after** payload is fully written; recovery ignores frames without valid commit marker
- `master_epoch` fencing allows ignoring transactions from stale master epochs during recovery

### Recovery

On mount, `JournalRing::recover` scans the ring from `tail`, decodes and validates each frame (CRC + commit marker), and replays ops in-order via `apply_journal_ops`. Because every op is an absolute post-image, replay is idempotent and safe even if a crash occurred mid-apply.

## Related Operations: Create, Delete, Mkdir

The same WAL transaction pattern applies to other metadata mutations:

- **Create file/mkdir** (`create_or_open_regular_file`, `mkdir`): allocates inode + data blocks via `AllocSim`, emits `SetInodeBitmap` (alloc), `SetDataBitmapRange` (alloc), `WriteBlockSlice` (directory entry insert), `WriteInode` (parent mtime)
- **Delete/unlink/rmdir** (`delete_file_journaled`): emits `SetInodeBitmap` (free), `SetDataBitmapRange` (free blocks), `WriteBlockSlice` (directory entry remove), `WriteInode` (parent mtime)
- **Truncate**: emits `SetDataBitmapRange` (free truncated blocks), `WriteInode` (size update)

All follow the **compute → commit → apply** three-phase pattern documented in the delete implementation comments (`src/disk.rs:9290-9310`).
