---
type: "Reference"
title: "Storage Engines"
description: "OIFS dual storage backends—Mmap (zero-copy MAP_SHARED/PROT_READ) and FileIo (pread/pwrite + 64-shard DataPageCache)—operating over the exact same on-disk format. Covers mode selection, trade-offs, cache interactions, and coherence protocols."
tags: ["storage", "mmap", "fileio", "backend", "architecture"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
---

# Dual Storage Engine: Mmap and FileIo

OIFS provides **two distinct storage backends** that operate over the **exact same on-disk format**. The choice of backend is made at mount time and affects performance characteristics, failure modes, and operational constraints—but not the on-disk layout.

## Storage Mode Selection

### CLI and Environment

| Method | Flag / Variable | Values | Default |
|--------|-----------------|--------|---------|
| CLI (global) | `--no-mmap` | boolean | `false` |
| Environment | `OIFS_STORAGE_MODE` | `mmap`, `pread`, `file`, `file_io`, `no-mmap` | `mmap` |
| API | `DiskManager::open_with_storage_mode()` | `StorageMode::Mmap` / `StorageMode::FileIo` | — |

The `--no-mmap` flag sets a process-wide default to `StorageMode::FileIo`:

```rust
// src/bin/oifs.rs:190
#[arg(long = "no-mmap", global = true)]
no_mmap: bool,

// src/bin/oifs.rs:547
if cli.no_mmap {
    oifs::storage::set_default_storage_mode(oifs::StorageMode::FileIo);
}
```

### Read-Only Auto-Selection

When opening an image read-only (`open_read_only*` APIs), the backing is **always** memory-mapped with `PROT_READ` (`MmapReadOnly`) when `StorageMode::Mmap` is selected, regardless of the file's permissions. This works on `0444` images and provides true zero-copy slicing.

```rust
// src/storage.rs:1003-1012
StorageMode::Mmap => {
    // SAFETY: caller holds shared advisory lock (F_RDLCK) on file
    let mmap = unsafe { MmapOptions::new().map(file)? };
    Ok(Self::MmapReadOnly(mmap))
}
```

## Architecture Overview

```mermaid
flowchart TD
    subgraph API["DiskManager (public API)"]
    end

    subgraph Selection["Mode Selection"]
        CLI["--no-mmap / OIFS_STORAGE_MODE"]
        API2["DiskManager::open_with_storage_mode()"]
        ReadOnly["read-only auto-selects MmapReadOnly"]
    end

    subgraph Backends["Storage Backends"]
        Mmap["Mmap (StorageMode::Mmap)"]
        FileIo["FileIo (StorageMode::FileIo)"]
    end

    subgraph MmapVariants["Mmap Variants"]
        MmapMut["MmapMut (RW, MAP_SHARED)"]
        MmapRO["MmapReadOnly (RO, PROT_READ)"]
    end

    subgraph FileIoComponents["FileIo Components"]
        FileBacking["FileBacking (pread/pwrite)"]
        MetaCache["MetadataBlockCache (16-shard, 4 MiB)"]
        DataCache["DataPageCache (64-shard, configurable)"]
        Mirrors["Write-through Bitmap & Journal Mirrors"]
    end

    API --> Selection
    Selection --> Backends
    Mmap --> MmapVariants
    FileIo --> FileIoComponents
    FileIoComponents --> MetaCache
    FileIoComponents --> DataCache
    FileIoComponents --> Mirrors

    style Mmap fill:#e8f5e9,stroke:#2e7d32
    style FileIo fill:#e3f2fd,stroke:#1565c0
    style MmapVariants fill:#f3e5f5,stroke:#7b1fa2
    style FileIoComponents fill:#fff3e0,stroke:#ef6c00
```

## Mmap Backend (Default)

### Variants

| Variant | Protection | Use Case | Zero-Copy Slice |
|---------|------------|----------|-----------------|
| `MmapMut` | `PROT_READ | PROT_WRITE`, `MAP_SHARED` | Read-write mounts | `&mut [u8]` |
| `MmapReadOnly` | `PROT_READ` | Read-only mounts (`0444` files) | `&[u8]` |

### Characteristics

- **Throughput**: 40–58 GB/s on resident pages (memcpy from page cache)
- **Write path**: Direct `&mut [u8]` into mapping; pages dirtied in OS page cache
- **Durability**: Controlled by `DurabilityMode` (Lazy / RangeAsync / Strict / LegacyWholeMmapAsync)
- **Failure mode**: `SIGBUS` on underlying storage I/O error or truncation
- **Unsafe**: Requires `unsafe` for `mmap`/`munmap` and relies on advisory locking

### Flush Semantics

| DurabilityMode | Behavior |
|----------------|----------|
| `Lazy` (default) | No per-mutation `msync`; survives process crash; explicit `flush()` or OS writeback for power-loss durability |
| `RangeAsync` | Coalesced `msync(MS_ASYNC)` on mutated byte ranges (bridges 1 MiB gaps) |
| `Strict` | `msync(MS_SYNC)` on each mutation; guarantees physical storage reach |
| `LegacyWholeMmapAsync` | `msync(MS_ASYNC)` on entire mapping per mutation |

## FileIo Backend (Zero-mmap)

### Core Design

Pure positional `pread(2)` / `pwrite(2)` I/O **without ever calling `mmap()`**. Eliminates `SIGBUS`, `unsafe` memory-mapping hazards, and virtual-memory address-space pressure while keeping all I/O in Safe Rust.

### Write-Through Mirrors

| Mirror | Loading Strategy | Capacity | Writeback |
|--------|-----------------|----------|-----------|
| **Inode bitmap** | Eager (< 64 KiB) or lazy 4 KiB paged (`LazyBitmapMirror`) | Full bitmap size | `pwrite` on `BitmapSliceMut::flush_writeback()` |
| **Data bitmap** | Same as inode bitmap | Full bitmap size | `pwrite` on `BitmapSliceMut::flush_writeback()` |
| **WAL journal** | Eager read at mount (132 KiB = 33 blocks) | Fixed 132 KiB | Fine-grained (`FrameOnly`, `Append`, `HeaderAndTombstone`, etc.) |

**Lazy threshold** controlled by `OIFS_FILE_IO_LAZY_BITMAP_KB` (default 64 KiB = 2 GiB data area). Read-only mounts **always** use lazy paged mode.

### MetadataBlockCache (16-shard, 4 MiB)

- **Sharding**: 16 `RwLock` shards, Fibonacci hash `block_id >> 60`
- **Capacity**: 64 blocks/shard × 4 KiB = 4 MiB total
- **Policy**: Second-Chance (Clock) with lock-free `referenced` bit (atomic `swap`)
- **Entries**: `Arc<[u8; 4096]>` — `get()` releases shard lock before returning
- **Hot path**: `read_u64_le(block_id, off)` reads pointer slots under shared lock without `Arc` clone

### DataPageCache (64-shard, configurable)

- **Sharding**: 64 `RwLock` shards, Fibonacci hash `block_id >> 58`
- **Capacity**: `OIFS_FILE_IO_CACHE_MB` (default 32 MiB, max 4 GiB)
- **Eviction**: Second-Chance Clock, identical to `MetadataBlockCache`
- **Bypass threshold**: `MAX_CACHED_EXTENT = 64 KiB` — larger streaming reads bypass cache with single `pread`
- **COW isolation**: `Arc::make_mut` on `update_if_present` isolates pinned readers
- **Coalesced refill**: Contiguous missed blocks refilled via `preadv` (Linux) or sequential `pread`

### Cache Coherence Protocol

```mermaid
sequenceDiagram
    participant App as Application
    participant DM as DiskManager
    participant IB as ImageBacking::File
    participant MC as MetadataBlockCache
    participant DC as DataPageCache
    participant BM as Bitmap Mirrors
    participant JM as Journal Mirror

    App->>DM: write_at(offset, data)
    DM->>IB: write_all_at(offset, data)
    IB->>IB: pwrite to file
    IB->>BM: sync_overlap(offset, data)  // bitmap mirrors
    IB->>JM: sync_overlap(offset, data)  // journal mirror (if in range)
    IB->>MC: sync_write_range(offset, data)
    IB->>DC: sync_write_range(offset, data)
    Note over MC,DC: spans ≤ 64 blocks: per-block update<br/>spans > 64 blocks: bulk invalidate
```

### Journal Writeback Modes

| Mode | Flush Scope | Use Case |
|------|-------------|----------|
| `FrameOnly` | Ring frame + optional wrap pad only (no header) | Barrier #1 of group commit |
| `Append` | Frame (+ wrap pad) then 64-byte header | Non-Strict / deferred commit |
| `HeaderAndTombstone` | Ring offset 0 tombstone + header | Checkpoint / wrap reset |
| `HeaderOnly` / `HeaderCommit` | 64-byte header only | Cleanup / Strict header commit |
| `Full` | Entire 132 KiB region | Initial formatting |

**Coalescing rule**: When `frame_start == 0` (clean mount, checkpointed ring, or wrap-around), `Append` coalesces header + frame into **one** `pwrite` (`journal_append_can_coalesce_header_and_frame`). On `pwrite` failure, mirror bytes are **rolled back** from disk.

### Flush Semantics

`flush_range` **always uses full `sync_data()`** (never `sync_file_range`) because:
- `sync_file_range(2)` does not issue storage `FLUSH`/`FUA` barriers
- `sync_file_range(2)` does not commit host-filesystem sparse extent metadata

```rust
// src/storage.rs:3950
const fn select_file_io_range_sync(...) -> FileIoRangeSyncStrategy {
    if read_only || len == 0 { Noop } else { FullSyncData }
}
```

### Read Path

```mermaid
flowchart TD
    Read["read_data_cached(offset, dst)"]
    Small{"dst.len ≤ 64 KiB<br/>cache enabled?"}
    Miss["Any block missing<br/>in DataPageCache?"]
    Single["Single block miss"]
    Multi["Contiguous multi-block miss"]
    PreadV["preadv / pread blocks<br/>populate DataPageCache"]
    Copy["Copy from cached Arc pages"]
    Bypass["Single pread<br/>(streaming bypass)"]

    Read --> Small
    Small -- No --> Bypass
    Small -- Yes --> Miss
    Miss -- No --> Copy
    Miss -- Single --> PreadV
    Miss -- Multi --> PreadV
    PreadV --> Copy
```

## Shared Backend-Agnostic Caches

| Cache | Shards | Policy | Capacity | Key |
|-------|--------|--------|----------|-----|
| `ChunkReadCache` | 16 | LRU (VecDeque, 4/shard) | Unbounded entries | `(inode_id, chunk_idx, raw_entry, valid_len)` |
| `DecodedBlobCache` | 16 | LRU + global byte cap | 2/shard, 16 MiB/entry, 32 MiB total | `(inode_id, size, compressed_size, first_block, nonce)` |
| `ShardedDirCache` | 32 | Lazy build after 8 cold scans | Unbounded per-dir | `dir_inode_id` |
| `BoundedInodeCache` | 32 | Second-Chance Clock | 2048 total (single-entry eviction) | `inode_id` |

### ChunkReadCache
- For seekable 64 KiB chunked compression (`CompressionMode::Seekable`)
- Lock-free `entry_count` fast-path bypass: single atomic load on invalidation
- Sharded by `(inode_id, chunk_idx)` Fibonacci hash

### DecodedBlobCache
- For non-seekable compressed/encrypted files (`read_at` full-file decode)
- Per-shard `MAX_ENTRIES = 2`, `MAX_ENTRY_BYTES = 16 MiB`, `MAX_TOTAL_BYTES = 32 MiB`
- Global cap enforced by evicting from peer shards without holding two locks
- Key includes encryption nonce and compressed size for invalidation safety

### ShardedDirCache
- `DirIndex` starts empty, caches positive lookups
- After 8 cold scans (`DIR_INDEX_BUILD_AFTER_SCANS`) or first negative lookup, builds **complete** index (hits + misses O(1))
- `stored` map: on-disk name (ciphertext if encrypted) → `(inode_id, block, hash)`
- `plain` map: plaintext name → `(inode_id, hash)` (encrypted FS only)

### BoundedInodeCache
- 32 `RwLock` shards, Fibonacci hash `inode_id & 31`
- Per-shard `VecDeque` order + `FxHashMap` with `AtomicBool referenced` (Clock algorithm)
- **Replaced old wipe-on-capacity policy** with single-entry eviction (tests: `test_cache_evicts_single_oldest_entry_not_all`)
- `uses_direct_mmap_inode()` bypasses cache for format v2+ on Mmap (zero-copy from mapping)

## Trade-off Summary

| Dimension | Mmap (Default) | FileIo |
|-----------|----------------|--------|
| **Throughput (resident)** | 40–58 GB/s (zero-copy) | ~memcpy from page cache + cache overhead |
| **Write latency** | Lowest (direct to page cache) | `pwrite` syscall per mutation |
| **RSS pressure** | Full image mapped (virtual) | Only cached blocks + bitmap mirrors |
| **SIGBUS risk** | Yes (storage error, truncation) | None |
| **Unsafe surface** | `mmap`/`munmap` | None (pure Safe Rust) |
| **Read-only 0444 support** | Yes (`PROT_READ`) | Yes (`O_RDONLY`) |
| **Durability control** | `msync` range/whole/async | `sync_data()` only (strict) |
| **Cache control** | OS page cache only | User-space 4 MiB meta + 32 MiB data (tunable) |
| **Journal replay** | In-place on mapping | Write-through mirrors + pwrite |

## Runtime Switching

Storage mode is **fixed at mount time** and cannot be changed on an open `DiskManager`. To switch:
1. `drop(DiskManager)` (flushes on RW)
2. Reopen with `DiskManager::open_with_storage_mode(path, 0, new_mode)`

The process-wide default (`OIFS_STORAGE_MODE` / `--no-mmap` / `set_default_storage_mode()`) only affects constructors that don't specify an explicit mode.

## Configuration Reference

| Environment Variable | Affects | Default | Range |
|---------------------|---------|---------|-------|
| `OIFS_STORAGE_MODE` | Default backend | `mmap` | `mmap`, `pread`, `file`, `file_io`, `no-mmap` |
| `OIFS_FILE_IO_CACHE_MB` | DataPageCache capacity | 32 MiB | 0–4096 MiB (0 = disabled) |
| `OIFS_FILE_IO_LAZY_BITMAP_KB` | Bitmap eager-load threshold | 64 KiB | 0 = always lazy |
| `OIFS_IO_BACKEND` | Mmap async engine | `epoll` | `epoll`, `io_uring`, `uring` |

## Extension Points

| Hook | Location | Purpose |
|------|----------|---------|
| `IoBackend::IoUring` | `src/io_engine.rs` | Linux `io_uring` for `FileIo` data reads |
| `DurabilityMode::RangeAsync` | `src/disk.rs` | Coalesced async `msync` batching |
| `DataPageCache::set_capacity_bytes` | `ImageBacking` API | Dynamic cache resize at runtime |
| `BitmapSliceMut::set_dirty_bits` | `src/storage.rs` | Narrow bitmap writeback to changed bits |
| `JournalRegionMut::mark_append_frame_only` | `src/storage.rs` | Fine-grained WAL commit protocol |

## Related Pages

- [Async I/O and Engines](async_io_and_engines.md) — io_uring integration, `IoEngine`, `Pread` backend
- [Block Allocation](block_allocation.md) — bitmap mirrors, allocation hints
- [Disk Manager and Persistence](disk_manager_and_persistence.md) — `DiskManager` lifecycle, flush/fsync, journal replay
- [Architecture Overview](overview.md) — top-level component map
