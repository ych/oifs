---
type: "Reference"
title: "Metadata WAL / Journaling"
description: "Write-ahead log for metadata mutations: 33-block circular WAL (1 header + 128 KiB ring), frame format with CRC32C/sequence/type/payload, write coalescing, idempotent replay, checkpointing, and AllocSim integration for atomic metadata operations."
tags: ["architecture", "journaling", "wal", "recovery", "metadata", "durability", "allocsim"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-19T13:40:22.687Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-19T13:40:22.687Z" }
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
| **Header Total** | **20 B** | **28 B** |
| payload | variable | variable |
| commit_marker | 4 B (`0xDEAD_BEEF`) | 4 B (`0xDEAD_BEEF`) |

The CRC32C covers different header regions depending on the frame version:
- **Legacy (`WALT`)**: CRC32C over `tx_seq || payload_len || payload`
- **Epoch-fenced (`WAL2`)**: CRC32C over `tx_seq || master_epoch || payload_len || payload`

The trailing commit marker (`0xDEAD_BEEF`) is written only after the payload is fully written, providing an additional torn-write detection signal.

```mermaid
sequenceDiagram
    participant App as "Application"
    participant J as "JournalRing"
    participant Disk as "Disk Image"
    Note over App,Disk: Transaction Commit (Strict Mode)
    App->>J: stage ops (AllocSim)
    App->>J: encode_frame_with_epoch(tx_seq, epoch, ops)
    J->>Disk: append frame to ring (pwrite)
    J->>Disk: msync frame + wrap-pad (barrier #1)
    J->>Disk: persist header (head update)
    J->>Disk: msync header (barrier #2)
    App->>J: apply_journal_ops (in-place)
    Note over App,Disk: Later (deferred checkpoint)
    App->>J: checkpoint_to(head)
    J->>Disk: msync tail update
```

## Metadata Operations

Every `MetadataOp` is an absolute post-image assignment, never a relative delta. This is the property that makes redo replay safe and repeatable.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 25: ...64 inode_id [256]u8 inode_bytes Expecting 'BLOCK_STOP', 'ATTRIBUTE_WORD', 'ATTRIBUTE_KEY', 'COMMENT', got '[' -->
```text
erDiagram
    MetadataOp {
        u8 tag "discriminant"
    }
    SetInodeBitmap }|--|| MetadataOp : "tag=1"
    SetDataBitmap }|--|| MetadataOp : "tag=2"
    WriteInode }|--|| MetadataOp : "tag=3"
    WriteBlockSlice }|--|| MetadataOp : "tag=4"
    SetDataBitmapRange }|--|| MetadataOp : "tag=5"

    SetInodeBitmap {
        u64 inode_id
        bool allocated
    }
    SetDataBitmap {
        u64 block_id
        bool allocated
    }
    SetDataBitmapRange {
        u64 start_block
        u32 count
        bool allocated
    }
    WriteInode {
        u64 inode_id
        [256]u8 inode_bytes
    }
    WriteBlockSlice {
        u64 block_id
        u32 offset
        bytes data
    }
```

**Variants:**
1. **`SetInodeBitmap`** – set/clear allocation bit for an inode ID
2. **`SetDataBitmap`** – set/clear allocation bit for a data block
3. **`SetDataBitmapRange`** – set/clear a contiguous run of data bitmap bits
4. **`WriteInode`** – overwrite the full 256-byte inode record
5. **`WriteBlockSlice`** – overwrite a byte range inside a data block (directory entry updates, indirect pointer modifications)

## Write Coalescing

To reduce WAL frame size, adjacent and overlapping operations are merged before encoding:

* **Data bitmap ops** – contiguous `SetDataBitmap` of the same polarity become `SetDataBitmapRange`; overlapping/adjacent ranges are merged via a disjoint interval map (`coalesce_data_bitmap_intervals_into`), with `allocated=false` runs emitted before `allocated=true` runs.
* **Block slice ops** – overlapping or contiguous `WriteBlockSlice` on the same block are merged into a single slice (latest write wins for overlaps, preserving trailing zeros).
* **Inode ops** – multiple `WriteInode` for the same inode keep only the last.
* **Inode bitmap ops** – appended in order, no coalescing (rarely consecutive).

The `is_already_coalesced` fast path avoids re-allocating when the op list is already canonical.

## Journal Ring (`JournalRing`)

The `JournalRing` manages the circular record buffer inside the journal region:

* **State** – `head` (next write offset), `tail` (oldest un-checkpointed), `tx_seq`, `cleanly_unmounted`.
* **Append** – `append`, `try_append_without_overwrite`, `try_append_staged_without_overwrite`, `append_staged`. Frames are written contiguously; if a frame would cross the ring boundary, the cursor wraps to 0 and the tail region is zeroed (tombstone). If uncheckpointed transactions would be overwritten, `tail` advances (safe because replay is idempotent).
* **Persist** – `persist()` writes the 40-byte header to the journal header block.
* **Recovery** – `recover()` and `recover_with_min_epoch()` walk frames from `tail` to `head`, validating magic, length, CRC, commit marker, and sequence monotonicity. Invalid frames stop replay; valid ops are applied in order via `apply_op_in_place`. After replay, the ring is zeroed at offset 0 (anti-resurrection tombstone), `head=tail=0`, `cleanly_unmounted=true`.
* **Checkpointing** – `checkpoint()` sets `tail=head`. `checkpoint_to(cursor)` advances `tail` forward toward a previously snapped `head`. `checkpoint_to_if_unwrapped` uses `tx_seq` to detect ring-wrap ABA races when locks are dropped across a flush.
* **Epoch filtering** – `recover_with_min_epoch(min_epoch)` silently discards frames where `0 < frame.master_epoch < min_epoch` (zombie transactions from a previous container incarnation), while always replaying legacy frames (`master_epoch == 0`).

## Crash Recovery Flow

```mermaid
stateDiagram-v2
    [*] --> Mount
    Mount --> OpenJournal : open image
    OpenJournal --> ScanFrames : decode tail..head
    ScanFrames --> ValidateFrame : read frame
    ValidateFrame --> ApplyOps : CRC+marker+seq OK
    ValidateFrame --> StopReplay : corrupt / torn / seq regression
    ApplyOps --> NextFrame : idempotent apply_op_in_place
    NextFrame --> ScanFrames : cursor < head
    StopReplay --> ResetRing : zero offset 0, head=tail=0
    ResetRing --> MarkClean : cleanly_unmounted=true
    MarkClean --> Ready : image consistent
```

1. **Mount** – `DiskManager::open` attaches to the journal region.
2. **Scan** – `JournalRing::recover` walks from `tail` to `head`.
3. **Validate** – Each frame is checked for magic, payload length, CRC32C, commit marker, and monotonic `tx_seq`.
4. **Replay** – Valid frames' ops are applied via `apply_op_in_place` (absolute post-image writes).
5. **Stop** – First invalid frame halts replay; everything before it is durable.
6. **Reset** – Ring is zeroed at offset 0, header reset to `head=tail=0`, `cleanly_unmounted=true`.

## Durability Modes

Four `DurabilityMode` variants control the sync barriers around commit and checkpoint:

| Mode | Commit Barrier | Checkpoint Barrier | Trade-off |
|------|----------------|-------------------|-----------|
| **`Lazy`** (default) | None (page cache) | `flush()` / `Drop` / OS writeback | Max throughput; process-crash safe |
| **`RangeAsync`** | None | `msync(MS_ASYNC)` of dirty ranges | Low latency, proactive background writeback |
| **`Strict`** | **Two-phase**: frame + wrap-pad msync, then header msync | `flush()` of in-place metadata + tail header msync | Immediate power-loss durability |
| **`LegacyWholeMmapAsync`** | Full-file `msync(MS_ASYNC)` | Full-file `msync(MS_ASYNC)` | Legacy compatibility |

**Strict mode detail** – To survive power loss without reordering, commit is two barriers:
1. **Frame barrier** – Stage frame (and wrap-pad zeros) into ring, `msync` *only* those bytes.
2. **Header barrier** – Update `head` in header block, `msync` header.
A crash after barrier 1 but before barrier 2 leaves the frame unreferenced (head unchanged); recovery ignores it. A crash after barrier 2 sees the frame and replays it.

**Deferred checkpointing (Strict)** – After `apply_journal_ops`, in-place metadata stays in page cache. `maybe_checkpoint` advances `tail` only when ring utilization crosses ~50% (`JOURNAL_CHECKPOINT_WATERMARK = 16` blocks). The checkpoint flushes in-place metadata, sets `tail=head`, and persists the header. This is safe because the WAL still holds every transaction since the last checkpoint and replay is idempotent.

**Group commit (Strict + `is_strict_sync_deferred`)** – Multiple transactions batch their commit barriers: individual `commit_journal_tx` calls skip the final `flush_range`, and a background drainer (`StrictSyncDrainTask`) issues a unified `flush()` before completing the batch. WAL-before-data ordering is preserved while amortizing `msync` cost.

## Allocation Staging (`AllocSim`)

`AllocSim` simulates block/inode allocation against copied bitmaps *before* any live mutation, mirroring `SimpleBlockAllocator` semantics exactly (same hint handling, first-free-bit rule). This lets the journaled create path build deterministic post-images for the WAL:

* `AllocSim::new` – copies both inode and data bitmaps (full mutation paths: `create_file`, `mkdir`).
* `AllocSim::new_data_only` – avoids inode bitmap copy; lazily materializes data bitmap on first allocation/free (data-only paths: `write_data`, `truncate`, `rename`).
* Predicted IDs (`alloc_inode`, `alloc_block`, `alloc_contiguous`) match what the real allocator would hand out, so the WAL can record `SetInodeBitmap` / `SetDataBitmap` post-images directly.
* Fresh block tracking (`fresh_blocks`, `fresh_set`, `unzeroed_fresh`) enables zero-initialization only when a recycled dirty block is used, avoiding 4 KiB zero writes for virgin blocks.
* Indirect block CRC32C sealing (`seal_indirect_blocks_in_ops`, `seal_sim_indirect_blocks`) embeds the `OIND` + CRC32C trailer atomically inside the WAL frame when `FEATURE_INCOMPAT_METADATA_CRC` is active, ensuring replayed indirect blocks are always checksum-valid.

## Checkpointing and Ring Management

* **Checkpoint invariant** – `tail` only advances forward toward `head` (modulo ring). `checkpoint_to(cursor)` accepts `cursor` only when `dist_to_head(cursor) <= dist_to_head(tail)`, guaranteeing `tail` never overtakes `head`.
* **Wrap handling** – When appending wraps `head` to 0, `tail` is also wrapped to 0 *only if* the ring was empty or the wrapped frame would overwrite `tail`. Pre-wrap `tail` is preserved when post-wrap writes stay below it.
* **ABA protection** – `checkpoint_to_if_unwrapped(cursor, snapshot_tx_seq)` verifies no concurrent write wrapped the ring past the snapshot by scanning for the exact frame boundary at `snapshot_tx_seq`.

## Error Handling

`JournalError` variants capture all failure modes:

| Variant | Condition |
|---------|-----------|
| `BadMagic` | Journal header magic mismatch |
| `RegionTooSmall` | Journal region smaller than `1 + JOURNAL_RING_BLOCKS` blocks |
| `TransactionTooLarge` | Single transaction exceeds ring capacity |
| `CorruptFrame` | Frame fails CRC/structural validation (torn write or corruption) |
| `BlockOutOfRange` | Metadata op targets block outside image bounds |

`decode_frame` returns `None` (not an error) for invalid frames, allowing the recovery loop to stop cleanly at the first corruption.

## Integration with DiskManager

* **`commit_journal_tx`** – Central commit point. In Strict mode, stages frame → frame barrier → header barrier. In other modes, appends and relies on `flush()`/`flush_async()` for durability.
* **`apply_journal_ops`** – Shared redo path used both at commit-time (after WAL commit) and mount-time recovery. Invalidates inode caches and bumps generation for modified inodes.
* **`recover_journal`** – Runs during `DiskManager::open` before publishing the manager. Snapshots region, replays, flushes, resets header.
* **`maybe_checkpoint`** – Called after each journaled mutation in Strict mode; triggers deferred checkpoint when ring utilization ≥ 50%.
* **`sync_journal_region`** – Flushes the entire journal region (header + ring) during user-driven `flush()`/`flush_async()`, preserving WAL-before-data ordering.

## Verification

* **Kani proofs** – CRC32C single-bit-flip detection, ring cursor arithmetic, checkpoint invariants, `MetadataOp` idempotence, coalescing equivalence, epoch-fencing logic, frame decode/encode round-trips.
* **Integration tests** – `tests/journal_test.rs` (frame round-trip, wrap recovery, torn detection, idempotent apply), `tests/rename_test.rs` (WAL-atomic rename), `tests/read_only_mode_test.rs` (read-only rejects dirty journal), `tests/auto_defrag_test.rs` (COW defragmentation with journal).

## Related Pages

- [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) – durability modes, flush paths, `DiskManagerInner`
- [Rename and Atomic Ops](../architecture/rename_and_atomic_ops.md) – WAL-atomic rename, two-phase commit
- [Basic Operations](../workflows/basic_operations.md) – create/write/delete/mkdir through the journal
