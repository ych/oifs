---
type: architecture
title: Filesystem Integrity Checking (fsck)
description: How the OIFS fsck structural consistency scanner performs set-theoretic verification between bitmap allocation states and directory reachability to detect orphan inodes, leaked blocks, missing blocks, cross-linked blocks, and corrupted inodes, plus read-only journal cleanliness verification. Covers chunk reference validation, deduplication detection, repair strategies, and verification flow.
tags: [fsck, integrity, consistency, bitmaps, verification, orphan-inodes, leaked-blocks, cross-linked-blocks, journal, read-only, chunk-validation, deduplication, repair, corrupted-inodes]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
---

## Responsibility and ownership

Filesystem structural consistency verification is owned by [`DiskManager::verify_integrity`](repo://src/disk/maintenance.rs#L1590-L1595) (implemented in `verify_integrity_on`).

It serves as the OIFS equivalent of `fsck` (filesystem consistency check). Unlike continuous runtime operations that trust filesystem invariants, `verify_integrity` treats the raw on-disk state as untrusted, scanning block bitmaps, the inode table, and directory pointer trees to diagnose storage corruption, crash remnants, or software bugs.

Results are encapsulated within [`FsckReport`](repo://src/disk.rs#L254-L265), which is exposed directly to the CLI command `oifs fsck` ([`src/bin/oifs.rs`](repo://src/bin/oifs.rs#L1711-L1770)) and over the IPC layer via `IpcRequest::VerifyIntegrity` → `IpcResponseData::Fsck` ([`src/session.rs#L1335-L1352`](repo://src/session.rs#L1335-L1352)).

## The consistency model: allocation vs reachability

Filesystem consistency in OIFS requires that physical allocation states strictly match logical directory reachability:

$$\text{Allocated in Bitmaps} \iff \text{Reachable from Root Directory}$$

Corruption occurs whenever there is a divergence between what the bitmaps declare and what the inode and directory structures actually reference.

```
       [On-Disk Bitmaps]                       [Directory & Inode Tree]
(inode_bitmap / data_bitmap)                 (Root Inode 0 -> Dirs -> Files)
             │                                              │
             ▼                                              ▼
   Allocated Bit Sets                             Referenced Target Sets
             │                                              │
             └─────────────────────── Set Differences ──────────────┘
                                     │
         ┌───────────────────────────┼───────────────────────────┐
         ▼                           ▼                           ▼
   Orphan Inodes               Leaked Blocks               Missing Blocks
 (Allocated Inode,           (Allocated Block,           (Referenced Block,
  No Directory Ref)           No Inode Pointer)           Free in Bitmap)
                                     │
                                     ▼
                            Cross-Linked Blocks
                        (Block mapped by > 1 Inode)
```

## The 5 structural corruption categories

The integrity scanner partitions discrepancies into five formal failure modes:

| Defect Category | Field in `FsckReport` | Mathematical Definition | Severity / Impact |
| :--- | :--- | :--- | :--- |
| **Orphan Inodes** | `orphan_inodes` | $\text{AllocatedInodes} \setminus \text{ReferencedInodes}$ | Medium: Inodes occupy space in the inode table but cannot be accessed or unlinked by users. |
| **Leaked Blocks** | `leaked_blocks` | $\text{AllocatedBlocks} \setminus \text{ReferencedBlocks}$ | Low: Physical storage capacity is wasted because free blocks are marked in-use. |
| **Missing Blocks** | `missing_blocks` | $\text{ReferencedBlocks} \setminus \text{AllocatedBlocks}$ | **Critical**: Active files reference blocks that the block allocator considers free; future writes will overwrite and corrupt active file data. |
| **Cross-Linked Blocks**| `cross_linked_blocks` | $\{b \mid \text{Count}(\text{References}(b)) > 1\}$ | **Critical**: Multiple distinct inodes point to the exact same physical block; modifying one file silently corrupts another. |
| **Corrupted Inodes** | `corrupted_inodes` | Allocated inodes that fail format decoding or CRC32C integrity verification | **Critical**: Inode metadata is unreadable; any data reachable through them is inaccessible. |

## FsckReport structure and remediation guidance

```rust
/// Detailed diagnostic report from a consistency check (fsck)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsckReport {
    /// True if filesystem is structurally consistent
    pub is_clean: bool,
    /// List of allocated inodes not referenced by any directory entries
    pub orphan_inodes: Vec<u64>,
    /// List of data blocks marked allocated in the bitmap but not mapped by any inode
    pub leaked_blocks: Vec<u64>,
    /// List of data blocks mapped by inodes but marked free in the bitmap
    pub missing_blocks: Vec<u64>,
    /// List of data blocks referenced by multiple inodes
    pub cross_linked_blocks: Vec<u64>,
    /// List of inodes that failed format decoding or CRC32C integrity verification
    pub corrupted_inodes: Vec<u64>,
}
```

**Remediation guidance per field:**

| Field | Remediation |
| :--- | :--- |
| `orphan_inodes` | Safe to clear the inode bitmap bits for each listed inode ID (`Bitmap::clear(idx)`). Orphan inodes carry no user data reachable from the namespace. |
| `leaked_blocks` | Safe to clear the corresponding data bitmap bits. These blocks contain no live file data. |
| `missing_blocks` | **Requires manual investigation**. The listed blocks hold file data but are marked free. Marking them allocated in the bitmap (`Bitmap::set(idx)`) restores accounting but does not guarantee file contents are intact if the blocks were subsequently reused. |
| `cross_linked_blocks` | **Requires manual investigation**. Multiple inodes share the same physical block. The only safe fix is to copy the block data to a fresh block for all but one inode and update that inode's pointer, then clear the cross-link from the report. |
| `corrupted_inodes` | **Requires manual investigation**. Inode metadata is damaged (format decode failure or CRC32C mismatch). Data reachable through these inodes is inaccessible. Consider clearing the inode bitmap bit and treating any referenced blocks as leaked. |

The `is_clean` flag is true only when all five vectors are empty. The CLI prints a human-readable summary and exits with a non-zero code if `!is_clean`.

## fsck verification phases

The integrity check executes in a single logical pass with these conceptual phases:

### Phase 1: Superblock validation
Reads and validates the superblock (magic number, geometry, block counts) before any bitmap or inode traversal.

### Phase 2: Bitmap cross-check
Harvests allocated inodes and data blocks from the on-disk bitmaps via `inode_bitmap_slice()` and `data_bitmap_slice()`. These bitmaps represent the allocator's view of what is in use.

### Phase 3: Inode table scan & reachable tree walk
Starting from `superblock.root_inode` (always inode 0), performs a breadth-first directory tree walk using `read_inode_uncached` (bypasses `inode_cache` to avoid polluting it with fsck reads). For each reachable inode:
- Marks the inode ID as referenced in a compact `u64` bitset (`ref_inodes`)
- Expands all block pointers via `for_each_inode_block`, which handles:
  - Direct block array (indices 0–10)
  - Single indirect block (index 10)
  - Double indirect block (index 11)
  - Triple indirect block
  - **Seekable 64K chunks**: `ChunkEntry` (start_block + block_count) expanded into contiguous physical block runs

Every visited data block is recorded in a `seen_data` bitset. If a block is encountered a second time, it is recorded in a `cross_linked_data` bitset for cross-linked detection.

### Phase 4: Directory structure walk
During the tree walk, directory blocks are read and `for_each_valid_inode_in_block` iterates over directory entries to enqueue child inodes for traversal. Corrupted inodes (decode failure or CRC32C mismatch) are recorded immediately.

### Phase 5: Data block reachability & set-theoretic difference
After the walk completes, bitmap allocations are compared against reachability sets word-by-word:

| Category | Computation |
| :--- | :--- |
| **Orphan Inodes** | `alloc_inode_bitmap & !ref_inodes` |
| **Leaked Blocks** | `alloc_data_bitmap & !seen_data` |
| **Missing Blocks** | `seen_data & !alloc_data_bitmap` |
| **Cross-Linked Blocks** | `cross_linked_data` bitset |

Out-of-range block references (blocks outside the valid data bitmap range) are tracked separately and folded into `missing_blocks` and `cross_linked_blocks` since the allocator cannot account for them.

Orphan inodes are additionally verified by attempting `read_inode_uncached`; any that fail are also added to `corrupted_inodes`.

## Chunk reference validation & deduplication detection

For seekable 64K files (`FileType::File` with `CHUNK_SIZE_64K` chunking), each `ChunkEntry` encodes `(start_block, block_count, flags, compressed_len)`. The visitor `for_each_inode_block` expands every chunk into its contiguous physical block run:

```rust
// In for_each_inode_block (repo://src/disk.rs#L3012-L3140)
ChunkEntry { start_block, block_count, .. } => {
    for i in 0..block_count {
        visitor(start_block + i);
    }
}
```

**Deduplication detection**: Any physical block ID visited more than once across *all* inodes (including across different chunks of the same file, or chunks of different files) is flagged in `cross_linked_data`. This catches:
- Accidental cross-linking from corruption or bugs
- Intentional deduplication (which OIFS does not natively support; cross-linked blocks always indicate an error)

## JSON output mode for programmatic consumption

The `oifs fsck` CLI supports `--json` flag for machine-readable output:

```bash
oifs fsck /path/to/image.img --json
```

Outputs a pretty-printed `FsckReport` JSON structure:

```json
{
  "is_clean": false,
  "orphan_inodes": [5, 12],
  "leaked_blocks": [1024, 1025],
  "missing_blocks": [2048],
  "cross_linked_blocks": [3072],
  "corrupted_inodes": [8]
}
```

This enables integration with monitoring systems, CI pipelines, and automated remediation tooling.

## Journaling reduces fsck to metadata-only diagnostic

**Journaling makes fsck a diagnostic tool rather than a recovery tool**: on mount, `recover_journal` automatically replays (Redo) all committed WAL transactions before the `DiskManager` is published ([repo://src/disk.rs#L2119-L2122](repo://src/disk.rs#L2119-L2122), [repo://src/disk.rs#L2394-L2464](repo://src/disk.rs#L2394-L2464)). The three-phase recovery:

1. **Validate & Snapshot**: Copy journal region to memory, decode/validate all frames via CRC32C, collect operations from valid frames. Torn frames are discarded.
2. **Redo**: Apply every `MetadataOp` (absolute post-image writes) directly to the backing storage. Idempotent — replaying twice yields identical state.
3. **Reset & Flush**: Flush replayed metadata to disk, then reset ring header (`head=0, tail=0, cleanly_unmounted=true`) and flush header.

Consequences:
- After clean shutdown or successful recovery, the on-disk bitmaps and inode table are guaranteed consistent with the directory tree.
- `verify_integrity` only needs to detect *hardware* corruption, *software bugs*, or *manual tampering* — not crash remnants.
- Non-journaled images still require fsck after unclean shutdown; journaled images need fsck only as a health check.

## Read-only journal cleanliness verification

Strict read-only mounts (`DiskManager::open_read_only*`) must verify the journal is clean **without any disk writes** ([repo://src/disk.rs#L1578-L1585](repo://src/disk.rs#L1578-L1585), [repo://src/storage.rs#L2099-L2108](repo://src/storage.rs#L2099-L2108)):

```rust
// In ImageBacking::is_journal_clean_read_only (repo://src/storage.rs#L2099-L2108)
pub(crate) fn is_journal_clean_read_only(
    &self,
    sb: &SuperBlock,
) -> Result<bool, DiskManagerError> {
    if !sb.has_journal_layout() {
        return Ok(true);
    }
    let region = self.journal_region_ref(sb)?;
    let mut snapshot = region.to_vec();              // Copy to memory (zero disk writes)
    let ring = JournalRing::open(&mut snapshot, bs)?;
    Ok(ring.pending_transactions() == 0)             // Check only
}
```

If `pending_transactions() > 0`, the read-only mount fails with:
> "Journal has unrecovered transactions; open read-write first to recover"

This allows multiple concurrent read-only processes on the same image (`F_RDLCK` shared lock) while guaranteeing they never observe a mid-replay filesystem state.

## fsck workflow integration

See [fsck_workflow.md](../workflows/fsck_workflow.md) for operational procedures:
- Scheduled integrity checks
- Pre-backup verification
- Post-crash diagnosis on non-journaled images
- JSON output parsing for automation
- Repair decision trees per corruption category
