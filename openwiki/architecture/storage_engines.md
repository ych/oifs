---
type: "Reference"
title: "Storage Engines"
description: "OIFS dual storage backends—Mmap (zero-copy MAP_SHARED/PROT_READ) and FileIo (pread/pwrite + 64-shard DataPageCache)—operating over the exact same on-disk format. Covers mode selection, trade-offs, cache interactions, and coherence protocols."
tags: ["storage", "mmap", "fileio", "backend", "architecture"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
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
// src/storage.rs:2378-2386
StorageMode::Mmap => {
    // SAFETY: caller holds shared advisory lock (`F_RDLCK`) on `file` and validates geometry.
    let mmap = unsafe { MmapOptions::new().map(file)? };
    Ok(Self::MmapReadOnly(TrackedReadOnlyMmap::new(mmap)))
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

## ImageBacking: Unified Storage Abstraction

The `ImageBacking` enum unifies the three backing variants behind a single interface that the `DiskManager` uses for all storage operations:

```rust
// src/storage.rs:2248-2252
pub(crate) enum ImageBacking {
    Mmap(TrackedMmap),            // Read-write mmap (MAP_SHARED)
    MmapReadOnly(TrackedReadOnlyMmap),  // Read-only mmap (PROT_READ)
    File(Box<FileBacking>),       // Pure pread/pwrite
}
```

- **`Mmap(TrackedMmap)`**: Wraps `memmap2::MmapMut` with optional metrics for `storage_sync` timing. Used for read-write mounts under `StorageMode::Mmap`.
- **`MmapReadOnly(TrackedReadOnlyMmap)`**: Wraps `memmap2::Mmap` (`PROT_READ`). Used for **all** read-only mounts when `StorageMode::Mmap` is selected—even on `0444` files.
- **`File(Box<FileBacking>)`**: Pure `pread`/`pwrite` with write-through mirrors, a 16-shard `MetadataBlockCache` (4 MiB), and a configurable 64-shard `DataPageCache`. Used for `StorageMode::FileIo` (both read-write and read-only).

All three variants implement the same `ImageBacking` methods (`read_data_cached`, `write_all_at`, `with_block`, `journal_region_mut`, etc.), with behavior branching on the variant.

## Mmap Backend (StorageMode::Mmap)

### Read-Write: MAP_SHARED

Read-write mounts use `memmap2::MmapMut` with `MAP_SHARED`, providing:
- True zero-copy `&[u8]` / `&mut [u8]` slices into the mapped file
- Kernel-managed page cache and dirty page writeback
- `flush()` via `mmap.flush()` (or `msync(MS_SYNC)`)

### Read-Only: PROT_READ

Read-only mounts use `memmap2::Mmap` with `PROT_READ`, providing:
- True zero-copy `&[u8]` slices on **any** file permissions (including `0444`)
- No kernel writeback; clean page eviction
- `flush()` is a no-op

### Performance

On resident pages, zero-copy slicing delivers **40–58 GB/s** throughput (memcpy-bound). Cold pages incur synchronous page faults.

### Failure Modes (SIGBUS Hazards)

`MAP_SHARED` mappings are vulnerable to `SIGBUS` on:
- Underlying file truncation while mapped
- Disk I/O errors on the backing storage
- NFS stale file handles
- Hole punching (`fallocate(FALLOC_FL_PUNCH_HOLE)`) on the mapped range

The process receives `SIGBUS` on access to the affected pages. `FileIo` eliminates this entire class of hazards by never calling `mmap()`.

## FileIo Backend (StorageMode::FileIo)

`FileBacking` implements pure positional I/O (`pread`/`pwrite`) with **no memory mapping**. It maintains coherence through:

### Write-Through In-Memory Mirrors

| Mirror | Purpose | Loading |
|--------|---------|---------|
| **Inode bitmap** | Tracks allocated inodes | Eager if ≤ `lazy_bitmap_threshold_bytes` (default 64 KiB, configurable via `OIFS_FILE_IO_LAZY_BITMAP_KB`); otherwise lazy on first mutation/slice |
| **Data bitmap** | Tracks allocated data blocks | Same lazy/eager policy as inode bitmap |
| **WAL journal** | 132 KiB ring buffer for `DurabilityMode::Strict` | Eager on RW; **not loaded** on read-only mounts (verified via header-only `pread`) |

Mirrors are `LazyBitmapMirror` instances that load on demand via 4 KiB pages through `MetadataBlockCache`, keeping mount-time RSS near zero for large images.

### MetadataBlockCache (16-shard, 4 MiB cap)

- **Shards**: 16 (`MetadataBlockCache::NUM_SHARDS`)
- **Capacity**: 64 blocks/shard × 4 KiB = 256 KiB/shard = **4 MiB total**
- **Entries**: `Arc<[u8; 4096]>` (4 KiB blocks for indirect pointers, directories, inode table slots)
- **Eviction**: Second-Chance Clock per shard with ring buffer + hand index
- **Sharding**: Fibonacci hash (`block_id × 0x9E37_79B9_7F4A_7C15 >> shift`)
- **Lock-free hit path**: `get()` acquires shard `RwLock` read guard, updates clock bit atomically, releases lock before returning `Arc`—nested `with_block` calls are strictly deadlock-free even on same shard
- **Coherence**: `sync_write_range(offset, src)` updates or invalidates covered blocks; spans > 64 blocks bulk-invalidate instead of per-block updates

### DataPageCache (64-shard, configurable, default 32 MiB, max 4 GiB)

- **Shards**: 64 (`DataPageCache::NUM_SHARDS`)
- **Default capacity**: 32 MiB via `OIFS_FILE_IO_CACHE_MB` (or `DEFAULT_FILE_IO_CACHE_BYTES`)
- **Max capacity**: 4 GiB (`MAX_FILE_IO_CACHE_BYTES`)
- **Entries**: `Arc<[u8; 4096]>` with `Arc::make_mut` COW isolation for in-place updates under pinned readers
- **Eviction**: Second-Chance Clock per shard (same structure as `MetadataBlockCache`)
- **Sharding**: Fibonacci hash (same multiplier, different shift for 64 shards)
- **Scan resistance**: `MAX_CACHED_EXTENT = 64 KiB` — reads larger than 64 KiB bypass the cache with a single `pread` to preserve sequential throughput and avoid scan pollution
- **Coherence**: `sync_write_range` updates cached blocks in-place via `Arc::make_mut` (COW) for spans ≤ 64 blocks; larger spans bulk-invalidate

### Journal Writeback Modes

`JournalRegionMut` tracks fine-grained writeback modes for the WAL ring:

| Mode | Trigger | Written Range |
|------|---------|---------------|
| `Full` | `format_journal` | Entire 132 KiB journal region |
| `HeaderOnly` | Checkpoint / reset | 64-byte header `[0..64]` |
| `HeaderCommit` | Strict WAL commit (after frame+pads durable) | 64-byte header |
| `HeaderAndTombstone` | Ring wrap at offset 0 | Tombstone `[block_size..block_size+len]` + header |
| `FrameOnly` | Barrier #1 (async group-commit) | Appended frame + optional wrap-pad **only** |
| `Append` | Barrier #2 / deferred commit | Frame + wrap-pad + 64-byte header |

**Coalescing optimization**: When a frame starts at ring offset 0 (clean mount, checkpointed ring, or wrap-around), `Append` coalesces header + frame into **one contiguous `pwrite`** (`journal_append_can_coalesce_header_and_frame`).

**Rollback on failure**: Every writeback path rolls back the affected in-memory mirror bytes (`journal_buf`, bitmap mirrors) on `pwrite` failure by re-reading from disk, maintaining coherence.

### Read Path: `read_data_cached`

```rust
// src/storage.rs:2658-2735
pub(crate) fn read_data_cached(&self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
    // Mmap/MmapReadOnly: direct memcpy
    // FileIo:
    //   - cache disabled or len > 64 KiB -> single pread (streaming bypass)
    //   - else: per-block cache lookup (try_copy_into)
    //     - hit: memcpy from cached Arc<[u8; 4096]>
    //     - miss: coalesce contiguous missed full blocks into one preadv
    //       - single block: allocate page, pread, insert, copy
    //       - run > 1 block: allocate page vec, preadv contiguous, insert all, copy
}
```

- **Random reads ≤ 64 KiB**: Served from `DataPageCache`; contiguous misses merged into a single `preadv`
- **Streaming reads > 64 KiB**: Bypass cache entirely with one `pread` — preserves throughput, prevents cache pollution

### Write Path Coherence: `sync_mirrors_on_write`

```rust
// src/storage.rs:1663-1686
fn sync_mirrors_on_write(&mut self, offset: u64, src: &[u8]) {
    let write_end = offset.saturating_add(src.len() as u64);

    // 1. Bitmap mirrors (inode + data) if write is before data region
    if self.data_off == 0 || offset < self.data_off {
        self.inode_bitmap.sync_overlap(offset, src);
        self.data_bitmap.sync_overlap(offset, src);
        // 2. Journal mirror if overlapping
        if !self.journal_buf.is_empty() {
            // copy overlapping bytes into journal_buf
        }
    }

    // 3. MetadataBlockCache + DataPageCache coherence
    if !src.is_empty() {
        self.block_cache.sync_write_range(offset, src);   // ≤64 blocks: per-block update; >64: bulk invalidate
        self.data_cache.sync_write_range(offset, src);    // same strategy
    }
}
```

**Bulk invalidation threshold**: Both caches use `span ≤ 64 blocks` for per-block `update_if_present` (COW via `Arc::make_mut`); larger spans call `invalidate_block_range(first, last)` for O(shards) bulk removal.

### Cache Control API

`DiskManager` exposes:
- `set_file_io_cache_bytes(bytes)` — resize/disable `DataPageCache` (0 = disabled)
- `file_io_cache_bytes()` — configured capacity
- `file_io_cache_used_bytes()` — current resident bytes

Environment variable `OIFS_FILE_IO_CACHE_MB` sets default capacity at mount time (clamped to 4 GiB max).

### Flush Semantics

- **Mmap**: `mmap.flush()` (range flush via `msync` on some platforms)
- **FileIo**: **Always** `file.sync_data()` (full `fdatasync` equivalent) — never `sync_file_range`, because the latter does not issue storage `FLUSH`/`FUA` barriers nor commit sparse extent metadata on the host filesystem. Ranged flush (`flush_range`) is not supported on FileIo; full sync is required for crash durability.

## Shared Backend-Agnostic Caches

These caches live in `DiskManager` and are **independent of storage mode** (used by both Mmap and FileIo):

| Cache | Shards | Capacity | Purpose |
|-------|--------|----------|---------|
| `ChunkReadCache` | 16 | 4 entries/shard | Seekable 64 KiB chunk decompression (lock-free empty bypass) |
| `DecodedBlobCache` | 16 | 2 entries/shard, 16 MiB/entry, 32 MiB total | Non-seekable full-payload decode (positional `read_at`) |
| `ShardedDirCache` | 32 | Lazy build after 8 cold scans (`DIR_INDEX_BUILD_AFTER_SCANS`) | Directory name index (`stored` + `plain` maps) |
| `BoundedInodeCache` | 32 | 2048 entries (configurable), single-entry Second-Chance eviction | Inode metadata cache |

## Trade-Off Summary

| Dimension | Mmap (MAP_SHARED) | FileIo (pread/pwrite) |
|-----------|-------------------|------------------------|
| **Read latency (hot)** | ~memcpy (40–58 GB/s) | Cache hit: memcpy; miss: 1 syscall/block |
| **Read latency (cold)** | Page fault (synchronous) | `pread` syscall |
| **Write latency** | User-space memcpy; kernel writeback async | `pwrite` syscall per write (+ mirror updates) |
| **Crash durability** | `msync`/`flush` on demand | `sync_data()` on `flush()`; WAL for Strict |
| **SIGBUS risk** | Yes (truncation, I/O error, NFS, hole punch) | None (no mmap) |
| **Memory overhead** | Kernel page cache only | User-space mirrors + 2 caches (~36 MiB default) |
| **Read-only 0444 support** | Yes (PROT_READ) | Yes (pread on RO fd) |
| **Cache control** | Kernel (madvise, fadvise) | Explicit API + env vars |
| **Best for** | General purpose, hot working sets, read-heavy | NFS/unsafe storage, strict durability, bounded RSS |

## Related Pages

- [Async I/O & Read Engines](../architecture/async_io_and_engines.md) — Pluggable data-block read engines (Mmap, Pread, IoUring)
- [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md) — DiskManager API, mounting, durability modes
- [Superblock & Layout](../architecture/superblock_and_layout.md) — On-disk format, bitmap/journal regions
