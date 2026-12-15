---
type: "Reference"
title: "Metadata WAL & Journaling"
description: "Write-ahead log for metadata mutations: ring buffer layout, CRC32C frames, idempotent redo replay, recovery, checkpointing, and durability modes."
tags: ["architecture", "journaling", "wal", "recovery", "metadata", "durability"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

# Metadata WAL & Journaling

The journal subsystem implements a write-ahead log (WAL) for metadata mutations in OIFS. Before any metadata change (e.g., `create_file`, `delete_file`, `mkdir`, inode updates) is applied to the filesystem image, it is first recorded as a checksummed transaction in a fixed-size circular ring buffer residing in the journal region on disk. On crash recovery, the journal replays all durable-but-unapplied transactions to restore a consistent state, eliminating the need for a full `fsck` scan.

## Design Overview

* **Backward compatibility** – The on-disk `SuperBlock` layout is unchanged; a journaled image is identified by geometry (`inode_table_block >= 3 + JOURNAL_RESERVED_BLOCKS` for legacy layouts, or the v3 layout formula) and a magic word in the journal header block. Non-journaled images behave exactly as before.
* **Idempotent redo** – Every `MetadataOp` encodes an absolute post-image write or an absolute bit-set operation. Replaying a transaction any number of times yields the same filesystem state, which makes the "write WAL first, then apply in place" approach safe even if a crash occurs during the in-place phase.
* **Torn-write detection** – Each transaction frame carries a CRC32C (Castagnoli) checksum over its header fields and payload, plus a trailing commit marker (`0xDEAD_BEEF`). A partially written frame fails verification and is ignored during recovery.
* **Zero new dependencies** – CRC32C is implemented in-crate with a compile-time generated table, keeping the code verifiable under model-checking tools like Kani/CBMC.
* **Mandatory journaling** – Every metadata mutation must go through the journal. Bypassing the journal leaves stale transactions in the ring; replay would overwrite newer changes with old post-images, causing silent data loss (observed when a zeroed inode post-image from a stalled `create` overwrote a later write's size and block pointers).

## On-Disk Layout

The journal region occupies the first `1 + JOURNAL_RING_BLOCKS` blocks of a journaled image (legacy layout at fixed blocks 3–35, v3 layout after the data bitmap):

| Block ID | Contents                          |
|----------|-----------------------------------|
| 3 (legacy) / variable (v3) | Journal header block (contains 40-byte header state + padding to block size) |
| 4–35 (legacy) / following | Record ring (32 blocks = 128 KiB at 4 KiB block size) |

* `JOURNAL_HEADER_MAGIC = 0x4A52_4E4C` ("JRNL" in ASCII)
* `JOURNAL_FORMAT_VERSION = 1`
* `JOURNAL_RING_BLOCKS = 32`
* `JOURNAL_RESERVED_BLOCKS = 33` (1 header + 32 ring blocks)
* `JOURNAL_INODE_TABLE_BLOCK = 36` (first inode-table block in a legacy journaled image)

### Journal Header (40 bytes, little-endian)

| Offset | Size | Field               | Description |
|--------|------|---------------------|-------------|
| 0      | 4    | magic               | `JOURNAL_HEADER_MAGIC` |
| 4      | 4    | version             | `JOURNAL_FORMAT_VERSION` |
| 8      | 4    | ring_blocks         | `JOURNAL_RING_BLOCKS` |
| 12     | 8    | head                | Byte offset of next append position within the record ring |
| 20     | 8    | tail                | Byte offset of the oldest transaction still needing replay |
| 28     | 8    | tx_seq              | Monotonically increasing transaction sequence number |
| 36     | 1    | cleanly_unmounted   | `1` after a clean shutdown or successful recovery |
| 37–39  | 3    | reserved            | Zero-filled |

The header lives at offset 0 of the journal header block; the remaining bytes of that block are padding.

```mermaid
flowchart LR
    subgraph "Journal Region"
        H["Header Block (40B state + padding)"]
        R["Ring Buffer (32 × 4 KiB)"]
        H --> R
    end
    subgraph "Frame (legacy WALT)"
        M1["magic: WALT (4B)"]
        S1["tx_seq (8B)"]
        L1["payload_len (4B)"]
        C1["crc32c (4B)"]
        P1["payload"]
        K1["commit_marker: 0xDEAD_BEEF (4B)"]
    end
    subgraph "Frame (epoch-fenced WAL2)"
        M2["magic: WAL2 (4B)"]
        S2["tx_seq (8B)"]
        E2["master_epoch (8B)"]
        L2["payload_len (4B)"]
        C2["crc32c (4B)"]
        P2["payload"]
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

* **Header size**: 20 bytes (legacy) or 28 bytes (epoch-fenced).
* **CRC coverage**: `tx_seq || payload_len || payload` (legacy) or `tx_seq || master_epoch || payload_len || payload` (epoch-fenced). The magic and commit marker are **not** covered, allowing the checksum to be stored inline.
* **Commit marker**: Written **after** the payload. A torn write that truncates before the marker causes the frame to fail validation during recovery.

## Metadata Operations

Every `MetadataOp` variant is an absolute post-image assignment, never a relative delta. This is the property that makes redo replay safe and repeatable.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 3: ... +SetInodeBitmap { inode_id: u64, all Expecting 'STRUCT_STOP', 'MEMBER', got 'OPEN_IN_STRUCT' -->
```text
classDiagram
    class MetadataOp {
        +SetInodeBitmap { inode_id: u64, allocated: bool }
        +SetDataBitmap { block_id: u64, allocated: bool }
        +SetDataBitmapRange { start_block: u64, count: u32, allocated: bool }
        +WriteInode { inode_id: u64, inode_bytes: [u8; 256] }
        +WriteBlockSlice { block_id: u64, offset: u32, data: Vec<u8> }
    }
```

* **SetInodeBitmap** – Set or clear the allocation bit for an inode in the inode bitmap.
* **SetDataBitmap** / **SetDataBitmapRange** – Set or clear one or a contiguous run of bits in the data bitmap.
* **WriteInode** – Overwrite the complete 256-byte inode record.
* **WriteBlockSlice** – Overwrite a byte range inside a data block (e.g., directory entry updates).

### Operation Coalescing

Before encoding, `coalesce_ops` merges adjacent operations of the same type:
* Adjacent `SetDataBitmap`/`SetDataBitmapRange` of the same polarity are merged into maximal `SetDataBitmapRange` runs (all frees first, then all allocs).
* Contiguous or overlapping `WriteBlockSlice` on the same block are merged into a single span (latest write wins for overlapping ranges).
* `WriteInode` for the same inode keeps only the last post-image.
* `SetInodeBitmap` ops are kept as-is (no merging needed).

The fast predicate `is_already_coalesced` avoids the `BTreeMap` allocation when the list is already canonical.

## CRC32C (Castagnoli)

CRC32C is implemented in-crate with a `const fn` 256-entry lookup table (reflected polynomial `0x82F6_3B78`). On `aarch64` with `crc` feature and on `x86_64` with `sse4.2`, hardware accelerated variants are selected at runtime. The algorithm matches the standard Castagnoli test vectors and the hardware `crc32c` instruction.

```rust
pub fn crc32c(data: &[u8]) -> u32
fn crc_frame_checksum(tx_seq: u64, payload_len: u32, payload: &[u8]) -> u32
fn crc_frame_checksum_v2(tx_seq: u64, master_epoch: u64, payload_len: u32, payload: &[u8]) -> u32
```

The checksum is computed over the exact byte sequence a torn write can corrupt, without allocating a temporary buffer.

## Core Abstractions

### `JournalState`

Persisted in the journal header block, tracks the ring buffer pointers and hygiene flag:
* `head` – next write offset (monotonic, wraps modulo ring size)
* `tail` – oldest un-checkpointed transaction offset
* `tx_seq` – latest transaction sequence number
* `cleanly_unmounted` – set after a clean unmount or successful recovery

Methods: `encode() -> [u8; 40]`, `decode(&[u8]) -> Option<Self>`.

### `JournalRing<'a>`

A view over the journal region of a memory-mapped or file-backed image. The region layout is `[header block][record ring of JOURNAL_RING_BLOCKS blocks]`. The ring uses absolute byte cursors that wrap modulo the ring size; frames are never split across the wrap point.

**Key methods:**
| Method | Purpose |
|--------|---------|
| `open(region, block_size)` | Attach to existing journal region, validating header |
| `create(region, block_size)` | Format region as fresh empty journal |
| `set_master_epoch(epoch)` | Attach epoch to subsequently appended frames |
| `append(ops)` | Append transaction, overwriting oldest if needed |
| `try_append_without_overwrite(ops)` | Append only if it would not clobber uncheckpointed transactions |
| `append_staged(ops)` / `try_append_staged_without_overwrite(ops)` | Stage frame + optional wrap-pad zeroing without persisting header yet (used by Strict mode for ordered barriers) |
| `persist()` | Write current state back into header block |
| `recover(apply)` / `recover_with_min_epoch(min_epoch, apply)` | Replay valid frames from tail to head, then reset ring |
| `checkpoint()` / `checkpoint_to(cursor)` / `checkpoint_to_if_unwrapped(cursor, snapshot_tx_seq)` | Advance `tail` to discard already-applied transactions |
| `mark_clean_shutdown()` | Tombstone ring[0], reset head/tail=0, cleanly_unmounted=true |
| `pending_transactions()` | Count valid frames between tail and head |
| `journal_byte_ranges(start_block)` | Absolute image offsets for `msync` |

### `AllocSim`

Used during the staging phase (before committing a journal transaction) to simulate allocations against **copied** bitmap mirrors, avoiding mutations to the live image. This ensures the mutation can be rolled back if the journal commit fails, and guarantees the post-images written into the WAL are the final post-images that will be applied in place.

```rust
struct AllocSim {
    inode_bitmap: BitmapMut,  // copied mirror
    data_bitmap: BitmapMut,   // copied mirror
    free_inode_hint: u64,
    free_block_hint: u64,
    fresh_blocks: Vec<u64>,   // blocks allocated during this simulation
}
```

`AllocSim::alloc_block` and `AllocSim::alloc_inode` allocate from the mirrors; on commit, the recorded `MetadataOp` bit-sets exactly match the simulated choices.

## Write-Ahead Logging Protocol

The journaled mutation follows five phases:

```mermaid
sequenceDiagram
    participant App as Application
    participant Sim as AllocSim
    participant J as JournalRing
    participant Disk as ImageBacking
    participant Cache as Page Cache

    App->>Sim: Stage metadata ops (simulate allocations)
    Sim-->>App: ops + post-images
    App->>J: encode_frame_with_epoch (coalesce + CRC32C)
    App->>J: append_staged (write frame + wrap pad to ring)
    App->>Disk: flush_writeback (durable barrier #1: frame on stable storage)
    App->>J: persist header (advance head)
    App->>Disk: flush_writeback (durable barrier #2: header on stable storage)
    App->>Cache: apply_op_in_place (in-place metadata writes)
    App->>Disk: sync_mutation_ranges (durable in-place, Strict only)
    App->>J: checkpoint_to(cursor) (advance tail)
```

1. **Stage** – `AllocSim` simulates allocations against copied bitmaps, producing the list of `MetadataOp` and their post-images.
2. **Encode** – `coalesce_ops` merges adjacent ops; `encode_frame_with_epoch` builds the frame with CRC32C and commit marker.
3. **Append & Persist** – Frame is written into the ring (with zero-padding on wrap). Durability mode determines flush ordering:
   * **Strict**: Frame + wrap-pad are flushed **before** the header `head` advances (two synchronous barriers). This guarantees a torn power-loss write can never advance `head` past unpersisted frames.
   * **Lazy / RangeAsync / LegacyWholeMmapAsync**: Single `flush_writeback` after frame+header; no intermediate barriers.
4. **Apply in place** – `apply_op_in_place` performs absolute post-image writes to the image (bitmaps, inodes, block slices). Idempotent: re-applying yields the same state.
5. **Checkpoint** – Once in-place writes are durable (under Strict, after `sync_mutation_ranges`), `checkpoint_to` advances `tail` to reclaim ring space. Under non-Strict modes, the ring is retained and mount-time recovery replays it.

### Strict Mode Barrier Ordering

```mermaid
flowchart TD
    A[Frame written to ring] --> B[flush_writeback frame + wrap_pad]
    B --> C[Header head updated]
    C --> D[flush_writeback header block]
    D --> E[apply_op_in_place]
    E --> F[sync_mutation_ranges metadata blocks]
    F --> G[checkpoint_to advance tail]
    G --> H[flush header]
```

This ordering ensures:
* If crash **before** barrier B: frame not durable, header unchanged → recovery ignores frame.
* If crash **after** B, **before** D: frame durable, header unchanged → recovery replays frame.
* If crash **after** D: frame + header durable → recovery replays frame, then checkpoint discards it once in-place is durable.

## Crash Recovery

`recover_journal` (in `disk.rs`) runs at mount time **before** the `DiskManager` handle is published, so no caller can observe a filesystem mid-replay.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 10: ...-> I[Tombstone ring[0]] I -> J[Res Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'SQS' -->
```text
flowchart TD
    A[Mount: detect journaled layout] --> B[Snapshot journal region]
    B --> C[Decode & validate frames tail->head]
    C --> D{Frame valid?}
    D -- Yes --> E[Collect ops]
    D -- No --> F[Stop replay]
    E --> C
    F --> G[Redo ops against live image]
    G --> H[Flush replayed metadata]
    H --> I[Tombstone ring[0]]
    I --> J[Reset head=0, tail=0, cleanly_unmounted=true]
    J --> K[Persist header]
```

* **Frame validation**: Checks magic (`WALT` or `WAL2`), payload length bounds, CRC32C, and commit marker (`0xDEAD_BEEF`). Stops at the **first** invalid frame.
* **Epoch fencing**: Frames with `0 < master_epoch < min_valid_epoch` (the epoch of the previous mount's master fencing slot) are silently skipped ("zombie" frames from a fenced-out master). Legacy frames (`master_epoch == 0`) always replay.
* **Idempotent redo**: Collected ops are applied via `apply_op_in_place` against the live image. `apply_op_in_place` performs bounds-checked absolute post-image writes.
* **Post-replay flush**: Replayed metadata is flushed to stable storage **before** resetting the WAL header, so a crash immediately after recovery never drops replayed transactions.
* **Clean shutdown marker**: After recovery, the header is reset with `cleanly_unmounted = true`, allowing the next mount to distinguish clean from crashed without a ring scan.

## Checkpointing

Checkpointing discards transactions that have already been applied in place, freeing the ring for new transactions.

* **`checkpoint()`** – Sets `tail := head`. Must only be called once the in-place bytes are durable.
* **`checkpoint_to(cursor)`** – Advances `tail` to a previously snapshotted `head` value (frame boundary). The tail only moves forward and never past `head`.
* **`checkpoint_to_if_unwrapped(cursor, snapshot_tx_seq)`** – ABA-safe variant: verifies the ring hasn't wrapped past `snapshot_tx_seq` before advancing `tail`. Used when the write lock is dropped across a flush.

### Deferred Checkpointing (Strict Mode)

Under `DurabilityMode::Strict`, every transaction's WAL frame+header are synchronously flushed before the mutation returns, while in-place metadata blocks stay in the OS page cache. `maybe_checkpoint` runs after each journaled mutation:
* If `used >= ring_bytes / 2` (50% watermark), flush all in-place metadata (`backing.flush()`), then `checkpoint_journal` (advances `tail`, persists header, flushes header).
* Also triggered on explicit `DiskManager::flush()` and on `Drop`.

Under `Lazy`, `RangeAsync`, `LegacyWholeMmapAsync`, the ring is never proactively checkpointed; mount-time recovery replays the ring. This is safe because the ring overwrites oldest-first, so a long-running Master never grows the journal without bound.

## Durability Modes

| Mode | Flush Behavior | Checkpointing | Use Case |
|------|----------------|---------------|----------|
| `Lazy` (default) | No per-mutation `msync`. Changes visible to all processes immediately; survive process crashes. Machine power-loss durability only on explicit `flush()` or periodic kernel writeback. | None (mount-time recovery) | High-throughput bulk loads |
| `RangeAsync` | `msync(MS_ASYNC)` on modified byte ranges per mutation. Schedules dirty pages for early writeback. | None (mount-time recovery) | Lower latency than Lazy, better durability |
| `Strict` | `msync(MS_SYNC)` on frame, header, and mutated metadata ranges per mutation. Data reaches physical storage before return. | Deferred at 50% watermark, on `flush()`, on `Drop` | Strongest durability |
| `LegacyWholeMmapAsync` | `msync(MS_ASYNC)` on entire mapping per mutation (legacy behavior). | None | Compatibility |

`DiskManager::set_durability_mode` and `with_durability_mode` allow changing the mode at runtime.

## DiskManager Integration

* **`commit_journal_tx`** – Central commit point. Handles Strict-mode overwrite logic (if ring full: flush, checkpoint, retry), encodes frame, appends with correct barrier ordering, and returns once the transaction is durable.
* **`apply_journal_ops`** – Shared redo path for both commit-time apply and mount-time recovery. Validates all ops, then applies in place. Under `FileIo`, coalesces adjacent bitmap and payload writes to reduce I/O.
* **`recover_journal`** – Runs during `DiskManager::open` before publishing the manager. Snapshots region, replays with `recover_with_min_epoch`, flushes replayed metadata, resets header.
* **`maybe_checkpoint`** – Drives deferred checkpointing after each journaled mutation under `Strict`.
* **`sync_journal_region`** – Flushes the entire journal region (header + ring) during `DiskManager::flush()`/`flush_async()` to preserve ordering for transactions that skipped their own barriers.

## Invariants & Failure Semantics

* **No partial frame visibility**: A frame is either fully durable (frame + header) or not at all. The commit marker and CRC ensure torn frames are rejected.
* **Idempotent redo**: `apply(op); apply(op)` ≡ `apply(op)`. Recovery can safely replay any prefix of the durable log.
* **Ring overwrite safety**: `append` advances `tail` past overwritten frames only when `allow_overwrite=true`. Because replay is idempotent, discarding an uncheckpointed frame is safe **iff** the newer frame that overwrote it is durable and will be replayed.
* **ABA prevention**: `checkpoint_to_if_unwrapped` uses the `tx_seq` snapshot to ensure the ring hasn't wrapped between the `head` snapshot and the checkpoint.
* **Epoch fencing**: A new master epoch at mount time causes old fenced frames (`0 < frame.master_epoch < min_epoch`) to be skipped, preventing a fenced-out master's stale transactions from rolling back the new master's changes.
* **Clean shutdown marker**: `cleanly_unmounted=true` in header after clean unmount or successful recovery. Mount checks this to skip redundant recovery scans.

## Testing & Verification

Kani proofs cover:
* Ring cursor arithmetic stays within bounds.
* `checkpoint` leaves `used() == 0`.
* CRC32C detects every single-bit flip.
* Frame length overflow is rejected before any out-of-bounds read.
* `WriteBlockSlice` bounds are enforced before any write.
* `push_data_bitmap_op` never merges opposite polarities.
* `used()` invariants: `used < ring`, `head==tail → used==0`, `head!=tail → 0<used<ring`.

Unit tests verify:
* `FixedIntervalMap` (fixed-capacity) and `BTreeMap` coalesce identically.
* `encode_frame` / `decode_frame` round-trip for both frame versions.
* Recovery stops at first invalid frame.
* Coalescing produces canonical form (`is_already_coalesced` returns true).
* Journal region geometry validation.

## Related Pages

* [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md)
* [Integrity Checking & fsck](../architecture/integrity_checking_fsck.md)
* [Rename and Atomic Operations](../architecture/rename_and_atomic_ops.md)
* [Basic Operations Workflows](../workflows/basic_operations.md)
