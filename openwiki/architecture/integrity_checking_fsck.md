---
type: architecture
title: Filesystem Integrity Checking (fsck)
description: How the OIFS fsck structural consistency scanner performs set-theoretic verification between bitmap allocation states and directory reachability to detect orphan inodes, leaked blocks, missing blocks, cross-linked blocks, and corrupted inodes, plus read-only journal cleanliness verification. Covers deduplication detection, repair strategies, and verification flow.
tags: [fsck, integrity, consistency, bitmaps, verification, orphan-inodes, leaked-blocks, cross-linked-blocks, journal, read-only, deduplication, repair, corrupted-inodes]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
---

## Responsibility and ownership

Filesystem structural consistency verification is owned by [`DiskManager::verify_integrity`](repo://src/disk/maintenance.rs#L1931-L1935) (implemented in `verify_integrity_on` and `verify_integrity_parts`).

It serves as the OIFS equivalent of `fsck` (filesystem consistency check). Unlike continuous runtime operations that trust filesystem invariants, `verify_integrity` treats the raw on-disk state as untrusted, scanning block bitmaps, the inode table, and directory pointer trees to diagnose storage corruption, crash remnants, or software bugs.

Results are encapsulated within [`FsckReport`](repo://src/disk.rs#L354-L366), which is exposed directly to the CLI command `oifs fsck` ([`src/bin/oifs.rs`](repo://src/bin/oifs.rs#L2240-L2280)) and over the IPC layer via `IpcRequest::VerifyIntegrity` → `IpcResponseData::Fsck` ([`src/ipc.rs#L2117`](repo://src/ipc.rs#L2117)).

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
| **Corrupted Inodes** | `corrupted_inodes` | Allocated inodes that fail format decoding (bincode for v1, fixed layout with CRC32C for v2+) | **Critical**: Inode metadata is unreadable; any data reachable through them is inaccessible. |

## FsckReport structure and remediation guidance

```rust
/// Detailed diagnostic report from a consistency check (fsck)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

## Verification algorithm

### Overview

`verify_integrity_parts` performs a **single-pass directory tree walk** starting from the root inode (`sb.root_inode`), using compact bitsets (one `u64` per 64 inodes/blocks) to track reachability. It reads inodes **uncached** via `read_inode_uncached_parts` to avoid polluting the runtime inode cache, and uses zero-allocation visitors for directory entry iteration (`for_each_valid_inode_in_block`) and block-pointer traversal (`for_each_inode_block_with_reader`).

### Phase 0 — Prepare bitsets

- `ref_inodes`: bitset of inodes reachable from the directory tree
- `seen_data`: bitset of data blocks referenced by at least one inode
- `cross_linked_data`: bitset of data blocks referenced by more than one inode
- Out-of-range trackers for inode/block IDs that exceed the declared superblock limits (`out_of_range_ref_inodes`, `out_of_range_seen_blocks`, `out_of_range_cross_linked`)

### Phase 1 — Directory tree walk (BFS)

```rust
let mut dir_queue: Vec<(u64, Inode)> = Vec::new();
mark_inode_referenced(sb.root_inode);
let root_inode = read_inode_uncached_parts(backing, sb, sb.root_inode)?;
record_inode_blocks(sb.root_inode, &root_inode, ...);
if root_inode.mode == FileType::Directory {
    dir_queue.push((sb.root_inode, root_inode));
}

while let Some((dir_inode_id, dir_inode)) = dir_queue.pop() {
    for blk_idx in 0..dir_num_blocks(&dir_inode) {
        let phys_blk = try_resolve_logical_block_id(backing, &dir_inode, blk_idx)?;
        if phys_blk == 0 { continue; }
        backing.with_dir_block(phys_blk, |block_data| {
            for_each_valid_inode_in_block(block_data, |child_id| {
                if mark_inode_referenced(child_id) {
                    match read_inode_uncached_parts(backing, sb, child_id) {
                        Ok(child_inode) => {
                            record_inode_blocks(child_id, &child_inode, ...);
                            if child_inode.mode == FileType::Directory {
                                dir_queue.push((child_id, child_inode));
                            }
                        }
                        Err(_) => corrupted_inodes.push(child_id),
                    }
                }
            });
        });
    }
}
```

**Key properties:**
- Uses BFS (queue) rather than recursion to avoid stack overflow on deep directory trees
- `mark_inode_referenced` returns `true` only for the **first** encounter, so each inode's block pointers are processed exactly once
- `read_inode_uncached_parts` bypasses the inode cache entirely — fsck must not rely on potentially-stale cached metadata
- Directory block iteration uses `for_each_valid_inode_in_block`, which validates UTF-8 filenames and `validate_filename` rules before yielding inode IDs

### Phase 2 — Block-pointer traversal (`for_each_inode_block_with_reader`)

For every reachable inode, `record_inode_blocks` invokes `for_each_inode_block_with_reader` which walks the full pointer hierarchy:

1. **Direct blocks** (`inode.blocks[0..10]`)
2. **Single indirect** (`inode.blocks[10]`) — visits the indirect block itself, then reads its 512 `u64` entries
3. **Double indirect** (`inode.blocks[11]`) — visits the DIB, then each SIB it points to, then leaf blocks
4. **Triple indirect** (`inode.triple_indirect`) — visits the TIB, then each DIB, then each SIB, then leaf blocks

For **seekable 64 KiB chunked files** (`INODE_FLAG_SEEKABLE_64K`), each logical entry in an indirect block is a `ChunkEntry` encoding `(start_block: u32, block_count: u8, flags: u8, compressed_len: u16)`. The visitor expands each chunk entry into its contiguous block run (`start .. start + count`).

**Cycle / fan-out protection:** A `visited_indirects: FxHashSet<u64>` tracks every indirect block (SIB, DIB, TIB) that has already been expanded. Each unique indirect block is expanded at most once, bounding worst-case work even on maliciously crafted images with cyclic or DAG pointer structures. The indirect block itself is always `visit`ed first so cross-linked detection still catches multiple inodes pointing to the same indirect block.

### Phase 3 — Bitmap comparison (set differences)

After the tree walk completes, the scanner iterates the inode and data bitmaps word-by-word (64 bits at a time) and computes set differences:

```rust
// A. Orphan Inodes: allocated (1) & unreferenced (0)
orphan = alloc_inode_bitmap & !ref_inodes

// B. Leaked Blocks: allocated (1) & unseen (0)
leaked = alloc_data_bitmap & !seen_data

// C. Missing Blocks: seen (1) & free in bitmap (0)
missing = seen_data & !alloc_data_bitmap

// D. Cross-Linked Blocks: tracked during traversal
cross_linked = cross_linked_data
```

Out-of-range references (inode IDs ≥ `inode_count` or block IDs outside the data area) are accumulated into `missing_blocks` and `cross_linked_blocks` respectively.

### Phase 4 — Corrupted inode re-verification

All **orphan inodes** are re-read via `read_inode_uncached_parts`. Any that fail to decode are added to `corrupted_inodes` (which already includes inodes that failed during the initial tree walk). The vector is sorted and deduplicated.

## Block pointer resolution detail

The fsck scanner resolves physical block pointers for every reachable inode across **direct, single-indirect, double-indirect, and triple-indirect** tiers, tracking blocks referenced by more than one inode. The `for_each_inode_block_with_reader` function handles both traditional block-pointer inodes and **seekable 64 KiB chunked inodes** (flag `INODE_FLAG_SEEKABLE_64K`), where each indirect entry is a `ChunkEntry` encoding a contiguous run `(start_block, block_count, flags, compressed_len)`. During traversal, each indirect block (SIB, DIB, TIB) is visited exactly once per inode tree — cycles or shared indirect subtrees across different inodes are detected as cross-linked blocks.

## Read-only journal cleanliness verification

Read-only mounts of journaled images reject images with unrecovered journal transactions. The verification is performed by [`ImageBacking::is_journal_clean_read_only`](repo://src/storage.rs#L3551-L3638), which copies the journal region to memory (or uses an already-mapped buffer for `MmapReadOnly`) and checks `pending_transactions() == 0` **without any disk writes**.

At mount time, [`DiskManager::open_read_only_with_credential`](repo://src/disk.rs#L2305-L2315) calls this check:

```rust
if superblock.has_journal_layout() {
    let clean = backing.is_journal_clean_read_only(&superblock)?;
    let pending = usize::from(!clean);
    if !Self::validate_read_only_journal_state(true, pending) {
        return Err(DiskManagerError::Io(std::io::Error::other(
            "Journal has unrecovered transactions; open read-write first to recover",
        )));
    }
}
```

The predicate [`validate_read_only_journal_state`](repo://src/disk.rs#L2424-L2428) is a `const fn` returning `!has_journal || pending_txs == 0`, making the policy trivially auditable.

## Journaled mount recovery vs. fsck

Journaling makes fsck a **diagnostic tool rather than a recovery tool**: mount-time automatic replay via [`recover_journal`](repo://src/disk.rs#L3644-L3720) redoes committed WAL transactions before publishing the `DiskManager`. `recover_journal` operates in three phases:

1. **Snapshot & decode** — copy the journal region, open a `JournalRing`, decode every frame, collecting `MetadataOp` into a vector
2. **Redo** — apply all ops against the live image via `backing.apply_journal_ops(sb, &ops)`, then `flush()`
3. **Checkpoint** — zero the first transaction slot (tombstone), reset `head = tail = 0`, record `cleanly_unmounted = true`, persist the header

After recovery, the on-disk state reflects all committed transactions. `verify_integrity` will then report `is_clean: true` for a properly recovered image. If recovery was skipped (read-only mount) or interrupted, fsck detects the resulting structural inconsistencies.

### Summary: When fsck is needed vs. journal auto-recovery

| Scenario | Action |
|----------|--------|
| Non-journaled image, unclean shutdown | Run `oifs fsck --image <path>` before mount |
| Journaled image, any shutdown | Mount directly; replay is automatic; `fsck` optional as diagnostic |
| Suspected bit rot / hardware fault / manual hex-edit | Run `fsck` on either image type to detect non-journal corruptions |

## Deduplication detection

Cross-linked block detection (`cross_linked_blocks`) naturally surfaces **unintentional deduplication** — multiple inodes pointing to the same physical block due to bugs, corruption, or incomplete COW operations. The scanner does not distinguish intentional deduplication (e.g., reflinks) from corruption; any block with `reference_count > 1` is reported. Intentional reflinks are tracked at a higher layer (not in the block bitmap) and would not appear as cross-linked in a correctly functioning filesystem.

## Repair strategies

`verify_integrity` is **read-only** and performs **no automatic repairs**. The `FsckReport` provides the data needed for manual or scripted remediation:

| Corruption | Automatable? | Typical fix |
| :--- | :--- | :--- |
| Orphan Inodes | **Yes** | `inode_bitmap.clear(oid)` for each `oid` |
| Leaked Blocks | **Yes** | `data_bitmap.clear(blk - data_block_start)` for each `blk` |
| Missing Blocks | No (data loss risk) | Investigate; if confident blocks were not reused, `data_bitmap.set(...)` |
| Cross-Linked Blocks | No (data sharing) | Copy block to fresh location for all but one inode; update pointers |
| Corrupted Inodes | No (metadata loss) | Clear inode bitmap; treat referenced blocks as leaked |

A future `repair_integrity` API could implement the safe subset (orphan inodes + leaked blocks) automatically while flagging the rest for operator review.

## JSON output format

The CLI supports `--json` for programmatic consumption. The serialized `FsckReport` includes all six fields:

```json
{
  "is_clean": false,
  "orphan_inodes": [42, 43],
  "leaked_blocks": [],
  "missing_blocks": [1057],
  "cross_linked_blocks": [],
  "corrupted_inodes": []
}
```

The FFI function [`oifs_verify_integrity`](repo://src/ffi.rs#L2800-L2830) also exposes a summary report via the `OIFSFsckReport` struct (currently includes counts for orphan, leaked, missing, cross-linked, and `is_clean` flag).

## Integration points

| Entry point | Context |
| :--- | :--- |
| `DiskManager::verify_integrity()` | Direct library API |
| `OifsSession::verify_integrity()` | Session wrapper (used by IPC/NFS/FUSE) |
| `oifs fsck` CLI | [`src/bin/oifs.rs#L2240`](repo://src/bin/oifs.rs#L2240) |
| `IpcRequest::VerifyIntegrity` | IPC server [`src/ipc.rs#L2117`](repo://src/ipc.rs#L2117) |
| `oifs_verify_integrity` FFI | [`src/ffi.rs#L2800`](repo://src/ffi.rs#L2800) |
| Test assertions | Various `*_test.rs` modules call `dm.verify_integrity().unwrap().is_clean` |

## Tests

| Test | Location | Focus |
| :--- | :--- | :--- |
| `test_fsck_diagnostic_flow` | [`tests/fsck_test.rs#L6-L68`](repo://tests/fsck_test.rs#L6-L68) | Clean report after file creation/writes; bitmap corruption detection |
| `test_fsck_clean_filesystem` | [`tests/fsck_extended_test.rs#L27-L54`](repo://tests/fsck_extended_test.rs#L27-L54) | End-to-end clean report |
| `test_fsck_detect_orphan_inode` | [`tests/fsck_extended_test.rs#L56-L87`](repo://tests/fsck_extended_test.rs#L56-L87) | Orphan inode detection via direct bitmap manipulation |
| `test_fsck_detect_leaked_data_block` | [`tests/fsck_extended_test.rs#L89-L119`](repo://tests/fsck_extended_test.rs#L89-L119) | Leaked block detection |
| `test_fsck_detect_missing_data_block` | [`tests/fsck_extended_test.rs#L121-L156`](repo://tests/fsck_extended_test.rs#L121-L156) | Missing block detection |
| `test_fsck_detect_cross_linked_blocks` | [`tests/fsck_extended_test.rs#L158-L177`](repo://tests/fsck_extended_test.rs#L158-L177) | Cross-linked block detection |
| `repro_journaled_defrag_*_is_clean` | [`src/disk/maintenance.rs#L2173`](repo://src/disk/maintenance.rs#L2173) | Defragmentation preserves consistency |

## Related documentation

- [FSCK Workflow](../workflows/fsck_workflow.md) — step-by-step CLI/API usage and report interpretation
- [Journal Architecture](../architecture/journal.md) — WAL design, recovery, and read-only interaction
- [Superblock & Layout](../architecture/superblock_and_layout.md) — on-disk structures the scanner validates against
- [Defragmentation](../architecture/defragmentation.md) — online rebalancing that preserves fsck invariants
