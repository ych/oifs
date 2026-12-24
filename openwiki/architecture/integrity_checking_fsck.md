---
type: architecture
title: Integrity Checking & Online FSCK
description: How the OIFS fsck structural consistency scanner performs set-theoretic verification between bitmap allocation states and directory reachability to detect orphan inodes, leaked blocks, missing blocks, cross-linked blocks, and corrupted inodes, plus read-only journal cleanliness verification. Covers deduplication detection, repair strategies, and verification flow.
tags: [fsck, integrity, consistency, bitmaps, verification, orphan-inodes, leaked-blocks, cross-linked-blocks, journal, read-only, deduplication, repair, corrupted-inodes]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-1d8ff572dc201d9ae2619645
    resource: repo://src/bin/oifs_mcp.rs
  - id: openwiki-source-577ab4c8720ea065ae15ce27
    resource: repo://src/directory.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

## Responsibility and ownership

Filesystem structural consistency verification is owned by [`DiskManager::verify_integrity`](repo://src/disk/maintenance.rs#L2008-L2024) (implemented in `verify_integrity_on` and `verify_integrity_parts`).

It serves as the OIFS equivalent of `fsck` (filesystem consistency check). Unlike continuous runtime operations that trust filesystem invariants, `verify_integrity` treats the raw on-disk state as untrusted, scanning block bitmaps, the inode table, and directory pointer trees to diagnose storage corruption, crash remnants, or software bugs.

Results are encapsulated within [`FsckReport`](repo://src/disk.rs#L373-L385), which is exposed directly to the CLI command `oifs fsck` ([`src/bin/oifs.rs`](repo://src/bin/oifs.rs#L2240-L2280)) and over the IPC layer via `IpcRequest::VerifyIntegrity` → `IpcResponseData::Fsck` ([`src/ipc.rs#L2117`](repo://src/ipc.rs#L2117)).

The read-only online scrub operation is provided by [`DiskManager::scrub`](repo://src/disk/maintenance.rs#L2282-L2747), which layers CRC32C metadata block verification and embedded KV store validation on top of the core `fsck` traversal. It is exposed via the MCP server as the `oifs://integrity` resource.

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

The verification is implemented as a **single-pass breadth-first traversal** of the directory tree starting from the superblock's `root_inode` ([`src/disk/maintenance.rs#L2026-L2275`](repo://src/disk/maintenance.rs#L2026-L2275)). It does not execute discrete "phases" (superblock, inode, directory, bitmap) like traditional fsck tools; instead it builds reachability bitsets during the walk and compares them against the on-disk allocation bitmaps in one final pass.

Key implementation characteristics:

- **Compact bitsets**: Uses `Vec<u64>` as bitsets for inodes (`ref_inodes`) and data blocks (`seen_data`, `cross_linked_data`) to achieve O(1) marking and testing with minimal memory overhead.
- **Uncached inode reads**: Uses `read_inode_uncached_parts` to avoid polluting the inode cache with fsck-only traversal data.
- **Zero-allocation visitors**: Traverses directory entries via `for_each_valid_inode_in_block` ([`src/directory.rs`](repo://src/directory.rs)) and block pointers via `for_each_inode_block_with_reader`, which flatten direct, single-indirect, double-indirect, and triple-indirect pointers and expand contiguous runs for 64K-chunked files.
- **Out-of-range tracking**: Maintains `FxHashSet` for inode/block references that fall outside the valid ranges declared in the superblock, so they can be reported as missing or cross-linked without panicking.

### Cross-Linked Block Detection

Cross-linked blocks are detected during the single-pass BFS traversal in `verify_integrity_on`. The algorithm maintains two bitsets over the data block range:

- `seen_data`: blocks referenced by ≥1 reachable inode
- `cross_linked_data`: blocks referenced by ≥2 reachable inodes

For each block pointer visited via `for_each_inode_block_with_reader` (which flattens direct, single-indirect, double-indirect, and triple-indirect pointers, and expands contiguous runs for 64K-chunked files):

```text
if block in valid range:
    idx = block - data_block_start
    if seen_data[idx] already set:
        cross_linked_data[idx] = 1   // second or later reference
    else:
        seen_data[idx] = 1           // first reference
```

After traversal, `cross_linked_data` is iterated to emit the sorted list in `FsckReport.cross_linked_blocks`.

### Deduplication Detection

The same cross-link tracking mechanism that identifies corruption also surfaces legitimate block deduplication (e.g., copy-on-write reflinks, manual reflink via `ioctl`). When `cross_linked_blocks` is non-empty, operators must distinguish:

- **Intentional deduplication**: Multiple files explicitly share the same data block via reflink. This is valid and expected.
- **Accidental cross-linking**: Multiple files point to the same block due to bitmap corruption, crash remnants, or software bugs.

A future enhancement could integrate with reflink bookkeeping to auto-classify these cases.

## Online Scrub (`scrub`)

[`DiskManager::scrub`](repo://src/disk/maintenance.rs#L2282-L2747) performs a **read-only** comprehensive health check that layers metadata CRC verification and embedded KV store validation on top of the core `fsck` structural traversal. It returns a [`ScrubReport`](repo://src/disk/maintenance.rs#L32-L52) containing the `FsckReport` plus additional diagnostics.

### ScrubIssueKind

```rust
pub enum ScrubIssueKind {
    Block0Header,              // FeatureFlagsHeader / MasterFencingSlot decode or MAC failure
    FsckViolation,             // Structural inconsistency from core fsck
    InodeChecksum,             // Inode CRC32C or format decode failure
    IndirectBlockChecksum,     // OIND block CRC32C failure
    DirectoryBlockChecksum,    // ODIR block CRC32C failure
    XattrBlockChecksum,        // OXAT/OXAE block CRC32C failure
    KvManifestCorrupt,         // Embedded KV MANIFEST decode failure
    KvSstCorrupt,              // Embedded KV SST data/meta/footer CRC failure
}
```

Each [`ScrubIssue`](repo://src/disk/maintenance.rs#L22-L30) captures the kind, optional inode/block/path context, and a human-readable detail string.

### Verification phases

1. **Structural integrity (`fsck`)** — Runs the full `verify_integrity_parts` traversal; any non-clean result is recorded as `ScrubIssueKind::FsckViolation`.

2. **Block 0 header extensions** — Validates `FeatureFlagsHeader` and `MasterFencingSlot` decode, and verifies their keyed MACs when encryption is enabled (`ScrubIssueKind::Block0Header`).

3. **Allocated inode CRC sweep** — Iterates every set bit in the inode bitmap, decodes each inode with CRC32C verification (`ScrubIssueKind::InodeChecksum`), and for each inode:
   - **Indirect blocks** (`OIND`): Walks SIB/DIB/TIB chains, verifies CRC32C on each indirect block (`ScrubIssueKind::IndirectBlockChecksum`), de-duplicating visits via `visited_indirects` set.
   - **Directory blocks** (`ODIR`): For directory inodes, verifies CRC32C on every directory payload block (`ScrubIssueKind::DirectoryBlockChecksum`).
   - **Xattr blocks** (`OXAT`/`OXAE`): Verifies the xattr block CRC32C (`ScrubIssueKind::XattrBlockChecksum`).

4. **Embedded KV store validation** — BFS traverses directories to find `MANIFEST` + `sst_*.sst` pairs:
   - Decodes `MANIFEST` protobuf (`ScrubIssueKind::KvManifestCorrupt`).
   - Runs full CRC32C verification across all SST blocks (data, meta, footer) (`ScrubIssueKind::KvSstCorrupt`).

Counters in `ScrubReport` track how many of each object type were checked (`inodes_checked`, `indirect_blocks_checked`, `directory_blocks_checked`, `xattr_blocks_checked`, `kv_manifests_checked`, `kv_sst_files_checked`, `kv_sst_blocks_checked`).

The `is_clean` flag is true only when `issues.is_empty()` (which implies the embedded `fsck.is_clean == true`).

## MCP Server Integration: `oifs://integrity`

The MCP server ([`src/bin/oifs_mcp.rs`](repo://src/bin/oifs_mcp.rs#L268-L290)) exposes the online scrub report as a static resource:

```rust
Annotated::new(
    RawResource {
        uri: "oifs://integrity".to_string(),
        name: "integrity_report".to_string(),
        title: Some("OIFS Online Integrity Report".to_string()),
        description: Some(
            "Online structural fsck report across inodes, directories, bitmaps, and indirect trees."
                .to_string(),
        ),
        mime_type: Some("application/json".to_string()),
        ...
    },
    None,
)
```

When a client reads `oifs://integrity`, the server calls `dm.verify_integrity()` and returns a JSON payload:

```json
{
  "ok": true,
  "is_clean": true,
  "orphan_inodes": 0,
  "leaked_blocks": 0,
  "missing_blocks": 0,
  "cross_linked_blocks": 0,
  "corrupted_inodes": 0
}
```

This provides a lightweight, machine-readable health endpoint without requiring a full `scrub` (which includes CRC sweeps). For the full diagnostic including metadata CRC verification, clients should call the `scrub` tool via the MCP tools interface.

## Repair strategies

**OIFS `fsck` and `scrub` are read-only** and perform **no automatic repairs** (no dry-run, auto-repair, or interactive repair modes exist). The `FsckReport` / `ScrubReport` provides the data needed for manual or scripted remediation.

### Safe automatic repair candidates

| Category | Why Safe | Repair Action |
| :--- | :--- | :--- |
| `orphan_inodes` | No directory references; no reachable user data. | `Bitmap::clear(idx)` on inode bitmap for each ID. |
| `leaked_blocks` | No inode pointers reference them; no live file data. | `Bitmap::clear(idx)` on data bitmap for each block. |

### Requiring manual investigation

| Category | Why Manual | Guidance |
| :--- | :--- | :--- |
| `missing_blocks` | Blocks hold file data but bitmap says free; may have been reused. | Mark allocated in bitmap (`Bitmap::set(idx)`); verify file contents via read; if corrupted, restore from backup. |
| `cross_linked_blocks` | Multiple inodes share one block; writes corrupt peers. | Read shared block; allocate fresh blocks for all but one inode; copy data; update inode pointers; clear cross-link. |
| `corrupted_inodes` | Metadata unreadable; extent of damage unknown. | Clear inode bitmap bit; treat referenced blocks as leaked; recover data from backup. |

A future `repair_integrity` API could implement the safe subset (orphan inodes + leaked blocks) automatically while flagging the rest for operator review.

## Journal interaction: fsck vs. auto-recovery

### Non-journaled images (default)

After a crash or power loss, a non-journaled image may have inconsistent metadata because in-place updates can be torn. **Run `fsck` before mounting** to diagnose the damage. The test in [`tests/fsck_test.rs`](repo://tests/fsck_test.rs#L6-L68) demonstrates this by corrupting the data bitmap and confirming `verify_integrity` detects the missing block.

### Journaled images (`--journal` at creation)

On every mount, `DiskManager::open` calls `recover_journal` **before** publishing the manager ([`src/journal.rs`](repo://src/journal.rs)):

1. **Phase 1**: Snapshot the journal region, decode all valid transaction frames via `JournalRing::recover`, collecting `MetadataOp` list.
2. **Phase 2**: Redo every op directly against the mmap via `apply_op_in_place` (idempotent post-image writes: `SetInodeBitmap`, `SetDataBitmap`/`SetDataBitmapRange`, `WriteInode`, `WriteBlockSlice`).
3. **Phase 3**: Reset the ring (`head = tail = 0`, `cleanly_unmounted = true`) and persist the header.

Because every `MetadataOp` is an **absolute post-image** (not a delta), replay is idempotent: replaying a transaction any number of times yields the same filesystem state. Torn writes are detected by the per-frame CRC32C and trailing commit marker (`0xDEAD_BEEF`); incomplete frames are ignored.

**Result**: On a correctly functioning journaled image, `fsck` will consistently report `is_clean = true` even after unclean shutdowns. The journal replaces the traditional "fsck on boot" with a guaranteed-bounded, deterministic replay proportional to the number of uncommitted transactions (typically a handful), not to the filesystem size.

### Summary

| Scenario | Action |
| :--- | :--- |
| Non-journaled image, unclean shutdown | Run `oifs fsck --image <path>` before mount |
| Journaled image, any shutdown | Mount directly; replay is automatic; `fsck` optional as diagnostic |
| Suspected bit rot / hardware fault / manual hex-edit | Run `fsck` or `scrub` on either image type to detect non-journal corruptions |

## Tests

The diagnostic workflow is verified by:

- [`tests/fsck_test.rs`](repo://tests/fsck_test.rs#L6-L68) — Creates a clean filesystem, verifies a clean report, introduces bitmap corruption, and confirms the corrupted filesystem reports the expected missing block.
- [`tests/fsck_extended_test.rs`](repo://tests/fsck_extended_test.rs) — Extended tests for orphan inode detection (`test_fsck_detect_orphan_inode`), leaked blocks (`test_fsck_detect_leaked_data_block`), missing blocks (`test_fsck_detect_missing_data_block`), and cross-linked blocks (`test_fsck_detect_cross_linked_blocks`).
- Crash safety validation in [`src/disk/maintenance.rs`](repo://src/disk/maintenance.rs#L2790) — Tests that verify `is_clean` after defragmentation, migration, and journaled operations.
- [`tests/crash_safety_test.rs`](repo://tests/crash_safety_test.rs) — Validates that journal replay yields a clean `fsck` after power-loss simulation.

## Related pages

- [Metadata WAL / Journaling](../architecture/journal.md) — Write-ahead log design, replay, and recovery semantics
- [Crash Safety Testing](../testing/crash_safety_testing.md) — Durability modes, fault injection, and power-loss validation
- [Filesystem Check (fsck) Workflow](../workflows/fsck_workflow.md) — Step-by-step CLI/API usage, exit codes, and remediation guide
