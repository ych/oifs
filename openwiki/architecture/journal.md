---
type: "Reference"
title: "Metadata WAL / Journaling"
description: "Write-ahead log for metadata mutations: ring buffer layout, CRC32C frames, idempotent redo replay, recovery, checkpointing, and durability modes."
tags: ["architecture", "journaling", "wal", "recovery", "metadata", "durability"]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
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

### `MetadataOp`

Represents a single idempotent metadata mutation. Variants:

| Variant | Purpose | Idempotency Guarantee |
|---------|---------|----------------------|
| `SetInodeBitmap { inode_id, allocated }` | Allocate/free an inode | Absolute bit set/clear |
| `SetDataBitmap { block_id, allocated }` | Allocate/free a data block | Absolute bit set/clear |
| `SetDataBitmapRange { start_block, count, allocated }` | Allocate/free a contiguous range | Absolute range bit set/clear |
| `WriteInode { inode_id, inode_bytes }` | Overwrite full 256-byte inode record | Full post-image overwrite |
| `WriteBlockSlice { block_id, offset, data }` | Overwrite byte range in data block | Exact byte-range post-image |

All encoding is little-endian, self-delimiting via a leading tag byte, and bounded in size (`encoded_size`).

### `JournalRing<'a>`

A mutable view over the journal region of a memory-mapped image. Provides the main operational interface:

* `open` – attach to an existing journal region, validating the header
* `create` – format a fresh empty journal
* `append` – write a transaction frame, wrapping contiguously, advancing `head`
* `try_append_without_overwrite` – strict-mode variant that refuses to overwrite un-checkpointed entries
* `recover` – replay every valid frame between `tail` and `head` in order, stopping at first invalid frame
* `checkpoint` / `checkpoint_to` – advance `tail` to discard already-applied transactions
* `mark_clean_shutdown` – zero `head`/`tail`, set `cleanly_unmounted = true`
* `persist` – flush updated `JournalState` into the header block

## Recovery Flow

The crash-recovery path is strictly ordered and side-effect-free until the final header reset:

```mermaid
sequenceDiagram
    participant M as Mount
    participant R as JournalRing::recover
    participant I as ImageBacking
    participant H as Header

    M->>R: snapshot journal region
    R->>R: decode frames from tail to head
    alt frame valid (CRC + marker)
        R->>I: apply_op_in_place(op)
    else frame invalid (torn/corrupt)
        R->>R: stop replay
    end
    R->>I: flush() all replayed metadata
    R->>H: write clean state (head=0, tail=0, cleanly_unmounted=1)
    R-->>M: return tx_count
```

1. **Snapshot** – `recover_journal` copies the journal region into a local buffer, releasing the mutable borrow on the image.
2. **Validate & Decode** – `JournalRing::recover` walks the ring from `tail` to `head`, calling `decode_frame` on each candidate. A frame passes only if:
   * magic == `TX_MAGIC`
   * `payload_len` does not overrun the buffer
   * CRC32C over `tx_seq || payload_len || payload` matches stored value
   * trailing commit marker == `TX_COMMIT_MARKER`
3. **Redo Replay** – For each valid frame, invoke the caller's `apply` closure with every `MetadataOp` in order. `apply_op_in_place` performs absolute post-image writes (bitmap bit sets, full inode overwrites, block slice overwrites).
4. **Flush** – If any ops were replayed, `backing.flush()` forces all replayed metadata to stable storage **before** the WAL header is reset. This ordering ensures a crash immediately after recovery never drops replayed transactions.
5. **Clean Marker** – Write a fresh `JournalState` with `head = 0`, `tail = 0`, `cleanly_unmounted = true` into the header block and flush it.

Recovery stops at the first frame that fails validation. Everything before that frame is considered durable and is applied. This handles:
* Torn writes mid-frame (CRC mismatch)
* Truncated frames (length check fails)
* Frames missing the commit marker
* Zero-padding after a wrap (skipped gracefully)

## Idempotent Redo Semantics

`apply_op_in_place` is the redo primitive. Every variant performs an **absolute post-image write**:

| Op | Action | Why Idempotent |
|----|--------|----------------|
| `SetInodeBitmap` | `bitmap[byte] |= mask` / `&= !mask` | Setting a bit twice = setting it once |
| `SetDataBitmap` | Same on data bitmap | Same |
| `SetDataBitmapRange` | Loop calling `Bitmap::set_range` / `clear_range` | Range bit ops are absolute |
| `WriteInode` | `image[base..end].copy_from_slice(post_image)` | Full 256-byte overwrite |
| `WriteBlockSlice` | `block[offset..offset+len].copy_from_slice(data)` | Exact byte-range overwrite |

Replaying any transaction *N* times produces the same filesystem state as replaying it once. This property is proven via Kani model-checking for every variant.

## Allocation Simulation (`AllocSim`)

The journaled write paths must know every allocated block/inode ID *before* they touch the image, so the entire operation can be expressed as post-images and committed to the WAL first. `AllocSim` provides a local simulation of `SimpleBlockAllocator` against copied bitmaps:

* Mirrors `SimpleBlockAllocator` semantics exactly (same hint handling, same "first free bit at or after hint" rule).
* Tracks `fresh_blocks` (ids allocated in this transaction) separately from pre-existing allocations.
* `free_contiguous` only recycles **fresh** blocks within the same uncommitted transaction; pre-existing committed blocks stay pinned (`1` in the bitmap) until after WAL commit, preventing subsequent allocations in the same transaction from overwriting live pre-commit data.
* `new_data_only` variant avoids copying the inode bitmap and defers the data bitmap copy until the first allocation/free, eliminating heap allocations on pure in-place overwrites.

`sim_get_or_alloc_block` (and its coalesced variant) builds indirect pointer tables (single/double/triple) against the simulation, recording the equivalent `MetadataOp`s (`SetDataBitmap` for new pointer blocks, `WriteBlockSlice` for pointer writes) so the resulting structure is captured in the WAL transaction exactly as the legacy path would have written it.

## Checkpointing

A checkpoint discards transactions that have already been applied in place, freeing ring space. It is only safe once those in-place bytes are durable—otherwise a crash could leave a half-applied transaction with no WAL record left to replay.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 5: ...one| E[checkpoint_to(head_before_apply)] Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    A[Transaction appended] --> B{WAL flushed?}
    B -->|yes| C[In-place apply]
    C --> D{In-place durable?}
    D -->|Strict: msync done| E[checkpoint_to(head_before_apply)]
    D -->|Lazy/Async: pending| F[Keep in ring]
    F --> G[Next mount recovers]
    E --> H[Ring space reclaimed]
```

* **Strict mode** – `sync_mutation_ranges` has already `msync`ed every mutated range, so `maybe_checkpoint` reclaims the ring once usage reaches 50% of capacity, or on explicit `flush()` / `Drop`.
* **Lazy / RangeAsync / LegacyWholeMmapAsync** – the image may still live only in the page cache, so the ring is kept and mount-time recovery will replay it. This is safe because the ring overwrites oldest-first, so a long-running mount never grows the journal without bound.

`checkpoint_to(cursor)` advances `tail` to a previously recorded `head` snapshot (taken before a flush began), discarding everything before it. Anything committed after that snapshot stays pending, because the flush that made `cursor` durable did not cover it. The tail only moves forward and never past `head`.

## Durability Modes

| Mode | WAL Ordering | In-Place Metadata | Checkpoint Behavior |
|------|-------------|-------------------|---------------------|
| `Strict` | Synchronous `flush_range` of frame + header before return | Batched `msync` at 50% ring usage or `flush()` | Immediate after in-place `msync` |
| `Lazy` | Frame written, header updated; no forced flush | Page cache only | Never (recovery replays on mount) |
| `RangeAsync` | Batched by background drainer | Page cache only | Never |
| `LegacyWholeMmapAsync` | Batched by background drainer | Page cache only | Never |

The key invariant: **the WAL frame and its header cursor update must reach stable storage before the metadata it describes**. In `Strict` mode this is enforced per-transaction; in async modes the background drainer performs a unified `flush()` barrier before completing any future in the batch.

## Journaling Invariant (Mandatory)

> **Every metadata mutation must go through the journal.**

Bypassing the journal leaves stale transactions in the ring. On recovery, those stale transactions would replay their old post-images over newer changes, silently rolling them back. This was observed in practice when a `create_file`'s zeroed inode post-image overwrote the size and block pointers a later `write_data` had set, leaving files that read back empty.

All journaled write paths (`create_file`, `mkdir`, `delete_file`, `write_data`, `truncate`, `create_entry_journaled`, etc.) stage through `AllocSim`, build a `Vec<MetadataOp>`, and commit via `commit_journal_ops` → `JournalRing::append` → durability barrier → `apply_journal_ops` → `checkpoint` (when safe). Any future path that mutates metadata must do the same, or drain the ring first.

## Verification & Testing

* **Kani proofs** cover: CRC32C single-bit-flip detection, ring cursor arithmetic invariants, `checkpoint`/`checkpoint_to` monotonicity, `apply_op_in_place` idempotence for all variants, `coalesce_ops` equivalence to sequential replay, `push_data_bitmap_op`/`push_block_slice_op` coalescing correctness.
* **Integration tests** (`log_conformance_tests`): monotonic dense sequence numbers, frame round-trip exactness, replay order preservation, capacity bound enforcement with oldest-first dropping, wrap-around recovery, CRC rejection of every single-bit flip, truncated frame rejection.
* **Crash-safety tests** (`repro_bug*`): simulated power loss after WAL append, after in-place apply, during wrap-around; verifies recovery replays exactly the durable frames and resets header only after flushed replay.
* **AllocSim tests**: exhaustion handling, fresh-block tracking, pre-existing block pinning until commit, `new_data_only` zero-copy on overwrite.

## Related Pages

* [Block Allocation](../architecture/block_allocation.md) – bitmap allocator used by `AllocSim`
* [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) – durability modes, flush paths, `commit_journal_ops`
* [Superblock and Layout](../architecture/superblock_and_layout.md) – journaled vs. legacy geometry
* [Crash Safety Testing](../testing/crash_safety_testing.md) – systematic fault injection
* [FSCK Workflow](../workflows/fsck_workflow.md) – recovery vs. full scan
