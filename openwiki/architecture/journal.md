---
type: "Reference"
title: "Metadata WAL & Journaling"
description: "Write-ahead log for metadata mutations: ring buffer layout, CRC32C frames, idempotent redo replay, recovery, checkpointing, and durability modes."
tags: ["architecture", "journaling", "wal", "recovery", "metadata", "durability"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
---

# Metadata WAL & Journaling

The journal subsystem implements a write-ahead log (WAL) for metadata mutations in OIFS. Before any metadata change (e.g., `create_file`, `delete_file`, `mkdir`, inode updates) is applied to the filesystem image, it is first recorded as a checksummed transaction in a fixed-size circular ring buffer residing in the journal region on disk. On crash recovery, the journal replays all durable-but-unapplied transactions to restore a consistent state, eliminating the need for a full `fsck` scan.

## Design Overview

* **Backward compatibility** – The on-disk `SuperBlock` layout is unchanged; a journaled image is identified by geometry (`inode_table_block >= 3 + JOURNAL_RESERVED_BLOCKS` for legacy layouts, or the v3 layout formula) and a magic word in the journal header block. Non-journaled images behave exactly as before.
* **Idempotent redo** – Every `MetadataOp` encodes an absolute post-image write or an absolute bit-set operation. Replaying a transaction any number of times yields the same filesystem state, which makes the "write WAL first, then apply in place" approach safe even if a crash occurs during the in-place phase.
* **Torn-write detection** – Each transaction frame carries a CRC32C (Castagnoli) checksum over its header and payload, plus a trailing commit marker (`0xDEAD_BEEF`). A partially written frame fails verification and is ignored during recovery.
* **Zero new dependencies** – CRC32C is implemented in-crate with a compile-time generated table, keeping the code verifiable under model-checking tools like Kani/CBMC.
* **Mandatory journaling** – Every metadata mutation must go through the journal. Bypassing the journal leaves stale transactions in the ring; replay would overwrite newer changes with old post-images, causing silent data loss (observed when a zeroed inode post-image from a stalled `create` overwrote a later write's size and block pointers).

## On-Disk Layout

The journal region occupies the first `1 + JOURNAL_RING_BLOCKS` blocks of a journaled image (legacy layout at fixed blocks 3–35, v3 layout after the data bitmap):

| Block ID | Contents                          |
|----------|-----------------------------------|
| 3 (legacy) / variable (v3) | Journal header block (40 bytes of state + padding) |
| 4‑35 (legacy) / following | Record ring (32 blocks = 128 KiB at 4 KiB block size) |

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
        H["Header Block (40B state)"]
        R["Ring Buffer (32 × 4 KiB)"]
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

A mutable view over the journal region (`[header block][record ring]`) providing:

* `open` / `create` – attach to existing or format a fresh journal
* `append` / `try_append_without_overwrite` / `append_staged` – write transactions with overwrite or strict reservation semantics
* `persist` – flush updated header to disk
* `recover` – replay every valid frame between `tail` and `head` via a caller-supplied `apply` closure, then reset ring and mark clean
* `checkpoint` / `checkpoint_to` / `checkpoint_to_if_unwrapped` – advance `tail` past applied transactions, freeing ring space
* `mark_clean_shutdown` – tombstone ring offset 0 and record clean unmount

```mermaid
classDiagram
    class JournalRing {
        +open(region, block_size)
        +create(region, block_size)
        +append(ops) u64
        +try_append_without_overwrite(ops) Option<u64>
        +append_staged(ops) (u64, JournalState)
        +persist()
        +recover(apply) usize
        +checkpoint()
        +checkpoint_to(cursor)
        +checkpoint_to_if_unwrapped(cursor, snapshot_tx_seq) bool
        +mark_clean_shutdown()
        +pending_transactions() usize
        +used() u64
        +state() JournalState
        +last_write() Option<(u64, u64)>
        +journal_byte_ranges(start_block) Vec<(usize, usize)>
    }
    class JournalState {
        +head: u64
        +tail: u64
        +tx_seq: u64
        +cleanly_unmounted: bool
        +encode() [u8; 40]
        +decode(bytes) Option<Self>
    }
    JournalRing --> JournalState : persists
```

## Metadata Operations

Every mutation is expressed as an idempotent `MetadataOp` variant—**absolute post-image**, never a relative delta:

| Variant | Purpose |
|---------|---------|
| `SetInodeBitmap { inode_id, allocated }` | Flip a single inode-allocation bit |
| `SetDataBitmap { block_id, allocated }` | Flip a single data-block bit |
| `SetDataBitmapRange { start_block, count, allocated }` | Coalesced run of data bits |
| `WriteInode { inode_id, inode_bytes }` | Overwrite a full 256-byte inode record |
| `WriteBlockSlice { block_id, offset, data }` | Overwrite a byte range inside a data block |

Encoding is self-delimiting via a leading tag byte (`1..5`). `coalesce_ops` merges adjacent bitmap operations of the same polarity and adjacent/overlapping `WriteBlockSlice` ops on the same block, shrinking WAL traffic.

## CRC32C (Castagnoli)

Implemented in `src/journal.rs` as a `const fn` lookup table (`CRC32C_TABLE[256]`) with the reflected Castagnoli polynomial `0x82F6_3B78`. The public `crc32c(data)` function applies standard pre/post inversion (`!crc32c_update(0xFFFF_FFFF, data)`) and is hardware-accelerated on:

* **aarch64** – `__crc32cb` / `__crc32cd` (CRC extension)
* **x86_64** – `_mm_crc32_u8` / `_mm_crc32_u64` (SSE4.2)

The compile-time table and pure-Rust fallback keep the implementation verifiable under Kani/CBMC. Kani proofs cover single-bit-flip detection, deterministic checksum input, and frame length overflow rejection.

## WAL Protocol (Five Phases)

1. **Stage** – `AllocSim` simulates allocations against copied inode/data bitmaps, predicting every `inode_id` and `block_id` the operation will claim. No on-disk state is modified.
2. **Encode** – Operations are coalesced (`coalesce_ops`), serialized into a payload, and wrapped in a frame with `tx_seq`, `payload_len`, CRC32C, and commit marker.
3. **Append + Persist** – The frame is written contiguously into the ring (wrapping to 0 with zero-padding if needed). Durability-mode-specific flush ordering:
   * **Strict** – Two barriers: (a) persist frame + any wrap-zeroing, (b) persist header `head` advance.
   * **Lazy / RangeAsync / LegacyWholeMmapAsync** – Single write-back, no intermediate barriers; mount-time recovery replays.
   * **Deferred group commit** – `is_strict_sync_deferred()` skips barriers for batched commits.
4. **Apply in place** – `apply_op_in_place` performs absolute post-image writes against the image (mmap or pwrite). Idempotency guarantees re-application is harmless.
5. **Checkpoint** – Once in-place writes are durable, `tail` is advanced to `head` (or a snapshot cursor), discarding the transaction from the ring. In `Strict` mode this happens automatically at the 50% ring-capacity watermark via `maybe_checkpoint`.

```mermaid
sequenceDiagram
    participant App
    participant AllocSim
    participant JournalRing
    participant Image
    App->>AllocSim: simulate allocations
    AllocSim-->>App: predicted IDs + ops
    App->>JournalRing: append(ops)
    JournalRing->>Image: write frame (+ wrap pad)
    alt Strict
        Image->>Image: barrier #1 (frame durable)
        JournalRing->>Image: persist header (head)
        Image->>Image: barrier #2 (header durable)
    end
    JournalRing->>Image: apply_op_in_place(ops)
    Image->>Image: in-place writes durable
    JournalRing->>JournalRing: checkpoint()  // tail := head
```

## Journal Recovery

On mount, `recover_journal` performs three phases:

1. **Snapshot & decode** – Copy the journal region, open a `JournalRing`, call `recover` to collect all valid frames between `tail` and `head`. Frame validation checks magic, CRC32C, commit marker, sequence monotonicity, and no overshoot past `head`.
2. **Redo** – Apply collected ops in order via `apply_journal_ops` (coalesced under `FileIo`). If any op applied, `flush()` ensures replayed metadata is durable before resetting the WAL.
3. **Cleanup** – Tombstone ring offset 0, reset `head = tail = 0`, record `tx_seq` and `cleanly_unmounted = true`, flush header.

Recovery is a no-op for non-journaled images (`!sb.has_journal_layout()`).

## Checkpointing

* **Trigger** – In `Strict` mode, `maybe_checkpoint` runs after every `commit_and_sync_journal_tx`. It checks `used() >= ring_bytes / 2`; if true, it flushes the backing store and calls `checkpoint_journal` (which opens the ring, calls `checkpoint()`, and flushes the header).
* **Manual** – `checkpoint_journal_now()` forces an immediate checkpoint, returning the number of transactions discarded.
* **Non-Strict modes** – No automatic checkpoint; the ring overwrites oldest-first, bounding space. Recovery will replay any remaining transactions on next mount.
* **ABA-safe checkpoint** – `checkpoint_to_if_unwrapped(cursor, snapshot_tx_seq)` prevents the ring-wrap race when the write lock is dropped across a flush: it verifies the snapshot sequence is still at the frame boundary before advancing `tail`.

## Durability Modes & Journal Interaction

| Mode | Barrier Behavior | Checkpointing | Recovery Replay |
|------|------------------|---------------|-----------------|
| **Strict** | Two synchronous barriers per tx (frame, then header) | Auto at 50% ring use | Only if crash between barriers |
| **Lazy** | No barriers; `flush_writeback` only | None (ring wraps) | Always replays pending |
| **RangeAsync** | Tracks dirty ranges, drains async | None | Replays pending + drains async ranges |
| **LegacyWholeMmapAsync** | Whole mmap flush on sync | None | Replays pending |

The `JournalTxSync` struct parameterizes `commit_and_sync_journal_tx` with flags (`sync_inode_bitmap`, `sync_data_bitmap`, `inode_ids`, `payload_ranges`, `flush_strict_payloads`, `sync_range_async`, `sync_legacy_whole_mmap`) so each mutation path requests exactly the sync it needs.

## Journal Disable Path (Non-Journaled Images)

`SuperBlock::has_journal_layout()` returns `false` when the geometry does not reserve journal blocks. All journal entry points (`commit_journal_tx`, `apply_journal_ops`, `recover_journal`, `maybe_checkpoint`, `sync_journal_region`, `checkpoint_journal_now`) begin with:

```rust
if !sb.has_journal_layout() { return Ok(()); }
```

Thus non-journaled images incur zero journal overhead and behave identically to pre-journal OIFS. The layout is detected purely from superblock geometry; no superblock field is repurposed.

## Allocation Staging (`AllocSim`)

`AllocSim` copies the inode and data bitmaps (lazily for data bitmap) and runs `SimpleBlockAllocator` against them to predict allocation outcomes *before* any WAL frame is written. This guarantees the IDs recorded in the journal are exactly the IDs the real allocator will hand out. It tracks:

* `fresh_blocks` / `fresh_set` – blocks allocated in this transaction (recyclable if freed before commit)
* `unzeroed_fresh` – fresh blocks not yet zeroed (first payload write emits explicit zero padding only to the last non-zero byte on disk)
* `pointers` – simulated directory-entry pointer updates for crash consistency

Data-only transactions (`write_data`, `truncate`, `create_entry_journaled`) use `AllocSim::new_data_only` to avoid the inode bitmap copy entirely.

## Key Invariants (Kani-Proven)

* **Ring cursor safety** – `(head + len) % ring` never overflows or leaves the ring.
* **Checkpoint empties ring** – `tail := head` ⇒ `used() == 0`.
* **CRC32C detects every single-bit flip** – Torn frames are always rejected.
* **Frame checksum input is deterministic** – `tx_seq`, `payload_len`, and `payload` are all covered.
* **Frame length overflow rejected** – `decode_frame` validates bounds before any read.
* **`WriteBlockSlice` offset+len checked** – Out-of-range slices rejected before write.
* **`used()` invariants** – `0 ≤ used < ring`; `used == 0` iff `head == tail`.
* **`append` bounds guarantee** – Write slice never exceeds `ring_bytes`.
* **`checkpoint_to` monotonicity** – `tail` never moves backwards away from `head`.
* **All `MetadataOp` variants strictly idempotent** – Second application leaves image identical.
* **`SetDataBitmapRange` equivalence** – Coalesced range op equals sequential single-bit ops.

## Integration Points

* **`DiskManagerInner::commit_and_sync_journal_tx`** – Central commit path used by all mutating operations (`create_file`, `mkdir`, `delete_file`, `write_data`, `truncate`, `rename`, `setattr`).
* **`DiskManager::flush` / `flush_async`** – Call `sync_journal_region` first to preserve WAL-before-metadata ordering.
* **`DiskManager::drop`** – Flushes journal region before backing store on shutdown.
* **`storage::ImageBacking::apply_journal_ops`** – Coalesces bitmap writes and issues batched `pwrite`/`msync` under `FileIo`; direct memory writes under `Mmap`.
* **`disk::resize`** – Recreates journal region (`JournalRing::create`) when growing a journaled image.
* **`maintenance` (defrag, fsck)** – Use `JournalRing::open`/`checkpoint` to manage WAL state during long-running ops.

## Configuration & Operations

* **Journal size** – Fixed at 33 blocks (1 header + 32 ring = 128 KiB at 4 KiB block size). Not tunable.
* **Block size** – Determined at format time; journal region scales with `block_size` (`journal_ring_bytes(block_size)`).
* **CRC32C hardware** – Auto-detected via `is_aarch64_feature_detected!("crc")` / `is_x86_feature_detected!("sse4.2")`.
* **Strict sync deferral** – `is_strict_sync_deferred()` (internal) allows batched group commits under `Strict` mode.
* **Mount-time recovery** – Automatic, synchronous, part of `DiskManager::open`.
