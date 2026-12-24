---
type: "Reference"
title: "Metadata WAL (Journal v2)"
description: "Write-ahead log for metadata mutations: 33-block circular WAL (1 header + 128 KiB ring), frame format with CRC32C/sequence/type/payload, write coalescing, idempotent replay, checkpointing, and AllocSim integration for atomic metadata operations."
tags: ["architecture", "journaling", "wal", "recovery", "metadata", "durability", "allocsim"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Metadata WAL (Journal v2)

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
    subgraph "Journal Region (33 blocks = 132 KiB total)"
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
| payload | variable | variable |
| commit_marker | 4 B (`0xDEAD_BEEF`) | 4 B (`0xDEAD_BEEF`) |

* Legacy frame header: 20 bytes (`TX_HEADER_LEN`)
* Epoch-fenced frame header: 28 bytes (`TX_HEADER_V2_LEN`)
* CRC32C covers magic, tx_seq, (master_epoch for v2), payload_len, and payload — but not the commit marker.
* The commit marker allows the decoder to reject frames that were partially written (torn) at the tail of the ring.

## Metadata Operation Types

Every transaction payload is a sequence of `MetadataOp` variants, each encoding an absolute post-image change:

| Variant | Purpose | Fields |
|---------|---------|--------|
| `SetInodeBitmap` | Allocate/free an inode slot | `inode_id: u64`, `allocated: bool` |
| `SetDataBitmap` | Allocate/free a single data block | `block_id: u64`, `allocated: bool` |
| `SetDataBitmapRange` | Coalesced multi-block bitmap update | `start_block: u64`, `count: u32`, `allocated: bool` |
| `WriteInode` | Write a complete inode post-image | `inode_id: u64`, `inode_bytes: Box<[u8; INODE_BYTES]>` |
| `WriteBlockSlice` | Write a byte range inside a data/indirect/dir block | `block_id: u64`, `offset: u32`, `data: Vec<u8>` |

Operations are **coalesced** during staging:
* Adjacent `SetDataBitmap` ops of the same polarity merge into `SetDataBitmapRange`.
* Contiguous or overlapping `WriteBlockSlice` ops on the same block merge into a single larger slice.
* This reduces WAL traffic and the number of `apply_op_in_place` calls during replay.

## JournalRing API

`JournalRing<'a>` is the primary abstraction over the journal region (header block + ring buffer). It provides:

* **`open(region, block_size)`** — Attach to an existing journal, validating the header magic.
* **`create(region, block_size)`** — Format a fresh, empty journal (header `cleanly_unmounted = false`).
* **`append(ops)`** — Encode a frame (with coalescing, CRC32C, and commit marker), place it contiguously in the ring (wrapping to 0 if needed), advance `head`, optionally overwrite oldest uncheckpointed transactions, update `tx_seq`, clear `cleanly_unmounted`, and persist the header.
* **`try_append_without_overwrite(ops)`** — Like `append` but returns `Ok(None)` if the frame would overwrite uncheckpointed data, allowing `Strict` callers to flush and checkpoint first.
* **`persist()`** — Write the current `JournalState` (head, tail, tx_seq, cleanly_unmounted) into the header block.
* **`recover(apply)` / `recover_with_min_epoch(min_epoch, apply)`** — Iterate valid frames from `tail` to `head`, invoke `apply` for each `MetadataOp` in order, stop at the first frame that fails validation (magic, length, CRC, commit marker, sequence regression, or epoch filter). After replay, tombstone ring offset 0, reset `head = tail = 0`, set `cleanly_unmounted = true`, and persist.
* **`checkpoint()`** — Set `tail := head`, persisting the header. Safe only after all in-place writes since the last checkpoint are durable.
* **`checkpoint_to(cursor)`** — Advance `tail` to a specific frame boundary `cursor` (normally the `head` value snapshotted before a flush began), discarding earlier transactions. Tail never moves backward or past `head`.
* **`checkpoint_to_if_unwrapped(cursor, snapshot_tx_seq)`** — ABA-safe variant: advances `tail` only if no concurrent writes have wrapped the ring past `snapshot_tx_seq` since the snapshot.
* **`mark_clean_shutdown()`** — Tombstone ring offset 0, reset `head = tail = 0`, set `cleanly_unmounted = true`, persist.
* **`pending_transactions()`** — Count of valid frames between `tail` and `head` (stops at first invalid frame, mirroring `recover`).
* **`last_write()`** — Ring-relative `(start, end)` of the most recent `append`, used by the durability layer to `msync` exactly the new frame + header.

## Crash Recovery Flow

`DiskManager::recover_journal` (invoked at mount time for journaled images) performs three phases:

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 4: ...first invalid frame (magic/len/CRC/commi Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    A[Mount journaled image] --> B{has_journal_layout?}
    B -->|No| C[Return 0, no recovery]
    B -->|Yes| D[Phase 1: Snapshot journal region<br/>Decode & validate frames from tail to head<br/>Stop at first invalid frame (magic/len/CRC/commit_marker/seq/epoch)<br/>Collect MetadataOp sequence]
    D --> E[Phase 2: Redo ops against live image<br/>(apply_op_in_place for each op)<br/>If any ops replayed: flush() metadata to disk]
    E --> F[Phase 3: Tombstone ring offset 0<br/>Reset head=0, tail=0, cleanly_unmounted=true<br/>Persist header + flush_writeback]
    F --> G[Return transaction count replayed]
```

* **Snapshot isolation** – The journal region is copied (`to_vec()`) so the live image can be mutated while iterating frames.
* **Epoch filtering** – `recover_with_min_epoch(min_epoch, ...)` silently discards frames whose `master_epoch` satisfies `0 < frame_epoch < min_epoch` (zombie transactions from a previous container incarnation). Legacy `WALT` frames (epoch = 0) are always replayed.
* **Idempotent replay** – Every `MetadataOp` is an absolute post-image write; replaying a transaction twice is indistinguishable from replaying it once.
* **Clean shutdown marker** – After successful recovery, `cleanly_unmounted = true` is persisted so a subsequent clean mount can skip recovery entirely.

## Checkpointing & JBD2-Style Deferred Checkpointing

A **checkpoint** discards transactions that have already been applied in place by advancing `tail` to `head`. It is safe only once the in-place metadata bytes are durable on disk.

* **Strict mode (JBD2-style deferred checkpointing)** – In `DurabilityMode::Strict`, the WAL commit (frame + header) is synchronously flushed (`msync(MS_SYNC)`), but in-place metadata stays in the OS page cache. `maybe_checkpoint` runs after each transaction: when ring utilization reaches ≥ 50% (`used >= ring_bytes / 2`), it flushes all in-place metadata (`backing.flush()?`), calls `checkpoint_journal` (which opens the ring, calls `checkpoint()`, persists header, and `flush_writeback`), and records the checkpoint metric. This matches JBD2: the WAL still contains every transaction since the last checkpoint, and replay is idempotent, so a crash after the in-place flush but before the header update merely replays already-applied transactions harmlessly.
* **Lazy / RangeAsync / LegacyWholeMmapAsync** – In-place metadata may reside only in the page cache, so the ring is **not** checkpointed automatically. Mount-time recovery will replay any durable transactions. This is safe because the ring overwrites oldest-first, so a long-running process never grows the journal without bound.
* **`checkpoint_journal_now()`** – Public API to force a checkpoint (e.g., after an explicit `flush()`), returning the number of transactions discarded.

## Durability Modes

| Mode | WAL Commit Barrier | In-Place Metadata Flush | Use Case |
|------|-------------------|------------------------|----------|
| `Lazy` (default) | None (page cache) | On `flush()`, `Drop`, or OS writeback | Maximum throughput; process-crash safe |
| `RangeAsync` | None; dirty ranges tracked and `msync(MS_ASYNC)` drained asynchronously outside write locks | Same as `Lazy` | Low latency with proactive background writeback |
| `Strict` | Synchronous `msync(MS_SYNC)` / `File::sync_data()` on **coalesced header + frame** (single syscall). Small `create_file_with_data` (≤ 8 KiB) inline data-journaled inside the WAL commit to reduce sync barriers from 3 to 1. | Deferred: batched at 50% ring utilization or explicit `flush()` / `Drop` | Immediate power-loss durability |
| `LegacyWholeMmapAsync` | Full-mapping async flush per mutation | Same as `Lazy` | Legacy compatibility |

The durability mode is stored in `DiskManagerInner` and can be changed at runtime via `DiskManager::set_durability_mode`.

## AllocSim: Allocation Staging

`AllocSim` simulates inode and data block allocation against copied bitmaps **before** any live mutation. This allows the journaled create/write paths to know every allocated ID upfront, so the entire operation can be expressed as post-images (`SetInodeBitmap`, `SetDataBitmap`, `WriteInode`, `WriteBlockSlice` for indirect pointers) and committed to the WAL first.

* **`AllocSim::new(guard, free_inode_hint, free_block_hint)`** — Copies both inode and data bitmaps (full multi-block spans).
* **`AllocSim::new_data_only(...)`** — For data-only transactions (e.g., `write_data`), avoids the inode bitmap copy and lazily materializes the data bitmap only on first allocation/free.
* **`alloc_inode()` / `free_inode()`** — Mirrors `SimpleBlockAllocator` semantics exactly (same hint handling, same "first free bit at or after hint" rule).
* **`alloc_block()` / `alloc_contiguous()` / `free_contiguous()`** — Mirrors the real allocator; tracks freshly allocated blocks in `fresh_blocks`, `fresh_set`, `unzeroed_fresh` so the WAL can emit minimal zeroing for virgin blocks.
* **Pointer staging** — `sim_get_or_alloc_block` / `sim_set_logical_block_ptr` / `sim_clear_logical_slot` allocate indirect pointer tables via `AllocSim` and record equivalent `WriteBlockSlice` ops for pointer writes, so the indirect-block structure is captured in the WAL transaction.
* **CRC32C sealing** — When `FEATURE_INCOMPAT_METADATA_CRC` is enabled, `seal_sim_indirect_blocks` / `seal_indirect_blocks_in_ops` compute and append the trailing `OIND` / `ODIR` CRC32C trailer for every modified indirect/directory block inside the same WAL frame.

## Write-Ahead Logging Protocol (Five Phases)

Every journaled metadata mutation follows this strict protocol:

1. **Stage (no live mutation)** – Create `AllocSim`, simulate all allocations, build post-images of modified inodes, directory blocks, indirect blocks, and bitmaps. Coalesce contiguous bitmap ops and block slices (`coalesce_ops`).
2. **Encode** – Serialize the `MetadataOp` sequence into a transaction frame with CRC32C and commit marker. If `FEATURE_INCOMPAT_METADATA_CRC` is active, seal indirect/directory block trailers inside the frame.
3. **Commit** – Append the frame to the journal ring via `JournalRing::append` (or `try_append_without_overwrite` in Strict mode), persist the updated header (`head`, `tx_seq`, `cleanly_unmounted = false`). In `Strict` mode, `msync` the header + frame atomically.
4. **Apply** – Replay the same `MetadataOp` sequence against the live image via `apply_op_in_place` (absolute post-image writes: bitmap bit sets, inode writes, block slice copies). Payload data blocks are written and flushed **before** step 3 (ordered mode), except for small inline data-journaled payloads in `Strict` mode.
5. **Checkpoint** – Once the in-place writes are durable, advance `tail` to discard the committed transactions. In `Strict` mode this happens automatically at the 50% ring watermark via `maybe_checkpoint`; in other modes it happens on explicit `flush()` / `Drop` or at next mount recovery.

## Invariants & Failure Semantics

| Invariant | Enforcement |
|-----------|-------------|
| **No stale replay** | Every metadata mutation goes through the journal; bypassing it is a bug. |
| **Torn frame rejection** | CRC32C over header+payload + trailing `0xDEAD_BEEF` commit marker; `decode_frame` returns `None` on any mismatch. |
| **Frame contiguity** | `append` wraps `head` to 0 if `head + frame_len > ring_bytes`; frames are never split across the wrap point. |
| **Checkpoint safety** | `checkpoint` / `checkpoint_to` only called after in-place bytes are durable (`msync` / `flush`). |
| **Ring overwrite is safe** | Overwriting uncheckpointed transactions is safe because replay is idempotent and the overwritten transactions' post-images are older than the new transaction's. |
| **Epoch fencing** | `master_epoch` from Block 0 `MasterFencingSlot` embedded in `WAL2` frames; `recover_with_min_epoch` filters `0 < epoch < min_epoch`. |
| **Idempotent `apply_op_in_place`** | Verified by Kani proofs: `SetInodeBitmap`, `SetDataBitmap`, `SetDataBitmapRange`, `WriteInode`, `WriteBlockSlice` are strictly idempotent. |
| **Bounds checking** | Every op validates block IDs against `sb.block_count`, offsets against `BLOCK_SIZE`, inode IDs against `usable_inode_count()`. |

## Interaction with DiskManager

* **`format_journal`** — Called at image creation for journaled images; writes empty header + ring, `cleanly_unmounted = false`.
* **`recover_journal`** — Called at mount for journaled images; performs the three-phase recovery described above.
* **`maybe_checkpoint`** — Called after each journaled mutation in `Strict` mode; triggers batched checkpoint at 50% ring utilization.
* **`checkpoint_journal_now`** — Public API for forced checkpoint.
* **`apply_journal_ops`** — Applies a collected `Vec<MetadataOp>` against the live image (coalesced under `FileIo` for range writes).
* **`journal_region_mut` / `journal_region_ref`** — Access the journal region via `ImageBacking` for header/ring manipulation.

## Configuration & Operations

* **Enable journaling** — `DiskManager::open_with_options(..., journaled = true, ...)` or `oifs create --journal`.
* **Durability mode** — `DiskManager::with_durability_mode(mode)` at construction, or `disk.set_durability_mode(mode)` at runtime.
* **Read-only mount** — `DiskManager::open_read_only*` verifies WAL cleanliness (`cleanly_unmounted == true` or empty ring) without writing; refuses dirty journals.
* **Manual checkpoint** — `disk.checkpoint_journal_now()` forces a checkpoint and returns discarded transaction count.

## Testing & Verification

* **Integration tests** — `tests/journal_test.rs` (append, wrap, recover, checkpoint, CRC, idempotent apply), `tests/rename_test.rs` (WAL-atomic rename), `tests/auto_defrag_test.rs` (WAL-atomic defragmentation), `tests/read_only_mode_test.rs` (read-only rejects dirty journal).
* **Kani formal proofs** — In `src/journal.rs`:
  * CRC32C detects every single-bit flip (`proof_crc32c_detects_single_bit_flip`)
  * Ring cursor arithmetic never leaves the ring (`proof_ring_cursor_advance_stays_in_ring`)
  * Checkpoint empties the ring (`proof_checkpoint_empties_ring`)
  * `used()` invariants (`proof_ring_used_invariants`)
  * `append` bounds guarantee (`proof_ring_append_bounds_guarantee`)
  * `checkpoint_to` monotonicity (`proof_ring_checkpoint_to_monotonicity`)
  * Idempotent `apply_op_in_place` for all variants
  * Bitmap op coalescing soundness
  * Epoch filter `should_replay_frame_epoch` correctness
  * `JournalState` encode/decode bijection
  * `MetadataOp` encode/decode round-trip

## Related Pages

* [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) — Durability modes, `ImageBacking`, flush mechanics.
* [Crash Safety Testing](../testing/crash_safety_testing.md) — Torn-write injection, power-loss simulation, idempotent replay validation.
* [FSCK Workflow](../workflows/fsck_workflow.md) — Offline consistency checks when journal recovery is insufficient.
