---
type: "Reference"
title: "Metadata WAL / Journaling"
description: "Write-ahead log for metadata mutations: 33-block circular WAL (1 header + 128 KiB ring), frame format with CRC32C/sequence/type/payload, write coalescing, idempotent replay, checkpointing, and AllocSim integration for atomic metadata operations."
tags: ["architecture", "journaling", "wal", "recovery", "metadata", "durability", "allocsim"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
---

# Metadata WAL / Journaling

The journal subsystem implements a write-ahead log (WAL) for metadata mutations in OIFS. Before any metadata change (`create_file`, `delete_file`, `mkdir`, inode updates, directory entry modifications, xattr changes, truncation) is applied to the filesystem image, it is first recorded as a checksummed transaction in a fixed-size circular ring buffer residing in the journal region on disk. On crash recovery, the journal replays all durable-but-unapplied transactions to restore a consistent state, eliminating the need for a full `fsck` scan.

## Design Overview

* **Backward compatibility** – The on-disk `SuperBlock` layout is unchanged; a journaled image is identified by geometry (`inode_table_block >= 3 + JOURNAL_RESERVED_BLOCKS` for legacy layouts, or the v3 layout formula) and a magic word in the journal header block. Non-journaled images behave exactly as before.
* **Idempotent redo** – Every `MetadataOp` encodes an absolute post-image write or an absolute bit-set operation. Replaying a transaction any number of times yields the same filesystem state, which makes the "write WAL first, then apply in place" approach safe even if a crash occurs during the in-place phase.
* **Torn-write detection** – Each transaction frame carries a CRC32C (Castagnoli) checksum over its header fields and payload, plus a trailing commit marker (`0xDEAD_BEEF`). A partially written frame fails verification and is ignored during recovery.
* **Zero new dependencies** – CRC32C is implemented in-crate with a compile-time generated table, keeping the code verifiable under model-checking tools like Kani/CBMC.
* **Mandatory journaling** – Every metadata mutation must go through the journal. Bypassing the journal leaves stale transactions in the ring; replay would overwrite newer changes with old post-images, causing silent data loss (observed when a zeroed inode post-image from a stalled `create` overwrote a later write's size and block pointers).
* **Epoch fencing** – A monotonic `master_epoch` is embedded in v2 frames (`WAL2` magic), allowing the filesystem to discard zombie transactions from a previous incarnation of the container without replaying them.

## On-Disk Layout

The journal region occupies the first `1 + JOURNAL_RING_BLOCKS` blocks of a journaled image (legacy layout at fixed blocks 3–35, v3 layout after the data bitmap):

| Block ID | Contents |
|----------|----------|
| 3 (legacy) / variable (v3) | Journal header block (contains 40-byte header state + padding to block size) |
| 4–35 (legacy) / following | Record ring (32 blocks = 128 KiB at 4 KiB block size) |

* `JOURNAL_HEADER_MAGIC = 0x4A52_4E4C` ("JRNL" in ASCII)
* `JOURNAL_FORMAT_VERSION = 1`
* `JOURNAL_RING_BLOCKS = 32`
* `JOURNAL_RESERVED_BLOCKS = 33` (1 header + 32 ring blocks)
* `JOURNAL_INODE_TABLE_BLOCK = 36` (first inode-table block in a legacy journaled image)

### Journal Header (40 bytes, little-endian)

| Offset | Size | Field | Description |
|--------|------|-------|-------------|
| 0 | 4 | magic | `JOURNAL_HEADER_MAGIC` |
| 4 | 4 | version | `JOURNAL_FORMAT_VERSION` |
| 8 | 4 | ring_blocks | `JOURNAL_RING_BLOCKS` |
| 12 | 8 | head | Byte offset of next append position within the record ring |
| 20 | 8 | tail | Byte offset of the oldest transaction still needing replay |
| 28 | 8 | tx_seq | Monotonically increasing transaction sequence number |
| 36 | 1 | cleanly_unmounted | `1` after a clean shutdown or successful recovery |
| 37–39 | 3 | reserved | Zero-filled |

The header lives at offset 0 of the journal header block; the remaining bytes of that block are padding.

```mermaid
flowchart LR
    subgraph "Journal Region (33 blocks = 128 KiB + header)"
        H["Header Block (40B state + padding)"]
        R["Ring Buffer (32 × 4 KiB = 128 KiB)"]
        H --> R
    end
    subgraph "Frame (legacy WALT, TX_MAGIC = 0x5741_4C54)"
        M1["magic: WALT (4B)"]
        S1["tx_seq (8B)"]
        L1["payload_len (4B)"]
        C1["crc32c (4B)"]
        P1["payload (MetadataOp sequence)"]
        K1["commit_marker: 0xDEAD_BEEF (4B)"]
    end
    subgraph "Frame (epoch-fenced WAL2, TX_MAGIC_V2 = 0x5741_4C32)"
        M2["magic: WAL2 (4B)"]
        S2["tx_seq (8B)"]
        E2["master_epoch (8B)"]
        L2["payload_len (4B)"]
        C2["crc32c (4B)"]
        P2["payload (MetadataOp sequence)"]
        K2["commit_marker: 0xDEAD_BEEF (4B)"]
    end
    R -->|contains| M1
    M1 --> S1 --> L1 --> C1 --> P1 --> K1
    R -.->|or| M2
    M2 --> S2 --> E2 --> L2 --> C2 --> P2 --> K2
```

## Transaction Frame Format

Two frame versions exist, distinguished by the magic word:

| Field | Legacy (`WALT`, `TX_MAGIC = 0x5741_4C54`) | Epoch-fenced (`WAL2`, `TX_MAGIC_V2 = 0x5741_4C32`) |
|-------|-------------------------------------------|-----------------------------------------------------|
| magic | 4 B | 4 B |
| tx_seq | 8 B | 8 B |
| master_epoch | — | 8 B |
| payload_len | 4 B | 4 B |
| crc32c | 4 B | 4 B |
| payload | * (serialized `MetadataOp` sequence) | * |
| commit_marker | 4 B (`0xDEAD_BEEF`) | 4 B (`0xDEAD_BEEF`) |

Header sizes: `TX_HEADER_LEN = 20` bytes (legacy), `TX_HEADER_V2_LEN = 28` bytes (epoch-fenced).

### CRC32C Coverage

The CRC32C (Castagnoli) covers exactly `tx_seq || payload_len || payload` (legacy) or `tx_seq || master_epoch || payload_len || payload` (v2). The magic word, the CRC field itself, and the commit marker are **excluded** so the checksum can be stored inline. Hardware acceleration (AArch64 CRC, x86 SSE4.2) is used when available, with a software fallback.

### Commit Marker

The 4-byte `0xDEAD_BEEF` trailer is written **after** the payload. A frame missing this marker (or with a corrupted one) is rejected during decode, detecting torn writes that stop before the trailer.

## Metadata Operation Types (`MetadataOp`)

Every variant is an *absolute post-image* assignment — never a relative delta — which is the property that makes redo replay safe and repeatable.

| Variant | Purpose | Payload |
|---------|---------|---------|
| `SetInodeBitmap { inode_id, allocated }` | Set/clear a single inode allocation bit | inode_id (u64), allocated (bool) |
| `SetDataBitmap { block_id, allocated }` | Set/clear a single data block allocation bit | block_id (u64), allocated (bool) |
| `SetDataBitmapRange { start_block, count, allocated }` | Set/clear a contiguous run of data bitmap bits | start_block (u64), count (u32), allocated (bool) |
| `WriteInode { inode_id, inode_bytes }` | Overwrite a complete 256-byte inode record | inode_id (u64), inode_bytes [256] |
| `WriteBlockSlice { block_id, offset, data }` | Overwrite a byte range inside a data block (directory entry updates, indirect pointer zeroing) | block_id (u64), offset (u32), data (Vec<u8>) |

### Encoded Wire Format

Each op begins with a 1-byte tag:

| Tag | Value | Op |
|-----|-------|-----|
| `OP_SET_INODE_BITMAP` | 1 | `inode_id (8) allocated (1)` |
| `OP_SET_DATA_BITMAP` | 2 | `block_id (8) allocated (1)` |
| `OP_WRITE_INODE` | 3 | `inode_id (8) inode_bytes (256)` |
| `OP_WRITE_BLOCK_SLICE` | 4 | `block_id (8) offset (4) len (4) data` |
| `OP_SET_DATA_BITMAP_RANGE` | 5 | `start_block (8) count (4) allocated (1)` |

## Write Coalescing (Frame Size Reduction)

Before a transaction is encoded into a frame, `coalesce_ops` merges redundant and adjacent operations, shrinking WAL frame sizes for multi-block operations by orders of magnitude:

1. **Inode bitmap ops** – Deduplicated by `inode_id` (last write wins).
2. **Data bitmap ops** – Resolved via a disjoint interval map (`BTreeMap`) implementing chronological last-write-wins. Adjacent/overlapping intervals of the same polarity are merged; the result emits all `allocated == false` runs first (frees), then all `allocated == true` runs (allocates), each maximally merged and ascending.
3. **Block slice ops** – Merged per `block_id`: overlapping and contiguous slices are combined in chronological order (latest write wins), so a 4 KiB zero-initialization of a freshly recycled indirect/directory block cleanly absorbs subsequent slot updates without losing trailing zeros.
4. **Inode post-images** – Deduplicated by `inode_id` (last write wins).

Two fast inline helpers avoid allocations during frame construction:

* `push_data_bitmap_op` – Extends the tail `SetDataBitmap`/`SetDataBitmapRange` in-place when the new span is adjacent and same-polarity.
* `push_block_slice_op` – Extends or overwrites the tail `WriteBlockSlice` when it targets the same block and is contiguous or contained.

A zero-allocation predicate `is_already_coalesced(ops)` allows the hot path to skip `coalesce_ops` entirely when the caller already produced canonical form.

## Idempotent Replay & Recovery

### Recovery Algorithm (`JournalRing::recover_with_min_epoch`)

1. **Snapshot** the journal region (header + ring) so the image can be mutated while iterating.
2. **Walk frames** from `tail` to `head` in ring order:
   * Decode and validate each frame (CRC32C, commit marker, structural integrity).
   * Sequence monotonicity is enforced: `tx_seq` must strictly increase modulo 2^63; frames ahead of the header's `tx_seq` or regressing are rejected.
   * Epoch fence: frames with `0 < master_epoch < min_epoch` are silently skipped (zombie frames from a previous container incarnation). Legacy frames (`master_epoch == 0`) always replay.
   * For each valid frame, invoke the `apply` callback for every op in order.
3. **Redo phase** – `apply_op_in_place` writes each op's post-image directly to the image bytes. Because every op is an absolute assignment, `apply(op); apply(op)` is indistinguishable from `apply(op)`.
4. **Flush replayed metadata** to stable storage **before** resetting the WAL header, so a crash immediately after recovery never drops replayed transactions.
5. **Tombstone** ring offset 0 (first `TX_HEADER_LEN` bytes zeroed) before resetting `head = tail = 0`, preventing a torn subsequent header update from resurrecting old frames at offset 0.
6. Persist a clean header with `cleanly_unmounted = true` and the final `tx_seq`.

### Idempotency Guarantees

* `SetInodeBitmap` / `SetDataBitmap` / `SetDataBitmapRange` – Bitwise OR/AND with a constant mask; reapplication is a no-op.
* `WriteInode` – Full 256-byte slot overwrite with identical bytes.
* `WriteBlockSlice` – Exact byte-range copy with identical bytes.

All `apply_op_in_place` variants are formally verified (Kani proofs) to be strictly idempotent and to reject out-of-range targets without mutating the image.

## Checkpointing (Advancing the Tail)

Checkpointing discards transactions that have already been applied in place, freeing ring space for new transactions. The tail only moves forward, never past head.

### `JournalRing::checkpoint()`

Sets `tail := head`, making `used()` zero. A subsequent `recover()` replays nothing. **Must only be called once the in-place bytes are durable** on disk; discarding a transaction that was committed but not yet applied would lose the only record of a half-finished mutation.

### `JournalRing::checkpoint_to(cursor)`

Advances `tail` to a specific frame boundary `cursor` (normally the `head` value captured **before** a flush began). Anything committed after that snapshot stays pending, because the flush that made `cursor` durable did not cover it. Distances are measured modulo the ring so a wrapped cursor compares correctly.

### `JournalRing::checkpoint_to_if_unwrapped(cursor, snapshot_tx_seq)`

ABA-safe variant for callers that cannot hold the write lock across their flush. Returns `true` if `tail` is safely updated at or past the snapshot boundary, or `false` if concurrent writes wrapped the ring past `snapshot_tx_seq` (leaving `tail` intact). Used by `maybe_checkpoint` and the group-commit drainer.

### Deferred Checkpointing (`maybe_checkpoint`)

Under **Strict** durability on a journaled image, every transaction's payload and WAL commit frame+header are synchronously flushed before the mutation returns, while in-place metadata blocks stay in the OS page cache and are flushed in one batch once the WAL ring reaches its **50% checkpoint watermark** (`used >= ring_bytes / 2`), or on explicit `flush()` / `Drop`. This is JBD2-style deferred in-place metadata checkpointing.

## AllocSim: Allocation Simulation for Atomic Metadata Transactions

The journaled create/write/truncate path must know every allocated block/inode ID **before** it touches the image, so the whole operation can be expressed as post-images and committed to the WAL first. `AllocSim` provides local simulation of block/inode allocation against copied bitmaps mirroring `SimpleBlockAllocator` semantics exactly (same hint handling, same "first free bit at or after hint" rule), enabling deterministic post-image construction before WAL commit.

```rust
pub(crate) struct AllocSim {
    inode_bitmap: Vec<u8>,           // copied eagerly
    data_bitmap: Option<Vec<u8>>,    // lazily materialized on first data block alloc/free
    sb: Option<SuperBlock>,
    data_start: u64,
    block_count: u64,
    usable_inodes: u64,
    pub(crate) free_inode_hint: u64,
    pub(crate) free_block_hint: u64,
    pub(crate) fresh_blocks: Vec<u64>,           // allocated blocks in order
    pub(crate) fresh_set: FxHashSet<u64>,        // for O(1) membership
    unzeroed_fresh: FxHashSet<u64>,              // fresh blocks needing zero-fill
    pointers: FxHashMap<(u64, usize), u64>,      // (parent_blk, entry_idx) -> child_blk
    touched_indirects: FxHashSet<u64>,           // indirect blocks allocated/modified
}
```

### Two Construction Paths

* `AllocSim::new(guard, inode_hint, block_hint)` – Copies both inode and data bitmaps. Used by `create_file`, `mkdir`, `create_symlink`, etc., where new inodes are allocated.
* `AllocSim::new_data_only(guard, inode_hint, block_hint)` – **Avoids the inode bitmap copy entirely** and defers the data bitmap copy until the first block allocation or free. Used by `write_data_journaled`, `commit_prepared_chunked_write`, `truncate_chunked_64k`, `create_entry_journaled` (pure data-only transactions).

### Allocation Methods

* `alloc_inode()` – Mirrors `SimpleBlockAllocator::allocate_bounded` with the same hint advancement.
* `free_inode(inode_id)` – Mirrors `SimpleBlockAllocator::free` with hint retreat.
* `sim_get_or_alloc_block_coalesced(...)` – Gets or allocates a data block for a logical index, recording `SetDataBitmap` ops for fresh allocations and `WriteBlockSlice` ops for indirect pointer updates.
* `sim_set_logical_chunk_entry(...)` – Handles seekable 64 KiB chunk entries (direct/indirect/triple) for `WritePlan::FullOverwrite` and `Recompress`.

### Pointer & Indirect Block Tracking

During simulation, every indirect pointer modification is recorded in `pointers` and the containing indirect block is added to `touched_indirects`. At transaction commit, `seal_sim_indirect_blocks` emits `WriteBlockSlice` ops that zero stale entries and write fresh pointers, ensuring the on-disk indirect blocks exactly match the simulated state. Fresh blocks whose slack bytes haven't been zeroed are tracked in `unzeroed_fresh` so the first partial write can zero the prefix/suffix without an extra read.

## DiskManager Integration: Commit, Apply, Recover, Checkpoint

### `commit_journal_tx` — Central Commit Point

Handles two durability paths:

1. **Strict (synchronous, two-barrier)** – Stages the frame (+ optional zeroed wrap pad) into the ring **first** and flushes it to stable storage **BEFORE** updating Block 0 header `head`, so a torn or reordered power-loss write can never advance `head` ahead of unpersisted frames. Then commits Block 0 header `head` and issues a second durable barrier.
2. **Non-Strict / Group-Commit (deferred barrier)** – Single-write append fast path without intermediate synchronous sync barriers. If the ring would overflow, a flush + checkpoint is forced first.

### `apply_journal_ops` — Shared Redo Path

Applies ops directly to the image and refreshes invalidated caches:
* Inode writes (`WriteInode`, `SetInodeBitmap` with `allocated: false`) invalidate payload caches and bump the inode generation counter (detects stale cached inodes after recovery).

Used by both **commit-time apply** (after `commit_journal_tx` returns) and **mount-time recovery** (inside `recover_journal`).

### `recover_journal` — Mount-Time Recovery

Runs during `open` before publishing the manager:
1. Snapshots the journal region.
2. Replays via `recover_with_min_epoch(min_valid_epoch)` (epoch fence discards zombie frames).
3. Applies ops via `apply_journal_ops`.
4. Flushes replayed metadata to disk.
5. Tombstones ring offset 0, resets the ring, records clean shutdown.

### `maybe_checkpoint` — Deferred Checkpointing

Driven after each journaled mutation under **Strict** mode. When the ring reaches 50% full, it:
1. Flushes the entire image (`backing.flush()`).
2. Checkpoints the journal (`checkpoint_journal` → advances `tail` to `head`).
3. Flushes the journal header block.

## Durability Modes & Ordering

| Mode | Journal Frame Flush | In-Place Metadata Flush | Data Payload Flush |
|------|---------------------|------------------------|-------------------|
| `Strict` | Synchronous (two barriers) | Deferred (50% watermark or explicit) | Before frame commit (caller-ordered) |
| `Lazy` | Batched (group commit) | Batched | Before frame commit (caller-ordered) |
| `RangeAsync` | Async ranges | Async ranges | Async ranges |
| `LegacyWholeMmapAsync` | `msync(MS_ASYNC)` | `msync(MS_ASYNC)` | `msync(MS_ASYNC)` |

**Payload ordering invariant** (metadata journal, not data journal): The caller writes data blocks **first** (via `stage_payload_write` which writes directly to the image), then flushes those blocks, **then** commits the metadata transaction. Recovery never exposes an allocated-but-empty block because the bitmap bit is only set in the WAL frame that is committed after the data is durable.

## Related Pages

* [Block Allocation](../architecture/block_allocation.md) — SimpleBlockAllocator semantics mirrored by AllocSim
* [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) — Durability modes, flush paths, fencing
* [Integrity Checking (fsck)](../architecture/integrity_checking_fsck.md) — Recovery vs. full scan
* [Basic Operations Workflows](../workflows/basic_operations.md) — End-to-end journaled create/write/delete flows
