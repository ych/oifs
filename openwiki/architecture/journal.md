---
type: "Reference"
title: "Metadata WAL / Journaling"
description: "Write-ahead log for metadata mutations: ring buffer layout, CRC32C frames, idempotent redo replay, recovery, checkpointing, and durability modes."
tags: ["architecture", "journaling", "wal", "recovery", "metadata", "durability"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
---

# Metadata WAL / Journaling

The journal subsystem implements a write-ahead log (WAL) for metadata mutations in OIFS. Before any metadata change (e.g., `create_file`, `delete_file`, `mkdir`, inode updates) is applied to the filesystem image, it is first recorded as a checksummed transaction in a fixed-size circular ring buffer residing in the journal region on disk. On crash recovery, the journal replays all durable-but-unapplied transactions to restore a consistent state, eliminating the need for a full `fsck` scan.

## Design Overview

* **Backward compatibility** – The on-disk `SuperBlock` layout is unchanged; a journaled image is identified by geometry (`inode_table_block >= 3 + JOURNAL_RESERVED_BLOCKS`) and a magic word in the journal header block. Non-journaled images behave exactly as before.
* **Idempotent redo** – Every `MetadataOp` encodes an absolute post-image write or an absolute bit-set operation. Replaying a transaction any number of times yields the same filesystem state, which makes the "write WAL first, then apply in place" approach safe even if a crash occurs during the in-place phase.
* **Torn-write detection** – Each transaction frame carries a CRC32C (Castagnoli) checksum over its header and payload, plus a trailing commit marker (`0xDEAD_BEEF`). A partially written frame fails verification and is ignored during recovery.
* **Zero new dependencies** – CRC32C is implemented in-crate with a compile-time generated table, keeping the code verifiable under model-checking tools like Kani/CBMC.
* **Mandatory journaling** – Every metadata mutation must go through the journal. Bypassing the journal leaves stale transactions in the ring; replay would overwrite newer changes with old post-images, causing silent data loss (observed when a zeroed inode post-image from a stalled `create` overwrote a later write's size and block pointers).

## On-Disk Layout

The journal region occupies the first `1 + JOURNAL_RING_BLOCKS` blocks of a journaled image:

| Block ID | Contents                          |
|----------|-----------------------------------|
| 3        | Journal header block (40 bytes of state + padding) |
| 4‑35     | Record ring (32 blocks = 128 KiB at 4 KiB block size) |

* `JOURNAL_HEADER_MAGIC = 0x4A52_4E4C` ("JRNL" in ASCII)
* `JOURNAL_FORMAT_VERSION = 1`
* `JOURNAL_RING_BLOCKS = 32`
* `JOURNAL_RESERVED_BLOCKS = 33` (1 header + 32 ring blocks)
* `JOURNAL_INODE_TABLE_BLOCK = 36` (first inode-table block in a journaled image)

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
| 37‑39  | 3    | reserved            | Zero-filled |

### Transaction Frame Layout

Each transaction is stored as a contiguous frame inside the ring buffer:

| Field          | Size | Description |
|----------------|------|-------------|
| magic          | 4 B  | `TX_MAGIC = 0x5741_4C54` ("WALT") |
| tx_seq         | 8 B  | Transaction sequence number (matches header) |
| payload_len    | 4 B  | Length of the encoded metadata-operations payload |
| crc32c         | 4 B  | CRC32C over `tx_seq || payload_len || payload` |
| payload        | *    | Serialized `MetadataOp` sequence |
| commit_marker  | 4 B  | `TX_COMMIT_MARKER = 0xDEAD_BEEF` written **after** the payload |

The CRC covers everything except the leading magic and the marker itself, allowing the checksum to be stored inline while still detecting torn writes that corrupt any part of the protected region.

```mermaid
flowchart LR
    subgraph "Journal Region"
        H["Block 3: Header (40B)"]
        R["Blocks 4–35: Ring Buffer (128 KiB)"]
        H --> R
    end
    subgraph "Frame"
        M["magic: WALT"]
        S["tx_seq"]
        L["payload_len"]
        C["crc32c"]
        P["payload"]
        K["commit_marker: 0xDEAD_BEEF"]
    end
    R -->|contains| M
    M --> S --> L --> C --> P --> K
```

## Core Abstractions

### `JournalState`

Persisted in the journal header, tracks the ring buffer pointers and hygiene flag:

* `head` – next write offset (monotonic, wraps modulo ring size)
* `tail` – oldest un-checkpointed transaction offset
* `tx_seq` – latest transaction sequence number
* `cleanly_unmounted` – set after a clean unmount or successful recovery

### `JournalRing`

A mutable view over the journal region providing:

* `open` / `create` – attach to or format a journal region
* `append` / `try_append_without_overwrite` / `append_staged` – write frames with optional overwrite semantics
* `persist` – flush the updated header to the image
* `recover` – replay valid frames from `tail` to `head`, then reset the ring
* `checkpoint` / `checkpoint_to` / `checkpoint_to_if_unwrapped` – advance `tail` past applied transactions
* `mark_clean_shutdown` – tombstone the ring and record a clean-unmount marker

The ring uses absolute byte cursors that wrap modulo the ring size; frames are never split across the wrap point. When a frame would cross the boundary, the cursor wraps to zero and the skipped region is zeroed (a "wrap pad") to prevent stale data from being misinterpreted as valid frames on the next lap.

### `MetadataOp`

Every metadata mutation is encoded as an **absolute post-image** operation, never a relative delta. This is the property that makes redo replay idempotent and safe:

| Variant | Purpose |
|---------|---------|
| `SetInodeBitmap { inode_id, allocated }` | Set/clear a single inode allocation bit |
| `SetDataBitmap { block_id, allocated }` | Set/clear a single data block allocation bit |
| `SetDataBitmapRange { start_block, count, allocated }` | Set/clear a contiguous run of data block bits |
| `WriteInode { inode_id, inode_bytes }` | Overwrite a complete 256-byte inode record |
| `WriteBlockSlice { block_id, offset, data }` | Overwrite a byte range inside a data block (directory entry updates) |

Each variant includes bounds checking during application; out-of-range block references return `JournalError::BlockOutOfRange` without mutating the image.

### `AllocSim` (Allocation Simulator)

`AllocSim` is an in-memory allocator that mirrors the on-disk `SimpleBlockAllocator` exactly. It copies the inode and data bitmaps at transaction start, simulates every allocation and free, and emits `MetadataOp` records for each simulated change. This guarantees that the WAL contains the exact post-images the real allocator would produce, so replay is bit-for-bit identical to a clean mount.

`AllocSim` also tracks "fresh" blocks (newly allocated in the current transaction) and avoids zeroing them in the WAL if they are already zero on disk (`minimal_fresh_block_slice_op`). Pointer modifications (indirect/chunk block entries) are recorded as `WriteBlockSlice` ops on the parent pointer table.

## CRC32C (Castagnoli) Integrity

CRC32C is implemented with a compile-time generated 256-entry lookup table. Hardware acceleration is used when available:

* **ARM64**: `__crc32cb` / `__crc32cd` instructions (`crc` feature)
* **x86_64**: SSE 4.2 `_mm_crc32_u8` / `_mm_crc32_u64`
* **Fallback**: software table-driven implementation

The checksum covers `tx_seq || payload_len || payload` – the exact byte sequence a torn write can corrupt. The frame magic and the CRC field itself are excluded so the checksum can be stored inline.

`decode_frame` validates a frame by checking:
1. Magic word (`WALT`)
2. Payload length does not overrun the buffer
3. CRC32C matches the covered region
4. Trailing commit marker (`0xDEAD_BEEF`) is present

Any failure causes the frame to be treated as torn/corrupt and stops recovery scanning.

## Coalescing

Before a transaction is encoded, its operation list is **coalesced** to shrink WAL frame sizes:

* **Data bitmap ops** – Chronological last-write-wins over intervals via a disjoint interval map (`BTreeMap`), then emitted as maximally merged runs: all `allocated=false` runs first, then all `allocated=true` runs, each ascending and non-adjacent.
* **Block slice ops** – Overlapping and contiguous slices on the same block are merged in chronological order (latest write wins), so a 4 KiB zero-init of a freshly recycled block cleanly absorbs subsequent slot updates without losing trailing zeros.
* **Inode bitmap ops** – Adjacent same-polarity single-bit ops are merged into `SetDataBitmapRange` on the fly via `push_data_bitmap_op`.
* **Inode post-images** – Multiple writes to the same inode within one transaction are deduplicated to the final post-image.

A fast zero-allocation predicate `is_already_coalesced` checks whether an op list is already in canonical form, avoiding the `BTreeMap` allocation on the hot path.

```mermaid
flowchart TD
    A["Raw ops from AllocSim"] --> B{"is_already_coalesced?"}
    B -- Yes --> C["Encode directly"]
    B -- No --> D["coalesce_ops"]
    D --> E["Data bitmap: BTreeMap interval resolution"]
    D --> F["Block slices: merge overlapping/contiguous"]
    D --> G["Inode bitmap: O(1) adjacent merge"]
    D --> H["Inode post-images: deduplicate"]
    E --> I["Canonical coalesced op list"]
    F --> I
    G --> I
    H --> I
    I --> C
    C --> J["encode_frame with CRC32C"]
```

## Write-Ahead Logging Protocol

The journaled mutation protocol follows five phases:

1. **Stage metadata ops** – Use `AllocSim` to simulate allocations against copied bitmaps, producing a `Vec<MetadataOp>`.
2. **Encode transaction frame** – Coalesce ops, compute CRC32C, build a complete frame with magic, sequence number, payload length, payload, and commit marker.
3. **Append to ring & persist header+frame** – Write the frame contiguously into the ring (wrapping if needed), then persist the header block and frame to stable storage. The flush ordering is durability-mode-specific (see below).
4. **Apply ops in place** – `apply_op_in_place` performs absolute post-image writes for each `MetadataOp`. This is the **redo** primitive; `apply(op); apply(op)` is indistinguishable from `apply(op)`.
5. **Checkpoint** – Once the in-place writes are durable, advance `tail` to `head` (or to a previously snapshotted cursor) to reclaim ring space. This is safe because the WAL still contains every transaction since the last checkpoint and replay is idempotent.

```mermaid
sequenceDiagram
    participant App
    participant AllocSim
    participant JournalRing
    participant Image
    App->>AllocSim: Stage ops (simulate alloc/free)
    AllocSim->>App: Vec<MetadataOp>
    App->>JournalRing: encode_frame (coalesce + CRC32C)
    App->>JournalRing: append frame
    alt Strict mode
        JournalRing->>Image: flush frame + wrap pad (ranged msync)
        JournalRing->>Image: flush updated header (msync)
    else Lazy/RangeAsync/Legacy
        JournalRing->>Image: single append write (no intermediate sync)
    end
    App->>Image: apply_op_in_place (absolute post-image writes)
    App->>JournalRing: checkpoint (advance tail)
```

## Durability Modes

Four `DurabilityMode` variants control persistence behavior:

| Mode | WAL Flush | In-Place Flush | Notes |
|------|-----------|----------------|-------|
| **Strict** | Synchronous per-tx (ranged `msync` of frame + header) | Deferred, batched at 50% ring watermark | Group commit batches multiple txns via `DeferStrictSyncGuard`; background drainer issues unified `flush()` barrier |
| **Lazy** | None (OS writeback) | None (OS writeback) | Default; survives process crash, not power loss |
| **RangeAsync** | Async `msync(MS_ASYNC)` of mutated ranges | Async `msync(MS_ASYNC)` of mutated ranges | Schedules dirty pages for early writeback |
| **LegacyWholeMmapAsync** | Async whole-mmap `msync` | Async whole-mmap `msync` | Legacy behavior for compatibility |

### Strict Mode Detail

Under `Strict`, every transaction's WAL frame and header are synchronously flushed before the mutation returns, while in-place metadata blocks stay in the OS page cache. The ring is checkpointed once it reaches **50% capacity** (`maybe_checkpoint`), at which point `flush()` makes all in-place metadata durable and `tail` is advanced to `head`. This JBD2-style deferred checkpointing amortizes metadata sync cost while preserving WAL-before-data ordering.

**Group commit**: When `is_strict_sync_deferred()` is true (a TLS flag entered by the batch writer), individual commits skip their final `flush_range` and a background drainer performs a unified `flush()` barrier before completing the batch. This preserves WAL-before-data ordering while amortizing `msync` cost.

## Crash Recovery

`recover_journal` runs during `DiskManager::open` before publishing the manager:

1. **Snapshot** the journal region into a local buffer.
2. **Decode & validate** frames from `tail` to `head` using `for_each_valid_frame_in_ring`, stopping at the first frame that fails validation (magic, length, CRC, commit marker, or sequence regression).
3. **Replay** collected ops against the live image via `apply_journal_ops` (shared redo path with commit-time apply).
4. **Flush** replayed metadata to stable storage.
5. **Reset** the journal header: `head=0`, `tail=0`, `cleanly_unmounted=true`, tombstone ring offset 0 to prevent resurrection of torn frames.

```mermaid
flowchart TD
    A["Mount"] --> B["recover_journal"]
    B --> C["Snapshot journal region"]
    C --> D["Decode frames tail->head"]
    D --> E{"Frame valid?"}
    E -- Yes --> F["Collect ops"]
    F --> D
    E -- No --> G["Stop at first invalid"]
    G --> H["apply_journal_ops on live image"]
    H --> I["Flush replayed metadata"]
    I --> J["Reset header: head=0, tail=0, clean=true"]
    J --> K["Tombstone ring[0]"]
    K --> L["Filesystem ready"]
```

Recovery is **idempotent**: replaying a transaction twice is indistinguishable from replaying it once because every `MetadataOp` is an absolute post-image write. This is the foundation of the crash-recovery guarantee.

## Checkpointing

A checkpoint discards transactions that have already been applied in place, freeing ring space. It is **only safe once those in-place bytes are durable** – otherwise a crash could leave a half-applied transaction with no WAL record left to replay.

* **Strict** – `sync_mutation_ranges` has already `msync`ed every mutated range, so the ring can be reclaimed immediately at the 50% watermark (`maybe_checkpoint`) or on explicit `flush()`/`Drop`.
* **Lazy / RangeAsync / LegacyWholeMmapAsync** – The image may still live only in the page cache, so the ring is kept and mount-time recovery will replay it. This is safe because the ring overwrites oldest-first, so a long-running process never grows the journal without bound.

`checkpoint_to(cursor, snapshot_tx_seq)` advances `tail` to a previously snapshotted `head` cursor. `checkpoint_to_if_unwrapped` adds an ABA-race guard: it only advances `tail` if the ring has not wrapped past the snapshot sequence number since the snapshot was taken.

## DiskManager Integration

* `commit_journal_tx` – Central commit point handling Strict overwrite logic (two-phase: stage frame, flush, commit header, flush header). For non-Strict modes, uses a single fast-path append.
* `apply_journal_ops` – Shared redo path for commit-time apply and mount-time recovery.
* `recover_journal` – Runs during `open` before publishing the manager.
* `maybe_checkpoint` – Drives deferred checkpointing after each journaled mutation under `Strict`.
* `checkpoint_journal_now` – Public API to force a checkpoint (e.g., after explicit `flush`).

## AllocSim Integration

`AllocSim` is constructed at transaction start:
* `AllocSim::new` – Full simulator (inode + data bitmaps) for operations that allocate inodes.
* `AllocSim::new_data_only` – Lazily materializes the data bitmap copy only on first block allocation/free, avoiding the inode bitmap copy for `write_data`, `create_entry_journaled` (directories), `truncate`, etc.

During staging, `sim_get_or_alloc_block` (and related helpers) mirrors the on-disk block allocation logic, recording `SetDataBitmap` and `WriteBlockSlice` ops for every simulated allocation, zero-init, and pointer modification. Fresh block tracking ensures recycled blocks are zeroed in the WAL while virgin blocks skip the zero payload.

## Key Invariants

1. **WAL before data** – No in-place mutation is visible on disk until its WAL frame is durable.
2. **Idempotent redo** – Every `MetadataOp` is an absolute post-image write; replay is repeatable.
3. **Torn-frame rejection** – CRC32C + commit marker + sequence validation prevents corrupt frames from being applied.
4. **Ring overwrite safety** – Overwriting uncheckpointed transactions is safe because the WAL still contains them until checkpoint; recovery will replay the overwritten tail from the snapshot if needed.
5. **Bounds checking** – `apply_op_in_place` validates every block/inode reference against superblock geometry, returning `BlockOutOfRange` on violation.
6. **Checkpoint durability** – `tail` only advances after in-place metadata is flushed (Strict) or is implicitly durable via WAL replay (other modes).

## Testing & Formal Verification

The journal subsystem includes extensive Kani proofs covering:

* CRC32C detects every single-bit flip
* Frame length overflow is rejected before out-of-bounds reads
* Ring cursor arithmetic never leaves the ring
* Checkpointing empties the ring (`used() == 0`)
* `apply_op_in_place` is strictly idempotent for all `MetadataOp` variants
* `JournalState` encode/decode round-trip and corruption rejection
* `coalesce_ops` produces observationally equivalent replay to sequential un-coalesced ops
* `push_data_bitmap_op` / `push_block_slice_op` coalesce correctly on the fly
* `JournalRing::append` state transitions preserve invariants (ring never appears empty after append, checkpointed ring transitions correctly)
