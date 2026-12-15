---
type: "Reference"
title: "DiskManager & Persistence"
description: "Central coordinator for OIFS storage: image open/create, superblock management, inode CRUD, data read/write with compression/encryption, durability modes, flush/msync, read-only mounts, atomic rename, cross-image reflink/transfer tiers, image resize, and crash-safe persistence."
tags: ["disk-manager", "persistence", "storage", "durability", "encryption", "compression", "superblock", "inode", "reflink", "atomic-rename", "resize"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

# DiskManager & Persistence

[`DiskManager`](../../src/disk.rs#L324-L327) is the central coordinator of the OIFS storage engine. It provides the single authoritative interface between raw on-disk bytes and high-level filesystem operations (file and directory creation, reads, writes, deletion, path resolution, defragmentation, integrity checks, and cross-image fast transfers).

## DiskManagerInner State

Internally, state is maintained by `DiskManagerInner` ([`src/disk.rs#L191-L213`](../../src/disk.rs#L191-L213)), wrapped in an `Arc<SendRwLock<CachePadded<DiskManagerInner>>>` ([`src/disk.rs#L941-L944`](../../src/disk.rs#L941-L944)) using a custom writer-preferring read-write lock whose guards are `Send` + `Sync`:

- **`file`**: The underlying host image file handle with an exclusive POSIX advisory lock (`F_SETLK` with `F_WRLCK` for read-write, `F_RDLCK` for read-only).
- **`backing`**: The active storage engine (`ImageBacking`) supporting `Mmap` (shared `PROT_READ|PROT_WRITE`), `MmapReadOnly` (shared `PROT_READ`), `Pread`, and `IoUring` backends.
- **`superblock`**: In-memory cached copy of the deserialized `SuperBlock` ([`src/superblock.rs`](../../src/superblock.rs)).
- **`encryption_key`**: Derived cryptographic key (`Option<EncryptionKey>`) used for authenticated AEAD encryption.
- **`password_verifier`**: Keyed BLAKE2b verifier of the mount password for session re-authentication.
- **`free_block_hint`** and **`free_inode_hint`**: Allocation watermarks that convert sequential bitmap scans into amortized $O(1)$ operations.
- **`inode_cache`**: In-memory zero-copy cache (`RwLock<BoundedInodeCache>`) avoiding redundant bincode deserialization.
- **`dir_cache`**: Sharded per-directory name index (`ShardedDirCache`) providing $O(1)$ path queries.
- **`chunk_read_cache`**: `RwLock<ChunkReadCache>` — bounded sub-chunk decompression cache for seekable 64K `read_at`.
- **`decoded_blob_cache`**: `Mutex<DecodedBlobCache>` — bounded decoded-payload cache for non-seekable `read_at` (compressed/encrypted files ≤ 16 MiB).
- **`durability_mode`**: `AtomicU8` durability policy governing `msync` flush behavior on writes.
- **`pending_async_ranges`**: `Mutex<PendingAsyncRanges>` — batched dirty-range accumulator for `DurabilityMode::RangeAsync`.
- **`async_drain_ready`**: `Arc<AtomicBool>` — fast atomic flag set when `pending_async_ranges` reaches its drain threshold.
- **`io_engine`**: Pluggable data-block read engine supporting `Mmap`, `Pread`, and Linux `io_uring` backends.
- **`inode_write_gen`**: Per-inode write generation counters (indexed by `inode_id & 4095`) for lock-free Stage-1 → Stage-3 staleness detection.
- **`read_only`**: `bool` — strictly read-only mount (`F_RDLCK`, zero disk writes).
- **`zstd_dicts`**: `Arc<ZstdDictRegistry>` — custom Zstd dictionaries registered on this mount.
- **`auto_grow`**: `AutoGrowConfig` — policy controlling automatic image growth on block/inode exhaustion.
- **`sync_mutex`**: `Mutex<()>` — serializes `flush`/`flush_async` to prevent redundant writeback storms.
- **`fencing_slot` / `fencing_slot_raw`**: Monotonic master-epoch token in Block 0 `[192..256)` for writer fencing across remounts.

## Open / Create / Mount Flows

`DiskManager` exposes a family of factory methods that cover all common provisioning scenarios:

| Method | Use Case | Journal | Encryption | StorageMode |
|--------|----------|---------|------------|-------------|
| `open(path, size)` | Open existing or create new | No | No | Default (Mmap) |
| `open_with_options(path, size, pwd, journaled, mode)` | Full control | Opt-in | Opt-in | Explicit |
| `open_journaled(path, size)` | New or existing with WAL | Yes | No | Default |
| `create_encrypted(path, size, pwd)` | New encrypted FS | No | Yes | Default |
| `create_encrypted_journaled(path, size, pwd)` | New encrypted + WAL | Yes | Yes | Default |
| `open_read_only(path)` | **Read-only mount** | N/A | Optional | Default |
| `open_read_only_with_password(path, pwd)` | Encrypted read-only | N/A | Required | Default |
| `open_read_only_with_storage_mode(path, pwd, mode)` | Encrypted read-only + explicit I/O | N/A | Optional | Explicit |

### Mount Sequence (`init_or_open_with_key_and_cipher_and_argon2`)

All factory methods converge on the internal `init_or_open_with_key_and_cipher_and_argon2` ([`src/disk.rs#L2873`](../../src/disk.rs#L2873)) which performs the following atomic mount sequence:

1. **File Lock Acquisition** ([`src/disk.rs#L3150-L3180`](../../src/disk.rs#L3150-L3180))  
   - Read-write: `fcntl(F_OFD_SETLK, F_WRLCK)` — exclusive open-file-description lock; fails if another process holds any lock.  
   - Read-only: `fcntl(F_OFD_SETLK, F_RDLCK)` — shared lock; multiple readers may hold it simultaneously; writers requesting `F_WRLCK` block.

2. **Superblock Read & Validation** ([`src/disk.rs#L3200-L3320`](../../src/disk.rs#L3200-L3320))  
   Reads block 0, deserializes `SuperBlock`, checks magic (`0x4F494653`), and validates geometry against image size.

3. **Encryption Key Derivation** ([`src/disk.rs#L3250-L3300`](../../src/disk.rs#L3250-L3300))  
   If `superblock.encrypted`:
   - Derives `EncryptionKey` from password + `encryption_salt` (Argon2id) or unwraps a keyslot-protected DEK.
   - Computes `password_verifier` (keyed BLAKE2b) for session reuse.

4. **Storage Engine Initialization** ([`src/disk.rs#L3350-L3380`](../../src/disk.rs#L3350-L3380))  
   - `StorageMode::Mmap`: `mmap` with `PROT_READ|PROT_WRITE` (or `PROT_READ` for read-only).  
   - `StorageMode::FileIo`: `Pread`/`IoUring` with optional user-space page cache.  
   - Loads in-memory bitmap mirrors and journal region for `FileIo`.

5. **Journal Recovery (journaled images, non-read-only)** ([`src/disk.rs#L3400-L3450`](../../src/disk.rs#L3400-L3450))  
   - Snapshots the WAL ring, decodes & validates frames (CRC32C).  
   - Redo-replays every `MetadataOp` in-place against the image.  
   - Flushes replayed metadata, then resets ring header to `cleanly_unmounted = true`.

6. **Clean-shutdown Marker (non-journaled or read-only)** ([`src/disk.rs#L3470-L3490`](../../src/disk.rs#L3470-L3490))  
   Writes `cleanly_unmounted = true` into the journal header (journaled images) so next mount skips recovery scan.

7. **Master Fencing Slot Promotion** ([`src/disk.rs#L2800-L2860`](../../src/disk.rs#L2800-L2860))  
   Atomically advances the monotonic epoch in Block 0 `[192..256)` so concurrent remounts can detect and reject stale writers.

8. **Root Inode Initialization (new images)** ([`src/disk.rs#L3500-L3540`](../../src/disk.rs#L3500-L3540))  
   Allocates inode 0 + one data block, writes root directory inode, flushes.

The resulting `DiskManager` is `Clone` + `Send + Sync`; all public methods acquire the inner `SendRwLock` as needed.

## Read-Only Mount Enforcement

`open_read_only*` variants enforce a strictly read-only mount at every layer:

1. **OS File Descriptor**: Opened `O_RDONLY` — succeeds on `0444` image files.
2. **Advisory Lock**: `fcntl(F_OFD_SETLK, F_RDLCK)` — multiple readers share the lock; any writer requesting `F_WRLCK` blocks.
3. **Memory Protection**: Under `StorageMode::Mmap`, maps `PROT_READ` (`MmapReadOnly` backing). No `PROT_WRITE` pages exist.
4. **Write Path Guards**: Every mutating public method begins with `if guard.read_only { return Err(ReadOnly); }`.
5. **Journal State Check**: On journaled images, verifies `0` unrecovered transactions remain (`is_journal_clean_read_only`). A dirty journal forces the caller to open read-write first.

## Data Read Path

### `read_data_internal` — Full-File Sequential Read

`read_data_internal` ([`src/disk.rs#L6721`](../../src/disk.rs#L6721)) handles sequential reads of an entire file:

1. **Seekable 64K Fast Path**: If `INODE_FLAG_SEEKABLE_64K` is set, delegates to `read_chunked_64k_internal` for per-chunk parallel decompression.
2. **Physical Block Resolution**: Calls `walk_payload_blocks` which resolves logical blocks across direct (0–9), single-indirect (10), double-indirect (11), and triple-indirect tiers using 64-bit word pointer reads from the backing store.
3. **Zero-Copy Contiguous Mmap**: For unencrypted, compressed files under `Mmap`, detects physically contiguous runs and decompresses directly from the mmap slice without intermediate allocation.
4. **Decryption**: If `inode.encrypted`, decrypts in-place using XChaCha20-Poly1305 (v1/v2) or XAES-256-GCM/AES-256-GCM-SIV (v3) with stack-staged AAD bound to `inode_id` and encryption version.
5. **Decompression**: If `compressed_size > 0`, decompresses concatenated Zstd frames (supports custom dictionaries via `ZstdDictRegistry`).
6. **Filter Unapplication**: If pre-compression filters are active (delta, shuffle, bitshuffle, typesize), applies inverse transforms in-place.

### `read_at` / `read_at_with_inode` — Positional Read

`read_at_with_inode` ([`src/disk.rs#L7580`](../../src/disk.rs#L7580)) serves random-offset reads:

- **Seekable 64K**: Decompresses only the affected 64 KiB chunks via `read_at_chunked_64k`.
- **Transformed Stream (compressed/encrypted/filtered ≤ 16 MiB)**: Uses `DecodedBlobCache` to avoid O(calls × file_size) full-file decode cliffs.
- **Raw Uncompressed**: `read_at_raw_blocks` coalesces contiguous physical extents and copies directly from mmap (zero intermediate allocations) or submits batched `pread`/`io_uring` reads via `IoEngine`.
- **Sparse Holes**: Logical regions without physical blocks are zero-filled without I/O.

## Data Write Path

### Three-Stage Write Pipeline (`write_data_with_filters`)

The primary write entrypoint ([`src/disk.rs#L8324`](../../src/disk.rs#L8324)) uses a three-stage architecture that minimizes exclusive-lock hold time:

#### Stage 1 — Shared Read Lock (Inspection & State Capture)
[`src/disk.rs#L8420-L8530`](../../src/disk.rs#L8420-L8530)

Acquires `inner.read()` once and:
- Detects **Seekable 64K fast path** (explicit `CompressionMode::Seekable`, or transparent upgrade for encrypted/compressed partial writes on format v2+ images).
- For standard path: reads the inode, captures `initial_gen` (from `inode_write_gen`), and if the payload is transformed (compressed/encrypted/filtered) and the write is not a full overwrite, reads the existing decompressed content into `existing_decompressed`.
- Resolves the default Zstd compression dictionary (`cdict`).
- **Releases the shared lock immediately** — no filesystem locks held during CPU-bound work.

#### Stage 2 — Zero Locks (CPU-Bound Preparation)
[`src/disk.rs#L8530-L8570`](../../src/disk.rs#L8530-L8570)

Calls `plan_write_prepared_with_dict` ([`src/disk.rs#L1284`](../../src/disk.rs#L1284)) which performs all filtering, Zstd compression, and AEAD encryption **outside any filesystem lock**, producing a `WritePlan` with one of four cases:

| Case | Trigger | Action |
|------|---------|--------|
| `FullOverwrite` | Offset 0 + truncate/empty/oversized | Build new payload from scratch; allocate fresh blocks |
| `CompressedAppend` | Append to stream-compressed, unencrypted, unfiltered file | Compress single Zstd frame; append at physical end |
| `Recompress` | Random write into transformed payload | Splice into decoded buffer; rebuild whole payload from 0 |
| `Raw` | Plain uncompressed file | Borrow caller slice directly; patch or extend in place |

#### Stage 3 — Exclusive Write Lock (Commit)
[`src/disk.rs#L8570-L8750`](../../src/disk.rs#L8570-L8750)

Acquires `inner.write()` and:
- Re-validates inode state against `initial_gen` and full field comparison (`size`, `compressed_size`, `modified_at`, `encrypted`, `encryption_nonce`, `flags`, all block pointers, filter metadata).
- If unchanged, uses the prepared `WritePlan`; otherwise re-computes under the write lock via `plan_write`.
- **Journaled images**: Stages through `AllocSim`, copies/reflinks payload extents, then commits a single WAL transaction (`MetadataOp` batch) with `WriteInode`, `WriteBlockSlice`, `SetInodeBitmap`, `SetDataBitmap` ops. `fdatasync` issued before WAL commit for kernel extent ops (`FICLONERANGE`/`copy_file_range`) or under `DurabilityMode::Strict`.
- **Legacy images**: In-place block allocation via `write_buffer_at_offset`, inode update, bitmap flush, then `sync_mutation_ranges` per durability mode.
- Bumps `inode_write_gen[inode_id & 4095]` on successful commit.

### Durability Modes & Flush Behavior

`DurabilityMode` ([`src/disk.rs#L291-L310`](../../src/disk.rs#L291-L310)) controls `sync_mutation_ranges` ([`src/disk.rs#L7230`](../../src/disk.rs#L7230)):

| Mode | Behavior | Use Case |
|------|----------|----------|
| `Lazy` (default) | No per-mutation `msync`; changes visible immediately via shared mmap / page cache; persists on explicit `flush()`, `Drop`, or OS writeback. | Bulk ingest, maximum throughput (~45x faster than `Strict`). |
| `RangeAsync` | Accumulates dirty byte ranges in `pending_async_ranges`; drains coalesced batches via `msync(MS_ASYNC)` outside the write lock when thresholds hit (`8 ops`, `256 KiB`, or `256 ranges`). | Low-latency async durability without per-op syscall overhead. |
| `Strict` | `msync(MS_SYNC)` on each mutation for the exact modified ranges (coalesced with 64 KiB gap bridging). Guarantees data on physical media before return. | Synchronous durability requirements, databases. |
| `LegacyWholeMmapAsync` | `msync(MS_ASYNC)` on the entire mapping after each mutation (legacy behavior). | Compatibility. |

`DiskManager::flush()` drains `pending_async_ranges` and issues a full `msync(MS_SYNC)` / `fdatasync`. `Drop` flushes iff the mount is read-write and not fenced out.

## Cross-Image Transfer (Three-Tier Fallback)

`transfer_file_to` ([`src/disk/transfer.rs#L1322`](../../src/disk/transfer.rs#L1322)) moves or copies a regular file between two independent OIFS images (`A.img` → `B.img`) using an automatic three-tier pipeline:

### Tier 1 — `FICLONERANGE` (Reflink)
- Linux `ioctl(FICLONERANGE)` for zero-copy, zero-space CoW extent cloning.
- Supported on Btrfs, XFS (`reflink=1`), bcachefs, NFSv4.2, Lustre Lreflink.
- On `EOPNOTSUPP`/`ENOTTY`/`EXDEV`/`ENOSYS`: caches `(src_dev, dst_dev)` as unsupported and falls to Tier 2.
- On `EINVAL`/`EPERM`/`ETXTBSY`: falls to Tier 2 for this extent only (no cache poisoning).

### Tier 2 — `copy_file_range`
- Linux `copy_file_range(2)` for kernel/server-side copy without userspace bounce buffers.
- Works on ext4, Lustre cross-OST, and any VFS supporting the syscall.

### Tier 3 — Raw Block Copy
- Portable `pread`/`pwrite` of compressed/seekable extents **without decompression**.
- Preserves Zstd frames, Seekable 64K chunks, SIMD filter metadata, and sparse holes bit-for-bit.
- Falls back to **Tier 4 — Logical Re-encode** when:
  - Either image is encrypted (independent salts, inode/chunk-bound AEAD AAD).
  - Source Zstd dictionaries are not a subset of destination dictionaries.
  - Source/destination layouts mismatch (stream vs seekable, filter metadata mismatch).

### Crash Safety & Atomicity
- **Lock Ordering**: Never holds `self.inner` while acquiring `dst.inner` — prevents AB-BA deadlocks under concurrent bidirectional transfers.
- **Source Revalidation**: After Stage 1 (extent collection) and before Stage 2 commit, re-checks that source inode generation, allocation, and directory link are unchanged.
- **Atomic Destination Replace**: Existing destination entry is overwritten inside the same WAL transaction (journaled) or with in-place directory block update (legacy) so failure never loses data.
- **Move Semantics**: `options.move_file = true` deletes source **only after** destination commits and flushes (At-Least-Once).

### Sub-Range Splice (`splice_range_to`)
[`src/disk/transfer.rs#L2200`](../../src/disk/transfer.rs#L2200) extends the pipeline to byte sub-ranges with **Sandwich (`Head / Body / Tail`)** alignment splitting:

- **Head/Tail** (unaligned): Logical read-modify-write via `read_at` + `write_data`.
- **Body** (aligned to 4 KiB for raw files, 64 KiB for Seekable 64K with identical filters): Three-tier fast path.
- **Two-Image Copy-Commit-Then-Trim**: Phase 1–2 populate & flush `dst`; Phase 3 executes `PunchHole` or `CollapseRange` on `src` in its own atomic WAL transaction + best-effort `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)`.

## Image Resize & Vacuum

### `resize` — Online Grow / Shrink
[`src/disk/resize.rs#L759`](../../src/disk/resize.rs#L759)

- **In-Place Grow** (`target_blocks ≤ max_in_place`): Extends backing file, remaps `ImageBacking`, clears new bitmap bits, persists larger superblock — O(1), zero-copy.
- **In-Place Shrink** (`target_blocks ≥ min_in_place`): Validates no live data in truncated suffix; persists smaller superblock + flush **before** `ftruncate`; updates hints.
- **Atomic Relayout** (crosses 128 MiB bitmap boundary or inode-table rebalance):
  1. Quiesces & checkpoints WAL.
  2. Plans physical relocation of all live blocks/chunks/indirects across allocated inodes into a compacted layout (`plan_physical_relayout`).
  3. Streams copies into a sibling temp image (bounded 1 MiB scratch).
  4. Writes rewritten indirects, all inode slots (v3 CRC32C), new bitmaps, clean WAL, superblock.
  5. `sync_all` temp file → `rename` swap → hot-swap `file`/`backing`/`superblock` under exclusive lock.
  6. Preserves every `inode_id`, encryption AAD, dictionary-compressed bytes, and chunk boundaries.

### `vacuum` — Space Reclamation
[`src/disk/resize.rs#L1070`](../../src/disk/resize.rs#L1070)

Computes target size from live data + configurable headroom (`min_headroom_bytes`, `headroom_percent`, `min_image_bytes`). If target crosses `min_in_place`, attempts in-place defragmentation first; on `NoSpace` or if `allow_relayout`, falls back to atomic relayout directly to the vacuum target. Returns `VacuumStats` with `bytes_reclaimed` and `blocks_relocated`.

### Auto-Grow
[`src/disk/resize.rs#L1130`](../../src/disk/resize.rs#L1130)

`AutoGrowConfig` (disabled by default) triggers proactive expansion on `AllocatorError::NoSpace` or preemptively via `ensure_capacity_for`. Growth factor `1.1–4.0` (default `1.5`), minimum increment `4 MiB`, optional hard cap. When inode exhaustion looms, simultaneously expands inode-table blocks (up to `MAX_TRACKED_INODES = 1,048,576`) and data area in a single atomic relayout.

## Concurrency Model

- **`SendRwLock<CachePadded<DiskManagerInner>>`**: Writer-preferring RW-lock with `Send`+`Sync` guards; cache-line padded to eliminate false sharing on the lock word.
- **`ReadSession` / `FileReadHandle`**: Acquire the outer lock once for a batch of lookups/reads, eliminating atomic reader-count cache-line contention under multi-threaded read workloads.
- **`inode_write_gen`**: 4096-slot generation counter array enables lock-free staleness detection between Stage 1 (read lock) and Stage 3 (write lock) without holding locks across the CPU-bound phase.
- **Lock-Free Fast Paths**: `Mmap` reads copy directly from shared mapping; `FileIo` reads batch extents via `IoEngine` without per-block locking.

## Crash-Safe Persistence Invariants

1. **Write-Ahead Logging**: Journaled images stage all metadata mutations in a WAL ring (CRC32C per frame). Recovery replays `MetadataOp` in-place before the manager is published.
2. **Ordered Data Writes**: Payload blocks are populated **before** metadata commits (journaled: via `AllocSim` + pre-commit `fdatasync` for kernel extent ops; legacy: in-place before inode/bitmap flush).
3. **Superblock Atomicity**: Block 0 is written + `flush_range(0, BLOCK_SIZE)` **after** all dependent structures (bitmaps, WAL, inode table) are durable.
4. **Fencing Epoch**: Monotonic `master_epoch` in Block 0 `[192..256)` prevents stale writers from corrupting an image after a concurrent remount.
5. **Read-Only Drop Safety**: `Drop` flushes iff `!read_only && !fenced_out`; read-only mounts never issue writes.
6. **Temp Image Atomic Swap**: Resize/relayout writes a complete, consistent sibling image, `sync_all`, then `rename` — the host filesystem guarantees atomic visibility.
