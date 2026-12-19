---
type: architecture
title: Rename & Atomic Operations
description: Documents the atomic POSIX rename implementation with WAL transactions, SIV re-encryption for cross-directory moves on encrypted filesystems, FUSE_RENAME/RENAME2 opcode handling, and the MetadataOp journal framing for create/delete/mkdir/rename.
tags: [rename, wal, encryption, fuse, journaling, atomic-operations]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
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

## Single-Transaction WAL Atomicity

On journaled images (`SuperBlock::has_journal_layout()`), the entire rename executes as **one WAL transaction** appended to the journal ring, flushed to stable storage, then applied in place. The transaction is built in `rename_internal` (lines 11000–11150) and committed via `commit_and_sync_journal_tx`.

### MetadataOp Variants in Rename Transaction

The transaction contains these `MetadataOp` variants in **canonical phase order**:

1. **`SetInodeBitmap`** — marks victim inode free (if overwriting existing destination).
2. **`SetDataBitmapRange`** — marks victim data blocks free (coalesced into ranges).
3. **`WriteBlockSlice`** — post-image of **all modified directory blocks**:
   - Source directory block (entry removed).
   - Destination directory block (victim entry removed, if overwriting).
   - Destination directory block (new entry inserted; may be a freshly allocated block).
   - Uses `minimal_diff_block_slice_op` to emit only changed byte ranges.
4. **`WriteInode`** — full 256-byte post-image for **both parent directories** (updated `modified_at`, generation, size if grown).

```rust
// src/disk.rs:11050-11130 (abridged)
if let Some((dst_inode_id, _, ref dst_blocks, _)) = dst_info {
    journal_ops.push(MetadataOp::SetInodeBitmap { inode_id: dst_inode_id, allocated: false });
    for &blk in dst_blocks {
        push_data_bitmap_op(&mut journal_ops, blk, 1, false);
    }
}
for (&blk_id, blk_data) in &modified_blocks {
    // WriteBlockSlice for each modified directory block
    ...
}
journal_ops.push(MetadataOp::WriteInode { inode_id: old_parent_inode_id, ... });
if !same_parent {
    journal_ops.push(MetadataOp::WriteInode { inode_id: new_parent_inode_id, ... });
}
Self::commit_and_sync_journal_tx(guard, journal_ops, JournalTxSync { ... }, |guard| { ... })?;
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

## Directory Cache Invalidation

The in-memory `DirCache` (sharded by parent inode ID) is updated **inside the write lock** after the transaction commits, ensuring cache coherence with the on-disk state.

### Cache Operations

- **Source parent**: `stored` entry for old name removed; `may_have_holes = true`; `tail_offset` cleared if the modified block was the tail.
- **Destination parent** (if different): new `stored` entry inserted with new ciphertext name, hash, and target block; `may_have_holes = true` if overwriting; `tail_offset` cleared if new block allocated or victim block was tail.
- **Encrypted filesystems**: `plain` map (plaintext → `(inode_id, hash)`) updated in parallel for both parents.
- **Overwritten victim**: `inode_cache.remove(dst_inode_id)`, `dir_cache.remove(dst_inode_id)`, `invalidate_payload_caches(dst_inode_id)`, `bump_inode_gen(dst_inode_id)`.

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
    
    style A fill:#e1f5fe
    style I fill:#fff3e0
    style K fill:#e8f5e9
    style M fill:#e8f5e9
    style N fill:#fce4ec
    style O fill:#fce4ec
```

## Mermaid: Cross-Directory Encrypted Rename

```mermaid
sequenceDiagram
    participant App
    participant DM as DiskManager
    participant WAL as Journal Ring
    participant Cache as DirCache
    participant Disk as Image Backing

    App->>DM: rename(d1, "old", d2, "new")
    DM->>DM: write lock
    DM->>DM: stored_filename(d1, "old") → "_e_abc"
    DM->>DM: stored_filename(d2, "new") → "_e_xyz" (different parent_inode)
    DM->>DM: Build dir block post-images
    DM->>WAL: Append MetadataOps (SetInodeBitmap, SetDataBitmapRange, WriteBlockSlice×N, WriteInode×2)
    DM->>WAL: fsync journal region
    DM->>Disk: Apply ops in place (dir blocks, inodes, bitmaps)
    DM->>Cache: Invalidate d1 old entry, insert d2 "_e_xyz"
    DM->>Cache: Remove victim inode from caches
    DM-->>App: RenameOutcome { moved_inode_id, overwritten }
```

## Related Pages

<!-- openwiki: broken internal link [../journal.md] file "../journal.md" does not exist. Fix the href or restore the target, then delete this comment. -->
- [Journal Architecture](../journal.md) — WAL ring layout, frame encoding, recovery, checkpointing.
<!-- openwiki: broken internal link [../inode_and_directory.md] file "../inode_and_directory.md" does not exist. Fix the href or restore the target, then delete this comment. -->
- [Inode & Directory Structure](../inode_and_directory.md) — Inode format, directory block layout, `DirCache` internals.
<!-- openwiki: broken internal link [../disk_manager_and_persistence.md] file "../disk_manager_and_persistence.md" does not exist. Fix the href or restore the target, then delete this comment. -->
- [Disk Manager & Persistence](../disk_manager_and_persistence.md) — Durability modes, `commit_and_sync_journal_tx`, `AllocSim`.
- [Basic Operations Workflow](../workflows/basic_operations.md) — End-to-end create/delete/rename flows with FUSE integration.
