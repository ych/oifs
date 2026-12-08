---
type: "Reference"
title: "DiskManager & Persistence"
description: "Central coordinator for OIFS storage: image open/create, superblock management, inode CRUD, data read/write with compression/encryption, durability modes, flush/msync, read-only mounts, atomic rename, cross-image reflink/transfer tiers, image resize, and crash-safe persistence."
tags: ["disk-manager", "persistence", "storage", "durability", "encryption", "compression", "superblock", "inode", "reflink", "atomic-rename", "resize"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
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

All factory methods converge on the internal `init_or_open_with_key_and_cipher_and_argon2` ([`src/disk.rs#L2450`](../../src/disk.rs#L2450)) which performs the following atomic mount sequence:

1. **File Lock Acquisition** ([`src/disk.rs#L2550-L2565`](../../src/disk.rs#L2550-L2565))  
   - Read-write: `fcntl(F_SETLK, F_WRLCK)` — exclusive lock; fails if another process holds any lock.  
   - Read-only: `fcntl(F_SETLK, F_RDLCK)` — shared lock; multiple readers may hold it simultaneously; writers requesting `F_WRLCK` block.

2. **Superblock Read & Validation** ([`src/disk.rs#L1961-L2080`](../../src/disk.rs#L1961-L2080))  
   Reads block 0, deserializes `SuperBlock`, checks magic (`0x4F494653`), and validates geometry against image size.

3. **Encryption Key Derivation** ([`src/disk.rs#L2500-L2530`](../../src/disk.rs#L2500-L2530))  
   If `superblock.encrypted`:
   - Derives `EncryptionKey` from password + `encryption_salt` (Argon2id).
   - Computes `password_verifier` (keyed BLAKE2b) for session reuse.

4. **Storage Engine Initialization** ([`src/disk.rs#L2570-L2580`](../../src/disk.rs#L2570-L2580))  
   - `StorageMode::Mmap`: `mmap` with `PROT_READ|PROT_WRITE` (or `PROT_READ` for read-only).  
   - `StorageMode::FileIo`: `Pread`/`IoUring` with optional user-space page cache.  
   - Loads in-memory bitmap mirrors and journal region for `FileIo`.

5. **Journal Recovery (journaled images, non-read-only)** ([`src/disk.rs#L2585-L2595`](../../src/disk.rs#L2585-L2595))  
   - Snapshots the WAL ring, decodes & validates frames (CRC32C).  
   - Redo-replays every `MetadataOp` in-place against the image.  
   - Flushes replayed metadata, then resets ring header to `cleanly_unmounted = true`.

6. **Clean-shutdown Marker (non-journaled or read-only)** ([`src/disk.rs#L2630-L2640`](../../src/disk.rs#L2630-L2640))  
   Writes `cleanly_unmounted = true` into the journal header (journaled images) so next mount skips recovery scan.

7. **Root Inode Initialization (new images)** ([`src/disk.rs#L2600-L2620`](../../src/disk.rs#L2600-L2620))  
   Allocates inode 0 + one data block, writes root directory inode, flushes.

The resulting `DiskManager` is `Clone` + `Send + Sync`; all public methods acquire the inner `SendRwLock` as needed.

## Read-Only Mount Enforcement

`open_read_only*` variants enforce a strictly read-only mount at every layer:

1. **OS File Descriptor**: Opened `O_RDONLY` — succeeds on `0444` image files.
2. **Advisory Lock**: `fcntl(F_SETLK, F_RDLCK)` — multiple readers share the lock; any writer requesting `F_WRLCK` blocks.
3. **Memory Protection**: Under `StorageMode::Mmap`, maps `PROT_READ` (`MmapReadOnly` backing). No `PROT_WRITE` pages exist.
4. **Write Path Guards**: Every mutating public method begins with `if guard.read_only { return Err(ReadOnly); }`.
5. **Journal State Check**: On journaled images, verifies `0` unrecovered transactions remain (`is_journal_clean_read_only`). A dirty journal forces the caller to open read-write first.
6. **Drop Behavior**: `DiskManagerInner::drop` performs **zero** flushes when `read_only == true` (no `msync`, no bitmap writes).

## Durability Modes

[`DurabilityMode`](../../src/disk.rs#L251-L270) governs when modifications reach physical storage:

| Mode | Behavior | Latency | Power-Loss Guarantee |
|------|----------|---------|---------------------|
| `Lazy` (default) | No per-mutation `msync`; OS page cache + explicit `flush()`/`Drop` | Lowest (~45x throughput) | Process-crash safe; power-loss safe only after `flush()` |
| `RangeAsync` | Batches dirty byte ranges, issues `msync(MS_ASYNC)` per batch | Low | Same as `Lazy` + earlier writeback scheduling |
| `Strict` | `msync(MS_SYNC)` on every mutation | High | Data on platter before return |
| `LegacyWholeMmapAsync` | `msync(MS_ASYNC)` on entire mapping per mutation | Medium | Deprecated |

**RangeAsync batching** ([`src/disk.rs#L673-L750`](../../src/disk.rs#L673-L750)): dirty ranges are coalesced (bridging gaps ≤ 4 KiB) and accumulated in `pending_async_ranges`. When thresholds are reached (64 ops, 4 MiB, or 256 ranges), the batch is drained asynchronously outside the write lock via `flush_async_batch`.

**Strict mode** ([`src/disk.rs#L746-L770`](../../src/disk.rs#L746-L770)): issues ranged `flush_range` for each coalesced range on mmap backends; falls back to full `flush()` on FileIo or after image grow.

## Atomic Rename Implementation

[`DiskManager::rename`](../../src/disk.rs#L9179-L9275) and [`rename_detailed`](../../src/disk.rs#L9211-L9265) provide POSIX-semantics atomic rename/move within the same filesystem. The operation is crash-safe and implemented in `rename_internal` ([`src/disk.rs#L9283`](../../src/disk.rs#L9283)).

### Rename Algorithm

1. **Lock both parent directories** under the exclusive write lock; load inodes.
2. **Locate source entry** in old parent; read source inode.
3. **Validate destination**: check for self-move no-op, directory cycles, overwrite rules (`RENAME_NOREPLACE` via `rename_noreplace`), directory non-empty, and type mismatches (file↔directory).
4. **Stage directory block post-images in memory** using a `BTreeMap<u64, Vec<u8>>`:
   - Remove old entry from its block.
   - If overwriting, remove existing destination entry from its block.
   - Serialize new entry pointing to source inode.
   - Find or allocate a slot in the new parent's directory blocks.
5. **If journaled** ([`src/disk.rs#L9560`](../../src/disk.rs#L9560)):
   - Build a WAL transaction containing:
     - Data bitmap ops for freed destination blocks (if overwriting).
     - Inode bitmap op for freed destination inode.
     - `WriteBlockSlice` ops for each modified directory block (minimal diffs for in-place updates, full block for fresh allocations).
     - `WriteInode` ops for updated parent directory inodes (mtime + size).
   - Commit via `commit_and_sync_journal_tx` with `JournalTxSync` specifying which bitmaps/inodes to sync and whether to flush payload ranges.
   - Update allocation hints in post-commit closure.
6. **If non-journaled** ([`src/disk.rs#L9640`](../../src/disk.rs#L9640)):
   - Write staged directory blocks directly via `with_block_mut`.
   - Write updated parent inodes via `write_inode_internal`.
   - Free overwritten destination blocks/inodes.
   - Call `sync_mutation_ranges` with affected byte ranges (inode bitmaps, inode slots, directory blocks) per current `DurabilityMode`.
7. **Refresh in-memory caches** for both parents and invalidated destination inode; bump `inode_write_gen` for destination.

### Crash Safety

- **Journaled**: The entire rename (source unlink, optional target unlink, destination link, parent metadata updates) is a single WAL transaction. Recovery replays it atomically; a partially written transaction is ignored on next mount.
- **Non-journaled**: Each mutation is persisted individually via ranged `msync`. A crash may leave the filesystem in an intermediate state (e.g., source unlinked but destination not yet linked), but no metadata corruption occurs because each write is a valid independent update. The operation is idempotent on retry.

### Cross-Device and Move Semantics

`rename` is **same-image only**. Cross-image moves use [`transfer_file_to`](../../src/disk/transfer.rs#L1292) with `move_file: true`, which performs a 3-tier fast copy then deletes the source in a separate atomic step.

## Cross-Image Fast Transfer (3-Tier Pipeline)

[`DiskManager::transfer_file_to`](../../src/disk/transfer.rs#L1292) and [`splice_range_to`](../../src/disk/transfer.rs#L2255) implement a three-tier automatic fallback pipeline for copying file extents between two independent OIFS `.img` containers.

### Transfer Tiers

| Tier | Mechanism | Requirements | Fallback Trigger |
|------|-----------|--------------|------------------|
| **1. Reflink** | `ioctl(FICLONERANGE)` — zero-copy CoW extent clone | Linux, Btrfs/XFS/bcachefs/NFSv4.2/Lustre, both images unencrypted, compatible Zstd dictionaries | `EOPNOTSUPP`, `ENOTTY`, `EXDEV`, `ENOSYS` (cached per device pair) |
| **2. CopyFileRange** | `copy_file_range(2)` — kernel/server-side copy without userspace bounce | Linux, any FS, both images unencrypted, compatible Zstd dictionaries | `EINVAL`, `EPERM`, `ETXTBSY` (per-extent only) |
| **3. RawBlockCopy** | Portable `pread`/`pwrite` of compressed/encrypted extents (no decompression) | Any OS, both images unencrypted, compatible Zstd dictionaries | Any I/O error |
| **Fallback: LogicalReencode** | Decrypt/read + re-encrypt/write (full logical path) | Encrypted image boundary, mismatched Zstd dictionaries, unaligned RMW | Always available |

**Tier selection logic** ([`src/disk/transfer.rs#L300-L350`](../../src/disk/transfer.rs#L300-L350)):
- `should_use_raw_fast_path(src_enc, dst_enc)` → `!src_enc && !dst_enc`
- `dicts_compatible_for_raw_copy` checks that source Zstd dictionaries are a subset of destination dictionaries
- `can_splice_fast_path` verifies compatible storage layouts (both raw uncompressed, or both Seekable 64K with identical filter metadata)

### Sparse File Handling

- **Unencrypted, uncompressed files**: Physical blocks with value `0` in the data bitmap are treated as implicit zeros. `transfer_file_to` and `splice_range_to` never allocate or copy zero blocks; the destination inode simply has holes at those logical offsets.
- **Seekable 64K (`INODE_FLAG_SEEKABLE_64K`)**: Chunk entries with `start_block = 0` represent holes. The fast path copies only populated chunks; holes are recreated by writing zero `ChunkEntry` values.
- **Encrypted or stream-compressed files**: No fast path — logical re-encode path reads decrypted/decompressed data and writes fresh (potentially re-compressed/encrypted) blocks. Holes are preserved by not writing blocks for zero regions.

### `splice_range_to` Sub-Range Copy / Move

[`splice_range_to`](../../src/disk/transfer.rs#L2255) copies a byte range `[src_off, src_off+len)` from one inode to another (possibly same image) with optional source trimming:

1. **Sandwich Partitioning** (`Head / Body / Tail`) — `plan_splice_partition` splits the range at alignment granularity (`unit_size` = 4 KiB for raw, 64 KiB for Seekable 64K):
   - **Head**: Unaligned prefix → logical RMW (`read_at` + `write_data`).
   - **Body**: Aligned interior → 3-tier fast path (Reflink/CopyFileRange/RawBlockCopy).
   - **Tail**: Unaligned suffix → logical RMW.
2. **Body fast path** (journaled or non-journaled) allocates destination extents, transfers via FD-level operations, updates destination inode pointers in a single WAL transaction (or direct writes), and re-validates source generation before commit.
3. **Trim modes** (after destination commits & flushes):
   - `Keep` (default): Source unchanged.
   - `PunchHole`: Zeros `[src_off, src_off+len)` in source, keeps `size`. Frees aligned 4 KiB/64 KiB blocks, issues `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)` on host FS.
   - `CollapseRange`: Removes range from source, shrinks `size` by `len`. Shifts trailing block/chunk pointers left when aligned and unencrypted.

### `PunchHole` and `CollapseRange`

Exposed via `splice_range_to` with `trim_mode`. Also available internally for defragmentation and vacuum:
- **PunchHole**: Clears block pointers, frees OIFS data bitmap bits, optionally issues host `fallocate` punch hole. Keeps logical file size.
- **CollapseRange**: Compacts logical block/chunk arrays by removing the range, adjusts `size`, frees blocks. O(remaining units) pointer shift for aligned unencrypted files; logical re-encode otherwise.

## Image Resize & Auto-Grow

### Online Growth (`grow` / `resize`)

[`DiskManager::grow`](../../src/disk/resize.rs#L900) and [`resize`](../../src/disk/resize.rs#L950) support in-place expansion and atomic cross-boundary re-layout:

1. **In-Place Growth** (default): Extends the backing file, updates `block_count`, grows data bitmap in place. Works when new blocks fit within current bitmap/table spans.
2. **AtomicRelayout** ([`src/disk/resize.rs#L80`](../../src/disk/resize.rs#L80)): Required when crossing bitmap capacity (e.g., >32,768 blocks per bitmap block) or inode table capacity. Creates a new temporary image (`tmp.img`), streams all live inodes and data blocks to new positions (preserving inode IDs), writes fresh bitmaps/inode table/journal, then **atomically renames** the new image over the original ([`src/disk/resize.rs#L1340`](../../src/disk/resize.rs#L1340)). The rename is done under an exclusive lock on both old and new files.

### Auto-Grow

[`AutoGrowConfig`](../../src/disk/resize.rs#L1) enables automatic expansion on allocation failure. When `AllocatorError::NoSpace` is returned, the allocator computes a target size using `growth_factor` (default 1.5x, min +4 MiB) and invokes `grow` atomically. Configurable via `DiskManager::set_auto_grow`.

### Vacuum / Shrink

[`DiskManager::vacuum`](../../src/disk/resize.rs#L550) compacts the image by relocating live blocks to the front, then truncates the tail. Uses the same `AtomicRelayout` machinery when `allow_relayout: true` and metadata spans must shrink.

## Superblock Persistence

[`persist_superblock`](../../src/disk/maintenance.rs#L125) writes the in-memory `SuperBlock` (plus `KeyslotTable` header MAC when present) within Block 0 Sector 0 (≤ 512 bytes). This sector-atomic write ensures `grow`, `shrink`, `migrate`, and mount-time clean-shutdown markers survive 512-byte torn-sector power loss.

- On encrypted images: recomputes `header_mac` (BLAKE2b-256 over header fields) and `KeyslotTable.table_mac` after every superblock mutation.
- Write length is exactly `KEYSLOT_BLOCK_OFFSET` (256) or `KEYSLOT_BLOCK_OFFSET + KEYSLOT_HEADER_LEN` (304) — never the full 4 KiB block.

## Journal & WAL Atomicity

On journaled images (`SuperBlock::has_journal_layout()`), metadata mutations are grouped into WAL transactions via `commit_and_sync_journal_tx` ([`src/disk.rs#L3650`](../../src/disk.rs#L3650)). Each transaction contains `MetadataOp` entries (bitmap ops, inode writes, block slice writes). Crash recovery replays the ring in order; a partially written transaction is detected by CRC32C and skipped.

**Ordered-mode data durability**: For `DurabilityMode::Strict` or when kernel extent ops (`FICLONERANGE`, `copy_file_range`) are used, the destination file is `sync_data()`-ed **before** committing the WAL transaction, ensuring extent-tree changes persist before metadata references them.

## Defragmentation

[`DiskManager::defragment`](../../src/disk/maintenance.rs#L504) supports two modes:
- **Safe** (`DefragMode::Safe`): Creates a new image with defragmented layout (similar to `AtomicRelayout`), then atomically renames.
- **In-Place** (`DefragMode::InPlace`):
  - Non-journaled: Cycle-aware permutation of block pointers.
  - Journaled: Round-based copy-on-write within a single WAL transaction per round, updating pointers after each round commits.

Both modes preserve inode IDs and are crash-resumable.

## FFI & IPC Integration

- **C FFI** ([`src/ffi.rs#L2068`](../../src/ffi.rs#L2068)): `oifs_rename`, `oifs_batch_rename` expose atomic rename to C callers.
- **FUSE** ([`src/fuse.rs#L2951`](../../src/fuse.rs#L2951)): Implements `renameat2` with `RENAME_EXCHANGE` / `RENAME_NOREPLACE` flags.
- **NFSv3** ([`src/nfs.rs#L1763`](../../src/nfs.rs#L1763)): `NFSPROC3_RENAME` delegates to `rename_detailed`.
- **IPC Session Registry** ([`src/ipc.rs#L1239`](../../src/ipc.rs#L1239)): Uses `DiskManager::rename` to atomically swap token files.

## Key Invariants

1. **Exclusive Mount**: Only one read-write or multiple read-only processes may hold the advisory lock on an image.
2. **Superblock Sector Atomicity**: All superblock mutations fit within 512 bytes; power loss cannot corrupt the header.
3. **Journal Clean Marker**: `cleanly_unmounted = true` is written after successful recovery and on clean unmount; its absence triggers recovery scan.
4. **Inode Generation Counter**: `inode_write_gen[inode_id & 4095]` increments on every metadata mutation, enabling lock-free staleness detection across read/write lock boundaries.
5. **Durability Mode Consistency**: `sync_mutation_ranges` respects the active mode; `RangeAsync` batches never hold the write lock during `msync`.
6. **Read-Only Zero-Writes**: `Drop` performs no flushes when `read_only == true`.
7. **Cross-Image Transfer Isolation**: Source and destination locks are never held simultaneously; device-pair cache prevents repeated `FICLONERANGE` failures.
