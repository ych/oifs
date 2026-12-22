---
type: "Reference"
title: "DiskManager & Persistence"
description: "Central coordinator for OIFS storage: image open/create, superblock management, inode CRUD, data read/write with compression/encryption, durability modes, flush/msync, read-only mounts, atomic rename, cross-image reflink/transfer tiers, image resize, and crash-safe persistence."
tags: ["disk-manager", "persistence", "storage", "durability", "encryption", "compression", "superblock", "inode", "reflink", "atomic-rename", "resize"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# DiskManager & Persistence

[`DiskManager`](../../src/disk.rs#L324-L327) is the central coordinator of the OIFS storage engine. It provides the single authoritative interface between raw on-disk bytes and high-level filesystem operations (file and directory creation, reads, writes, deletion, path resolution, defragmentation, integrity checks, and cross-image fast transfers).

## DiskManagerInner State

Internally, state is maintained by `DiskManagerInner` ([`src/disk.rs#L191-L213`](../../src/disk.rs#L191-L213)), wrapped in an `Arc<SendRwLock<CachePadded<DiskManagerInner>>>` ([`src/disk.rs#L1168-L1168`](../../src/disk.rs#L1168-L1168)) using a custom writer-preferring read-write lock whose guards are `Send` + `Sync` ([`src/sync.rs#L19-L56`](../../src/sync.rs#L19-L56)):

- **`file`**: The underlying host image file handle with an exclusive POSIX advisory lock (`F_OFD_SETLK` with `F_WRLCK` for read-write, `F_RDLCK` for read-only).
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

## OpenOptions — Fluent Builder for Open/Create/Mount

[`OpenOptions`](../../src/open_options.rs#L1-L271) is the preferred fluent builder for configuring and opening or creating a `DiskManager` image, replacing the positional `DiskManager::open_*` helpers.

```rust
use oifs::prelude::*;

let dm = OpenOptions::new()
    .size_mb(32)
    .journal(true)
    .storage_mode(StorageMode::Mmap)
    .open("workspace.img")?;
```

### Configuration Options

| Method | Effect |
|--------|--------|
| `size_bytes(bytes)` / `size_mb(mib)` | Initial container size when creating a new image (default 16 MiB). |
| `journal(enabled)` | Enable/disable the CRC32C Metadata WAL when creating a new image (default `true`). |
| `read_only(read_only)` | Open existing image in strictly read-only mode (`O_RDONLY`, shared OS lock, `PROT_READ` mmap, zero disk writes). |
| `password(passphrase)` | Passphrase used to create or unlock an encrypted image (redacted from `Debug`, zeroed on drop). |
| `cipher(cipher)` | AEAD cipher suite for new encrypted images (`Aes256Gcm`, `XChaCha20Poly1305`). |
| `argon2_params(params)` | Persisted Argon2id parameters for new encrypted images. |
| `storage_mode(mode)` | Explicit backing storage engine (`Mmap`, `MmapReadOnly`, `FileIo`, `IoUring`). |
| `durability(mode)` | Override the `DurabilityMode` immediately after opening (read-write only). |
| `auto_grow(config)` | Apply `AutoGrowConfig` immediately after opening (read-write only). |

### Factory Methods (Legacy, Still Supported)

All factory methods converge on the internal `init_or_open_with_key_and_cipher_and_argon2` ([`src/disk.rs#L2873`](../../src/disk.rs#L2873)):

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
2. **POSIX Advisory Lock**: `F_OFD_SETLK` with `F_RDLCK` — multiple readers may coexist; writers block.
3. **`DiskManagerInner::read_only = true`** — every public mutating method returns `DiskManagerError::ReadOnly` before acquiring the write lock.
4. **`ImageBacking::MmapReadOnly`** — memory map created with `PROT_READ` only; kernel rejects `msync`/write faults.
5. **No Journal Recovery / No Clean-Shutdown Write** — read-only mounts never modify the image, not even the journal header.

## ReadSession & FileReadHandle (MVCC Reads)

### ReadSession

[`ReadSession`](../../src/disk.rs#L12962-L13100) holds a shared read lock (`SendRwLockReadGuard`) over the filesystem for its entire lifetime. Created via [`DiskManager::begin_read`](../../src/disk.rs#L7425-L7429), it eliminates per-call `RwLock` atomic reader-count contention across concurrent reader threads.

Key properties:
- **Send + Sync** — safe to move across threads.
- Holds the shared lock until dropped; concurrent writers wait until all active `ReadSession`s are dropped.
- Scoped to bounded read batches to avoid starving writers.

Operations available without re-acquiring the outer lock:
- `root_inode()` — root directory inode ID
- `lookup(parent_inode_id, name)` — directory entry lookup
- `read_inode(inode_id)` — inode metadata
- `read_allocated_inode(inode_id)` — inode metadata (fails if unallocated)
- `is_inode_allocated(inode_id)` — allocation check
- `inode_gen(inode_id)` — mutation generation for optimistic concurrency
- `list_dir(dir_inode_id)` — directory listing
- `read_data(inode_id)` — full file read
- `read_at(inode_id, offset, buf)` — positional read
- `open_file(inode_id)` — returns a pinned `FileReadHandle`

### FileReadHandle

[`FileReadHandle`](../../src/disk.rs#L13102-L13370) pins a validated regular file `Inode` within a `ReadSession` so repeated `read_at` calls skip both outer `RwLock` acquisition and `BoundedInodeCache` lookups.

Fast paths:
- **Single-block raw fast path** (`is_raw_fast`): For uncompressed, unencrypted, non-seekable, unfiltered files, reads that stay within a single 4 KiB block copy directly from the memory-mapped region (Mmap) or pinned page cache (`DataPageCache`, `FileIo`) with zero heap allocation.
- **Zero-copy mmap slice** (`mmap_slice`): Under `StorageMode::Mmap`, returns `&'s [u8]` directly into the memory-mapped region when the requested range is physically contiguous with no sparse holes.
- **PinnedReadSlice** (`pinned_slice`): Returns `PinnedReadSlice<'s>` — either `Mmap(&'s [u8])` for contiguous extents under Mmap, or `CachedPage { page: Arc<[u8; 4096]>, offset, len }` for single-block reads under `FileIo` (page isolated by COW if overwritten while pinned).
- Falls back to `read_at` (full decode pipeline) when zero-copy is not applicable.

### PinnedReadSlice

```rust
pub enum PinnedReadSlice<'s> {
    Mmap(&'s [u8]),
    CachedPage { page: Arc<[u8; BLOCK_SIZE]>, offset: usize, len: usize },
}
```

Derefs to `&[u8]` for seamless use with any byte-slice consumer.

## OifsAsyncTask (Inline Fast-Path & Group-Commit)

[`OifsAsyncTask<T>`](../../src/disk.rs#L13466-L13660) is a unified async handle implementing `Future` for zero-dependency `.await` in any Rust runtime (`tokio`, `smol`, `futures::executor::block_on`), while also supporting synchronous polling (`is_ready`, `try_take`) and blocking wait (`wait`).

### Inline Fast-Path

Hot cache-hit and `Mmap` reads complete in **~50 ns** via `OifsAsyncTask::ready(val)` — zero heap allocation, zero thread hop, zero wake. The result is stored inline in the struct.

### Background Spawn

When work cannot complete inline, `OifsAsyncTask::spawn(work)` submits a closure to a persistent thread pool (`oifs-async-*` workers, 2–8 threads based on CPU count). The task holds an `Arc<AsyncTaskState<T>>` with a `Condvar` for completion notification.

### Drop Policy

`spawn_with_drop_policy(work, wait_on_drop)` controls whether dropping an unfinished task blocks until completion (required for FFI callers passing borrowed output buffers).

## Durability Modes

[`DurabilityMode`](../../src/disk.rs#L329-L365) controls when and how `msync` is called on the backing memory map. Shared mappings (`MAP_SHARED`) write directly to the OS page cache, ensuring modifications survive process crashes. Durability policies balance power-loss resilience against write throughput.

| Mode | Behavior | Guarantees | Typical Use Case |
|------|----------|------------|------------------|
| **`Lazy` (default, 0)** | No per-mutation `msync`. Changes visible immediately to all processes, survive process crashes (SIGKILL). Persistence across power loss on explicit `flush()`, `Drop`, or kernel writeback. | Process-crash safe; power-loss **not** guaranteed per mutation. | High-throughput bulk writes, import pipelines. |
| **`RangeAsync` (1)** | Accumulates modified byte ranges in `pending_async_ranges`; drains coalesced batches asynchronously via `msync(MS_ASYNC)` outside the write lock. Avoids full VMA scans. | Schedules dirty pages for early writeback; power-loss window limited to batch interval. | Balanced latency/throughput for interactive workloads. |
| **`Strict` (2)** | Synchronously flushes modified ranges via `msync(MS_SYNC)` on every mutation before returning. | Data reaches physical storage before the call returns. | Critical metadata, financial records, WAL-dependent layers. |
| **`LegacyWholeMmapAsync` (3)** | Asynchronously flushes the entire virtual memory map after every mutation (legacy behavior). | Same as `RangeAsync` but with higher syscall overhead. | Compatibility with older deployments. |

### Implementation Details

- **`sync_mutation_ranges`** ([`src/disk.rs#L771`](../../src/disk.rs#L771)): Dispatches based on `durability_mode`.
  - `Lazy`: no-op.
  - `RangeAsync`: coalesces adjacent/overlapping ranges with a `BLOCK_SIZE` bridge, accumulates in `pending_async_ranges`; triggers inline drain when thresholds exceeded (`RANGE_ASYNC_BATCH_OPS=64`, `RANGE_ASYNC_BATCH_BYTES=4 MiB`, 256 ranges); otherwise sets `async_drain_ready` for background drain.
  - `Strict`: coalesces ranges with `STRICT_GAP_BRIDGE_BYTES=64 KiB`; uses ranged `flush_range` when backed by Mmap or ≤4 ranges; falls back to full `flush()` otherwise.
  - `LegacyWholeMmapAsync`: calls `flush_async()` on the backing.

- **Background Drain**: `maybe_drain_async_ranges()` (called after write lock release) takes the batch and calls `flush_async_batch` without holding any lock.

## Write Path Architecture (Three-Stage Pipeline)

[`write_data_with_filters`](../../src/disk.rs#L8791) and its inner implementation use a three-stage approach to maximize concurrency:

### Stage 1: Shared Read Lock (Inspection & Fast-Path Detection)

Acquires `inner.read()` once, inspects the inode, and classifies the write into one of four categories:

1. **Seekable 64K fast path** (`INODE_FLAG_SEEKABLE_64K` or `CompressionMode::Seekable`): Delegates to `finish_chunked_64k_pipeline`.
2. **Encrypted partial-write transparent upgrade**: Non-zero offset or partial overwrite on encrypted Format-v2+ files without filters → upgrades to 64 KiB context-bound AEAD chunks (O(1) per-chunk COW instead of O(N²) whole-file decrypt+splice+re-encrypt).
3. **Compressed partial-write transparent upgrade**: Non-zero offset on stream-compressed Format-v2+ files ≥128 KiB without filters → upgrades to Seekable 64K.
4. **Standard path**: Captures `initial_inode`, `initial_gen`, optional `existing_decompressed` (for transformed payloads), encryption key/scheme, and default compression dictionary; then **drops the read lock immediately**.

### Stage 2: Zero Filesystem Locks (CPU-Bound Processing)

Performs filtering (Delta/Shuffle/Bitshuffle), Zstd compression (with optional dictionary), and XChaCha20-Poly1305 / AES-256-GCM-SIV encryption entirely outside the lock via `plan_write_prepared_with_dict` ([`src/disk.rs#L8324`](../../src/disk.rs#L8324)). Produces a `WritePlan` with four cases:

| Case | Description | Frees Previous Blocks? | Rewrites Filter Metadata? |
|------|-------------|------------------------|---------------------------|
| `FullOverwrite` | Complete new payload from offset 0 | Yes | Yes (if pipeline active) |
| `CompressedAppend` | Append new Zstd frame to existing stream | No | No |
| `Recompress` | Rebuild whole stream with new data | Yes | Yes |
| `Raw` | Direct block write (uncompressed, unencrypted) | No | No |

Stack-staged AAD binds ciphertext to the file with zero allocations.

### Stage 3: Exclusive Write Lock (Commit & Sync)

Acquires `inner.write()`, re-validates `inode_gen` (CAS staleness check), and commits:

- **Journaled images**: Stages through `AllocSim` (simulated allocation), builds `MetadataOp` post-images, commits a single WAL transaction via `commit_and_sync_journal_tx` ([`src/journal.rs`](../../src/journal.rs)), then applies hint updates in the commit callback.
- **Legacy images**: In-place write via `write_buffer_at_offset`, updates inode, calls `sync_mutation_ranges` per durability mode.

The `inode_write_gen` (4096 slots, indexed by `inode_id & 4095`) provides lock-free staleness detection even within the same 1-second timestamp resolution.

## Data Read Pipeline (`read_data_internal`)

[`read_data_internal`](../../src/disk.rs#L7081) gathers physical blocks across all indirection tiers using 64-bit word pointer resolution via `walk_payload_blocks` ([`src/disk.rs#L6781`](../../src/disk.rs#L6781)), then applies a reverse pipeline:

1. **Block Resolution**: Direct (0–9), single-indirect (10), double-indirect (11), triple-indirect. Batch reads pointer blocks to minimize `with_indirect_block` calls.
2. **Raw Data Collection**:
   - Mmap: coalesces contiguous runs, uses zeroed or unzeroed allocation based on hole detection.
   - FileIo: builds `ExtentList` of `(disk_offset, file_offset, len)` for single submission to `IoEngine`.
3. **Decryption** (if `inode.encrypted`): XChaCha20-Poly1305 (v1) or AES-256-GCM-SIV (v2/v3) with stack-staged AAD bound to `inode_id` and encryption scheme.
4. **Decompression** (if `compressed_size > 0`): Zstd multi-frame streaming decompression with dictionary support (concatenated frames, mixed dict/non-dict).
5. **Filter Unapplication** (if filters active): Delta/Shuffle/Bitshuffle in reverse order.

Zero-copy contiguous Mmap fast path for unencrypted compressed files avoids allocating/copying compressed blocks.

## WriteBatch & BatchCommitResult (Explicit Multi-Operation Batches)

[`WriteBatch`](../../src/disk/batch.rs#L61-L135) allows coalescing multiple `CreateFileWithData`, `Mkdir`, `Delete`, and `Rename` operations into a single atomic commit.

### BatchOp Types

```rust
pub enum BatchOp {
    CreateFileWithData { parent_inode_id: u64, name: String, data: Vec<u8>, compression_mode: CompressionMode, filter_config: FilterConfig },
    Mkdir { parent_inode_id: u64, name: String },
    Delete { parent_inode_id: u64, name: String },
    Rename { old_parent_inode_id: u64, old_name: String, new_parent_inode_id: u64, new_name: String },
}
```

### Usage

```rust
let mut batch = dm.begin_write_batch();
batch.create_file_with_data(parent, "file1.txt", b"data", CompressionMode::Zstd { level: 3 });
batch.mkdir(parent, "subdir");
batch.rename(old_parent, "old.txt", new_parent, "new.txt");
let result = batch.commit()?;
```

### BatchCommitResult

[`BatchCommitResult`](../../src/disk/batch.rs#L45-L53) summarizes the commit outcome:

```rust
pub struct BatchCommitResult {
    pub created_inodes: Vec<u64>,      // Inode IDs allocated for CreateFileWithData and Mkdir ops, in batch order
    pub ops_executed: usize,            // Total number of operations executed from the batch
    pub wal_transactions: usize,        // Number of WAL transactions committed (0 when journaling is disabled)
}
```

### Execution Stages

1. **Validation**: Validates filenames syntactically before any lock acquisition.
2. **Stage 1 + 2 (Lock-Free Compression)**: Prepares all payloads (compression, encryption, filters) outside locks.
3. **Capacity Reservation**: Ensures sufficient free blocks/inodes via `ensure_capacity_for`.
4. **Stage 3 (Exclusive Write Lock)**: Atomic pre-validation (no partial commits on logical errors), then commits via:
   - **Journaled**: One or more WAL transactions (capped at `BATCH_WAL_BUDGET=96 KiB` per commit to stay within the 128 KiB ring).
   - **Legacy**: Single exclusive lock acquisition with one coalesced range-sync pass.

## Atomic Rename Implementation

[`rename_detailed_inner`](../../src/disk.rs#L10769) implements POSIX `renameat2` semantics with `RENAME_NOREPLACE` option. All mutations are staged in memory as post-images of directory blocks and inodes, then committed atomically.

### Crash-Safe Algorithm

1. **Validation**: Both parents are directories; source exists; destination checks (`ENOTEMPTY`, `EISDIR`, `ENOTDIR`, self-move, ancestor check).
2. **Stage Directory Block Post-Images** in a `BTreeMap<u64, Vec<u8>>`:
   - Remove old entry from source block.
   - If overwriting destination, remove its entry from destination block.
   - Insert new entry pointing to source inode into target block (existing with free slot or newly allocated block).
   - Seal CRC32C on modified blocks if `metadata_crc` enabled.
3. **Journal or In-Place Commit**:
   - **Journaled**: Builds `MetadataOp` list (directory block writes/slices, inode updates, bitmap clears for overwritten inode/blocks), commits single WAL transaction via `commit_and_sync_journal_tx`, updates hints in callback.
   - **Legacy**: Writes modified blocks in-place, updates parent inodes, frees overwritten blocks/inodes, calls `sync_mutation_ranges`.
4. **Cache Invalidation**: Invalidates `dir_cache`, `inode_cache`, payload caches for overwritten inode; bumps `inode_gen` for overwritten inode.

### Key Safety Properties

- **Single WAL Transaction**: All metadata changes (source dir, dest dir, overwritten inode, bitmaps) commit atomically.
- **Idempotent Redo**: Journal post-images are absolute; replaying any number of times yields identical state.
- **No Partial Exposure**: Readers holding `ReadSession` see either the old or new directory state, never a torn intermediate.
- **Overwritten Inode/Blocks Freed**: Freed only after new directory entry is durable; `fsck` would find no `missing_blocks` or `cross_linked_blocks`.

## Journaling & Crash Recovery

### Journal Layout

- Block 3: Journal Header (magic `0x4A52_4E4C` "JRNL", `cleanly_unmounted`, head/tail/tx_seq/master_epoch).
- Blocks 4–35: 32-block circular ring buffer for transaction frames.
- Frame format: `TX_MAGIC` (`0x5741_4C54` legacy) or `TX_MAGIC_V2` (`0x5741_4C32` epoch-fenced) + header (seq, epoch, payload_len, CRC32C) + payload (bincode `MetadataOp` sequence) + `TX_COMMIT_MARKER` (`0xDEAD_BEEF`).

### Recovery Flow

On mount of a journaled image:
1. `JournalRing::open` reads header, validates magic.
2. `recover(|ops| ...)` ([`src/journal.rs#L1875-L1910`](../../src/journal.rs#L1875-L1910)) walks frames from `tail` to `head`, decodes each (CRC32C verified), applies `MetadataOp` in-place.
3. `recover_with_min_epoch(min_epoch, apply)` filters out stale zombie frames (`0 < tx.master_epoch < min_epoch`).
4. After replay, header updated: `cleanly_unmounted = true`, `tail = head`, `tx_seq` preserved.

### AllocSim (Allocation Staging)

[`AllocSim`](../../src/journal.rs#L3964) simulates block/inode allocation against copied bitmaps *before* any disk mutation. Predicts exact IDs the real allocator would hand out. Used by all journaled create/write paths to build post-images for the WAL. Lazily materializes data bitmap copy (zero overhead for pure in-place overwrites).

### MetadataOp Types

Post-image operations (idempotent redo):
- `WriteInode { inode_id, inode_bytes: Box<[u8; 256]> }`
- `WriteBlockSlice { block_id, offset, data: Vec<u8> }` (minimal diff or full slice)
- `SetInodeBitmap { inode_id, allocated: bool }`
- `SetDataBitmap { block_id, allocated: bool }`
- `WriteIndirectBlock { block_id, data: Box<[u8; 4096]> }`

## Storage Engine Selection

[`StorageMode`](../../src/storage.rs) selects the I/O backend at mount time:

| Mode | Backend | Read Path | Write Path | Use Case |
|------|---------|-----------|------------|----------|
| `Mmap` | `mmap(PROT_READ\|PROT_WRITE)` | Direct memory access, zero-copy | `msync` per durability mode | Default, highest throughput |
| `MmapReadOnly` | `mmap(PROT_READ)` | Direct memory access, zero-copy | **Forbidden** | Read-only mounts, forensics |
| `FileIo` | `pread`/`pwrite` + page cache | Coalesced extents via `IoEngine` | `pwrite` + `sync_data` | Non-Linux, containers, NFS |
| `IoUring` | `io_uring` (Linux 5.1+) | Async batched reads | Async batched writes + `fsync` | High-concurrency, low-latency |

`DiskManager::open_with_options` and read-only variants accept explicit `StorageMode`.

## Block 0 Layout & Feature Flags

Block 0 (`BLOCK_SIZE=4096`) contains:
- `[0..128)`: `SuperBlock` (bincode, fixed layout v2+)
- `[128..192)`: `FeatureFlagsHeader` (`compat`, `ro_compat`, `incompat` bitmasks) — unknown `incompat` bits reject mount.
- `[192..256)`: `MasterFencingSlot` (epoch, timestamp, owner_id, CRC32C) — writer fencing across remounts.
- `[256..)`: Optional `KeyslotTable` (KEK-wrapped DEK for multi-password support).

The fencing slot is promoted atomically on every non-read-only mount; a stale writer detects epoch mismatch on next operation and receives `StaleMasterEpoch`.

## Inode Format Versions

- **v1** (legacy): bincode prefix overlay on 256-byte slot; variable length.
- **v2+** (fixed): Deterministic 256-byte binary layout; zero-padded; byte-identical output from `encode_inode_slot` and journal post-images. `FORMAT_VERSION_FIXED_INODE` marks the transition.

## Cross-Image Fast Transfers

[`transfer`](../../src/disk/transfer.rs) module provides tiered cross-image operations:
- **Reflink** (`FICLONE`/`FICLONERANGE`): Metadata-only COW on supported filesystems (ext4, XFS, Btrfs, F2FS).
- **Splice** (`copy_file_range`/`splice`): Kernel zero-copy data transfer without userspace copies.
- **Logical Rebase**: For seekable 64K files — re-interprets chunk boundaries without data copy.
- **Fallback Copy**: Buffered read/write with optional compression/encryption translation.

All tiers verify source/destination inode compatibility (compression mode, encryption, filters) before committing.

## Image Resize & Vacuum

- **Grow** (`resize_image`): Extends image file, expands bitmaps, updates superblock geometry, flushes. Auto-grow triggered on `NoSpace` if enabled.
- **Shrink** (`resize_image` with `ResizeMethod::Shrink`): Requires free space at end; compacts inode/data bitmaps.
- **Vacuum** (`vacuum`): Relocates allocated blocks toward start of data area to create trailing free space for shrink; optionally defragments files.

## Consistency Checking (`fsck`)

[`scrub`/`fsck`](../../src/disk/maintenance.rs) validates:
- Orphan inodes (allocated but unreferenced).
- Leaked blocks (bitmap allocated, no inode reference).
- Missing blocks (inode reference, bitmap free).
- Cross-linked blocks (multiple inode references).
- Corrupted inodes (decode failure or CRC32C mismatch).

Reports `FsckReport` with detailed lists; can optionally repair (promote orphans to lost+found, clear leaked bits).

## Metrics & Observability

`DiskManagerInner::metrics` (`Arc<DiskMetrics>`) provides:
- Latency histograms for read/write/metadata/flush.
- Operation counters (reads, writes, flushes, cache hits/misses).
- Background task queue depths.
- Exposed via `DiskManager::metrics()` for Prometheus/OTel integration.

## Key Invariants & Failure Semantics

| Invariant | Enforcement |
|-----------|-------------|
| Single writer at a time | `F_OFD_SETLK` + `fencing_slot` epoch |
| No metadata mutation without journal (journaled images) | All mutating paths stage via `AllocSim` → WAL transaction |
| Readers never see torn state | MVCC via `ReadSession` + atomic directory block post-images |
| Encrypted files never expose plaintext | `read_data_internal` rejects unencrypted inodes on encrypted FS; AEAD decrypt verifies integrity |
| Compressed size bounds enforced | `MAX_DECOMPRESSED_STREAM_BYTES=256 MiB`; `MAX_READ_DATA_BYTES=2 GiB` |
| Power-loss atomicity | Journal redo + `msync` per durability mode; legacy path uses range sync |
| Writer fencing across remounts | Monotonic epoch in Block 0; stale writer receives `StaleMasterEpoch` |

## Extension Points

- **Custom Zstd Dictionaries**: `register_zstd_dictionary(dict_id, bytes)` → `ZstdDictRegistry` (per-mount `CDict`/`DDict` cache).
- **Pre-compression Filters**: Delta, Shuffle, Bitshuffle with element `typesize` (1/2/4/8/16) — applied before Zstd, unapplied after decompression.
- **Seekable 64K Chunked Format**: Independent 64 KiB AEAD chunks for random-access encrypted/compressed files.
- **Async I/O Engines**: Implement `IoBackend` trait for custom backends (e.g., SPDK, Vhost-user-blk).
- **FFI / IPC / FUSE / NFS**: All layer on `DiskManager` + `ReadSession` + `OifsAsyncTask`.

## Related Pages

- [Async I/O & Engines](../architecture/async_io_and_engines.md)
- [Journal Architecture](../architecture/journal.md)
- [Atomic Rename & Operations](../architecture/rename_and_atomic_ops.md)
- [Storage Engines](../architecture/storage_engines.md)
- [Basic Operations Workflow](../workflows/basic_operations.md)
