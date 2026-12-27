---
type: "Reference"
title: "Storage Engines"
description: "OIFS dual storage backends—Mmap (zero-copy MAP_SHARED/PROT_READ) and FileIo (pread/pwrite + 64-shard DataPageCache)—operating over the exact same on-disk format. Covers mode selection, trade-offs, cache interactions, and coherence protocols."
tags: ["storage", "mmap", "fileio", "backend", "architecture"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-26T14:30:39.595Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Dual Storage Engine: Mmap and FileIo

OIFS provides **three distinct storage backends** that operate over the **exact same on-disk format**. The choice of backend is made at mount time and affects performance characteristics, failure modes, and operational constraints—but not the on-disk layout.

## Storage Mode Selection

### CLI and Environment

| Method | Flag / Variable | Values | Default |
|--------|-----------------|--------|---------|
| CLI (global) | `--no-mmap` | boolean | `false` |
| Environment | `OIFS_STORAGE_MODE` | `mmap`, `pread`, `file`, `file_io`, `no-mmap` | `mmap` |
| API | `DiskManager::open_with_storage_mode()` | `StorageMode::Mmap` / `StorageMode::FileIo` | — |

The `--no-mmap` flag sets a process-wide default to `StorageMode::FileIo`:

```rust
// src/bin/oifs.rs:197
#[arg(long = "no-mmap", global = true)]
no_mmap: bool,

// src/bin/oifs.rs:1081
if cli.no_mmap {
    oifs::storage::set_default_storage_mode(oifs::StorageMode::FileIo);
}
```

`StorageMode::parse()` accepts `mmap` for `Mmap`, and `pread`/`pwrite`/`file`/`file_io`/`no-mmap`/`nommap` for `FileIo` (src/storage.rs:155-169).

### Read-Only Auto-Selection

When opening an image read-only (`open_read_only*` APIs) with `StorageMode::Mmap`, the backing is **always** memory-mapped with `PROT_READ` (`MmapReadOnly`), regardless of the file's permissions. This works on `0444` images and provides true zero-copy slicing without requiring write access to the image file.

```rust
// src/storage.rs:2378-2386
StorageMode::Mmap => {
    // SAFETY: caller holds shared advisory lock (`F_RDLCK`) on `file` and validates geometry.
    let mmap = unsafe { MmapOptions::new().map(file)? };
    Ok(Self::MmapReadOnly(TrackedReadOnlyMmap::new(mmap)))
}
```

Under `StorageMode::FileIo`, read-only mounts open a `FileBacking` backed by `pread(2)` only (src/storage.rs:2388-2396).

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
        MmapMut["Mmap (RW, MAP_SHARED)"]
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
```

## Mmap Backend (Default)

### Variants

| Variant | Mapping | Protection | Use Case |
|---------|---------|------------|----------|
| `Mmap` | `MmapMut` | `MAP_SHARED`, RW | Default read-write mounts |
| `MmapReadOnly` | `Mmap` | `PROT_READ` | Read-only mounts, works on `0444` files |

### Characteristics

- **Zero-copy**: Direct memory access to file contents; 40–58 GB/s on resident pages (src/storage.rs:10-11)
- **Kernel page cache**: Relies entirely on OS page cache; no user-space block cache
- **Ranged flush**: `msync(MS_ASYNC)` on dirty ranges via `flush_range()`; `sync_data()` does full `msync(MS_SYNC)`
- **SIGBUS risk**: Truncation or I/O errors on the underlying file can deliver `SIGBUS` to the process
- **Unsafe**: Requires `unsafe` blocks for mapping (`MmapOptions::map_mut` / `map`)
- **File permissions**: RW mount requires writable file; RO mount works on read-only files via `PROT_READ`

### Coherence

The Mmap backend has no user-space caches. All coherence is delegated to the kernel page cache. Concurrent readers see updates immediately after `msync` or when the kernel propagates dirty pages.

## FileIo Backend

### Core Design

Pure positional I/O using `pread(2)` / `pwrite(2)` — **never calls `mmap()`**. Eliminates `SIGBUS` crashes and `unsafe` memory-mapping hazards while keeping all I/O strictly in Safe Rust.

### Write-Through Mirrors

FileIo maintains in-memory mirrors that are updated on every `pwrite`:

| Mirror | Size | Load Policy |
|--------|------|-------------|
| Inode bitmap | `inode_bitmap_blocks × 4 KiB` | Eager if RW + size ≤ 64 KiB threshold; otherwise lazy 4 KiB paging |
| Data bitmap | `data_bitmap_blocks × 4 KiB` | Same as inode bitmap |
| WAL journal | 132 KiB (33 blocks) | Eager on RW; **not retained** on read-only mounts (verified clean at mount) |

The lazy bitmap threshold is controlled by `OIFS_FILE_IO_LAZY_BITMAP_KB` (default 64 KiB). Read-only mounts **always** use lazy paging (src/storage.rs:147-157, 1451-1485).

```rust
// src/storage.rs:147-157
pub(crate) const DEFAULT_LAZY_BITMAP_THRESHOLD_BYTES: usize = 64 * 1024;

#[inline]
pub(crate) const fn should_preload_bitmap_eagerly(
    read_only: bool,
    bitmap_len: usize,
    threshold_bytes: usize,
) -> bool {
    !read_only && bitmap_len <= threshold_bytes
}
```

`LazyBitmapMirror` serves point queries (`is_bit_set`) and scans (`for_each_page`) via 4 KiB blocks fetched through `MetadataBlockCache` until a contiguous borrow or mutation forces full load (src/storage.rs:1344-1416).

### Metadata Block Cache

- **16 shards**, 64 blocks/shard = **4 MiB total cap** (src/storage.rs:1268-1269)
- **Second-Chance (Clock) eviction** with per-entry `referenced` bit (atomic)
- **Fibonacci hash** sharding: `((block_id * 0x9E37_79B9_7F4A_7C15) >> shift) & (SHARDS - 1)`
- Entries: `Arc<[u8; 4096]>` — `get()` releases shard read lock before returning; nested `with_block` calls are deadlock-free even on same shard
- **COW isolation**: `Arc::make_mut` on `update_if_present` mutates in-place when uniquely owned, or clones into a new page if a reader holds a pinned `Arc` (src/storage.rs:1143-1149)

### Data Page Cache

- **64 shards**, configurable capacity via `OIFS_FILE_IO_CACHE_MB` (default **32 MiB**, max **4 GiB**) (src/storage.rs:1277-1295)
- **Second-Chance (Clock) eviction** with `INITIAL_REF = true` (new entries start referenced)
- Same Fibonacci hash sharding and `Arc<[u8; 4096]>` entry representation
- **64 KiB extent limit**: Reads/writes larger than 64 KiB bypass the cache to preserve sequential throughput and prevent scan pollution (src/storage.rs:1280-1281)

### Journal Mirror Coherence

On RW mounts, the 132 KiB journal ring buffer is kept in memory (`journal_buf`). `sync_mirrors_on_write` updates the overlapping region of `journal_buf` on every `pwrite` that touches the journal area (src/storage.rs:1697-1720). Journal writeback modes (`JournalWriteback`) control which portions are flushed to disk (src/storage.rs:1980-2100).

### Cache Coherence Protocol

`FileBacking::sync_mirrors_on_write(offset, src)` is called on every `pwrite` and synchronizes:

1. **Bitmap mirrors** — `LazyBitmapMirror::sync_overlap` copies overlapping bytes into resident buffers
2. **Journal mirror** — if RW and journal exists, overlapping bytes copied into `journal_buf`
3. **MetadataBlockCache** — `sync_write_range` updates or invalidates covered 4 KiB blocks (≤64 blocks updated in-place; larger ranges invalidated)
4. **DataPageCache** — same sync/invalidate logic for data blocks

This guarantees that subsequent `pread` or cached reads see the latest written data (src/storage.rs:1697-1720, 1151-1185).

## Shared Backend-Agnostic Caches

These caches live in `DiskManager` and are used by **both** Mmap and FileIo backends (src/disk/caches.rs):

| Cache | Shards | Policy | Capacity | Key |
|-------|--------|--------|----------|-----|
| `ChunkReadCache` | 16 | LRU (max 4/shard) | Unbounded entries, ~64 KiB each | `(inode_id, chunk_idx, raw_entry, valid_len)` |
| `DecodedBlobCache` | 16 | LRU + global byte cap | 32 MiB total, 16 MiB/entry max, 2 entries/shard | `(inode_id, blob_idx)` |
| `ShardedDirCache` | 32 | Lazy build after 8 cold scans | Unbounded entries | `dir_inode_id` |
| `BoundedInodeCache` | 32 | Second-Chance Clock | 2048 entries total, single-entry eviction | `inode_id` |

### ChunkReadCache

Caches decompressed 64 KiB chunk payloads for seekable (chunked) files. Lock-free `entry_count` fast-path bypass for non-chunked workloads (single atomic load on invalidation) (src/disk/caches.rs:1-120).

### DecodedBlobCache

Caches fully decoded (decompressed + decrypted) non-seekable file payloads. Per-shard LRU (2 entries) with global 32 MiB byte cap enforced by stealing from peer shards (src/disk/caches.rs:121-340).

### ShardedDirCache

Directory name index cache. Starts empty; caches positive lookups. After 8 cold scans (`DIR_INDEX_BUILD_AFTER_SCANS`) or a negative lookup (which already costs a full scan), the whole directory is indexed and `complete` is set — after which both hits and misses are O(1) (src/disk/caches.rs:341-460).

### BoundedInodeCache

Inode record cache with **single-entry eviction** (not full-cache wipe). Second-Chance Clock per shard; capacity 2048 total. Re-insertion of an existing key refreshes its position without queuing a duplicate eviction slot (src/disk/caches.rs:460-800).

## Trade-Off Summary

| Dimension | Mmap (Default) | FileIo |
|-----------|----------------|--------|
| **Read latency (hot)** | ~40–58 GB/s (zero-copy) | Extra copy + cache lookup |
| **Write latency** | Dirty page + `msync` | `pwrite` + mirror sync + cache sync |
| **Memory safety** | `unsafe` mapping; `SIGBUS` on truncation/I/O error | 100% Safe Rust; no `SIGBUS` |
| **Read-only mounts** | `PROT_READ` mmap works on `0444` files | `pread` on read-only `File` |
| **User-space cache** | None (kernel page cache only) | 4 MiB metadata + configurable data cache |
| **Mount-time RSS** | Full file mapped (lazy fault-in) | 0 bytes (bitmaps lazy); mirrors only on RW |
| **Crash durability** | `msync(MS_SYNC)` on `sync_data()` | `pwrite` + `fsync` on `sync_data()`; mirrors in RAM |
| **Concurrency** | Kernel page cache coherence | Sharded cache locks; COW isolation for readers |

## Configuration Knobs

| Environment Variable | Purpose | Default |
|---------------------|---------|---------|
| `OIFS_STORAGE_MODE` | Select backend (`mmap` / `pread` / `file` / `file_io` / `no-mmap`) | `mmap` |
| `OIFS_FILE_IO_CACHE_MB` | FileIo data page cache budget in MiB (0 = disabled, max 4096) | 32 |
| `OIFS_FILE_IO_LAZY_BITMAP_KB` | Bitmap size threshold (KiB) above which RW mounts use lazy paging | 64 |

## Extension Points

- **Custom `StorageMode`**: Not extensible; enum is closed (`Mmap` | `FileIo`)
- **Cache sizing**: `DataPageCache::set_capacity_bytes()` allows runtime resize (src/storage.rs:1315-1340)
- **Cache metrics**: All caches expose `metrics_snapshot()` / `reset_metrics()` via `CacheShardCounters`
- **Crash simulation**: `crash_sim::start_file_io_trace()` intercepts FileIo writes/syncs for testing (src/storage.rs:170-230)
