---
type: "Reference"
title: "Storage Engines"
description: "OIFS dual storage backends—Mmap (zero-copy MAP_SHARED/PROT_READ) and FileIo (pread/pwrite + 64-shard DataPageCache)—operating over the exact same on-disk format. Covers mode selection, trade-offs, cache interactions, and coherence protocols."
tags: ["storage", "mmap", "fileio", "backend", "architecture"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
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

## The StorageEngine Trait (Implicit via `ImageBacking`)

OIFS does not use a formal Rust trait for the storage backend; instead, the **`ImageBacking` enum** in `src/storage.rs` encapsulates the three concrete variants and exposes a uniform method surface (`read_exact_at`, `write_all_at`, `with_block`, `flush`, etc.). All higher layers (`DiskManager`, `Session`, journaling) interact only with `ImageBacking`.

| Variant | StorageMode | Mutability | Underlying Mechanism |
|---------|-------------|------------|----------------------|
| `Mmap(MmapMut)` | `StorageMode::Mmap` | Read-write | `memmap2::MmapMut` — `MAP_SHARED` |
| `MmapReadOnly(Mmap)` | `StorageMode::Mmap` | Read-only | `memmap2::Mmap` — `PROT_READ` |
| `File(Box<FileBacking>)` | `StorageMode::FileIo` | Read-write or read-only | `pread(2)` / `pwrite(2)` + caches |

All three variants implement the same public API; the `match self` dispatch in each method selects the appropriate code path.

## Mmap Backend (Default)

### Characteristics

| Aspect | Behavior |
|--------|----------|
| **Zero-copy** | Direct `&[u8]` / `&mut [u8]` slices into the mapping — no userspace copy for reads or writes |
| **Throughput** | 40–58 GB/s on resident pages (page-cache speed) |
| **Memory pressure** | Maps the entire image into virtual address space; relies on OS page cache |
| **SIGBUS hazard** | If the underlying file is truncated externally or I/O error occurs on a page, accessing that page delivers `SIGBUS` |
| **Unsafe boundary** | `MmapMut::map_mut` / `Mmap::map` require `unsafe`; caller must hold correct advisory lock |
| **Durability** | `msync(MS_SYNC)` / `Mmap::flush_range` for ranged durability; full `sync_data()` on `flush()` |

### Read-Write Path (`MmapMut`)

```rust
// src/storage.rs:1830-1840
Self::Mmap(m) => {
    m[start..end].copy_from_slice(src);
    Ok(())
}
```

Writes are simple memory copies. Durability requires explicit `flush()` or `flush_range()`.

### Read-Only Path (`MmapReadOnly`)

```rust
// src/storage.rs:1003-1012
StorageMode::Mmap => {
    // SAFETY: caller holds shared advisory lock (F_RDLCK) on file
    let mmap = unsafe { MmapOptions::new().map(file)? };
    Ok(Self::MmapReadOnly(mmap))
}
```

Maps with `PROT_READ`. Works on files with mode `0444` (no write permission). Zero-copy slicing preserved. All mutation methods (`write_all_at`, `zero_block`, `with_block_mut`, `journal_region_mut`) return `ErrorKind::PermissionDenied`.

## FileIo Backend (mmap-free, 100% Safe Rust)

### Design Goals

- **Eliminate SIGBUS**: No memory mapping → no page-fault signals from truncated files or I/O errors.
- **Pure Safe Rust**: Zero `unsafe` blocks in the `FileIo` code paths.
- **Predictable memory**: Bounded user-space caches with explicit capacity limits.
- **Coherence**: Write-through mirrors for bitmaps and journal; caches updated on every `pwrite`.

### Core Components

```mermaid
flowchart TD
    subgraph FileBacking["FileBacking (FileIo Engine)"]
        File["File handle (pread/pwrite)"]
        InodeBM["Inode Bitmap Mirror (LazyBitmapMirror)"]
        DataBM["Data Bitmap Mirror (LazyBitmapMirror)"]
        JournalBuf["Journal Buffer (132 KiB max)"]
        MetaCache["MetadataBlockCache (16-shard, 4 MiB)"]
        DataCache["DataPageCache (64-shard, configurable)"]
    end

    subgraph WritePath["Write Path (pwrite + sync_mirrors_on_write)"]
        Pwrite["pwrite(2) / pwritev(2)"]
        SyncMirrors["sync_mirrors_on_write()"]
        UpdateMetaCache["block_cache.update_if_present()"]
        UpdateDataCache["data_cache.update_if_present()"]
        InvalDataCache["data_cache.invalidate()"]
    end

    File --> Pwrite
    Pwrite --> SyncMirrors
    SyncMirrors --> InodeBM
    SyncMirrors --> DataBM
    SyncMirrors --> JournalBuf
    SyncMirrors --> UpdateMetaCache
    SyncMirrors --> UpdateDataCache
    SyncMirrors --> InvalDataCache

    style FileBacking fill:#fff3e0,stroke:#ef6c00
    style WritePath fill:#e3f2fd,stroke:#1565c0
```

### Configuration

| Environment Variable | Purpose | Default | Range |
|----------------------|---------|---------|-------|
| `OIFS_FILE_IO_CACHE_MB` | DataPageCache capacity in MiB | 32 | 0–4096 (4 GiB) |
| `OIFS_FILE_IO_LAZY_BITMAP_KB` | Bitmap eager-load threshold in KiB | 64 | any non-negative |

### Bitmap Mirrors — LazyBitmapMirror

Both inode and data bitmaps are represented by `LazyBitmapMirror`, which supports two modes:

| Mode | Condition | Behavior |
|------|-----------|----------|
| **Eager** | Read-write mount AND bitmap size ≤ threshold (default 64 KiB) | Full bitmap loaded into `Vec<u8>` at mount time |
| **Lazy (on-demand 4 KiB pages)** | Read-only mount OR bitmap size > threshold | `OnceLock<Vec<u8>>` starts empty; `get_or_load()` / `get_mut_or_load()` read 4 KiB blocks from disk via `MetadataBlockCache` on first access |

Point queries (`is_bit_set`) and scans (`for_each_page`) work in **both modes** without materializing the full bitmap. The lazy path serves reads via `MetadataBlockCache` (populating on miss) and only allocates the full `Vec<u8>` when a mutation or contiguous slice request occurs.

```rust
// src/storage.rs:830-860
fn is_bit_set(
    &self,
    file: &File,
    block_cache: &MetadataBlockCache,
    bit_idx: usize,
) -> io::Result<bool> {
    let byte_idx = bit_idx / 8;
    if byte_idx >= self.len { return Ok(false); }
    let mask = 1u8 << (bit_idx % 8);
    if let Some(buf) = self.buf.get() {
        return Ok((buf[byte_idx] & mask) != 0);
    }
    // Lazy path: fetch the 4 KiB page containing this bit
    let page_idx = byte_idx / BLOCK_SIZE;
    let in_page = byte_idx % BLOCK_SIZE;
    let blk_id = self.start_block + page_idx as u64;
    if let Some(arc_blk) = block_cache.get(blk_id) {
        return Ok((arc_blk[in_page] & mask) != 0);
    }
    let mut page = [0u8; BLOCK_SIZE];
    file_read_exact_at(file, self.offset + (page_idx * BLOCK_SIZE) as u64, &mut page)?;
    let byte_val = page[in_page];
    block_cache.insert(blk_id, Arc::new(page));
    Ok((byte_val & mask) != 0)
}
```

### Journal Mirror

- **Read-write mounts**: 132 KiB (`JOURNAL_RESERVED_BLOCKS * block_size`) buffer loaded eagerly at `configure_regions()`.
- **Read-only mounts**: No mirror retained; journal cleanliness verified by reading the header block only.
- Write path uses `JournalRegionMut` with fine-grained `JournalWriteback` enum (HeaderOnly, FrameOnly, Append, etc.) to issue minimal `pwrite` syscalls.

### MetadataBlockCache — 16-shard, 4 MiB

```rust
// src/storage.rs:507-530
type MetadataBlockCache = ShardedBlockCache<16, false>;

impl MetadataBlockCache {
    const MAX_PER_SHARD: usize = 64; // 16 * 64 * 4 KiB = 4 MiB total cap
    fn new() -> Self { Self::with_max_per_shard(Self::MAX_PER_SHARD) }
}
```

- **Sharding**: 16 shards, Fibonacci hash on `block_id`.
- **Capacity**: 64 blocks/shard × 16 shards × 4 KiB = **4 MiB** fixed.
- **Entries**: `Arc<[u8; 4096]>` — enables lock-free nested `with_block` calls because shard read locks are released before returning the `Arc`.
- **Eviction**: Second-Chance Clock (referenced bit per entry).
- **Use cases**: Indirect pointer blocks, directory blocks, inode table blocks, bitmap pages (when lazy).
- **Coherence**: `sync_write_range()` updates cached blocks overlapping a `pwrite`; `invalidate()` / `invalidate_block_range()` on `zero_block`, `truncate`, external FD writes.

### DataPageCache — 64-shard, Configurable (default 32 MiB)

```rust
// src/storage.rs:560-590
type DataPageCache = ShardedBlockCache<64, true>;

impl DataPageCache {
    const MAX_CACHED_EXTENT: usize = MAX_CACHED_EXTENT; // 64 KiB
    fn default_capacity_bytes() -> usize { /* env or 32 MiB */ }
    fn blocks_per_shard_for_bytes(bytes: usize) -> usize { /* bytes / (64 * 4096) */ }
}
```

- **Sharding**: 64 shards, same Fibonacci hash.
- **Capacity**: Configurable via `OIFS_FILE_IO_CACHE_MB` (default 32 MiB, max 4 GiB). `0` disables caching.
- **Initial referenced bit**: `true` (`INITIAL_REF = true`) — newly inserted pages get a second chance immediately.
- **Scan resistance**: Reads larger than **64 KiB** (`MAX_CACHED_EXTENT`) bypass the cache entirely with a single contiguous `pread`, preserving sequential throughput and preventing scan pollution.
- **Coalesced reads**: Contiguous missed full blocks in a request are batched into one `preadv` (Linux) or loop of `pread` (Windows) syscall.
- **Coherence**: `sync_write_range()` updates overlapping cached pages; `invalidate()` / `invalidate_block_range()` on `zero_block`, `copy_block`, `truncate`, external FD writes.

### Write Path — `pwrite` + `sync_mirrors_on_write()`

```rust
// src/storage.rs:2150-2170
Self::File(f) => {
    file_write_all_at(&f.file, offset, src)?;
    f.sync_mirrors_on_write(offset, src);
    Ok(())
}
```

```rust
// src/storage.rs:1150-1180
fn sync_mirrors_on_write(&mut self, offset: u64, src: &[u8]) {
    let write_end = offset.saturating_add(src.len() as u64);

    if self.data_off == 0 || offset < self.data_off {
        self.inode_bitmap.sync_overlap(offset, src);
        self.data_bitmap.sync_overlap(offset, src);
        if !self.journal_buf.is_empty() {
            // journal mirror overlap
        }
    }
    if !src.is_empty() {
        self.block_cache.sync_write_range(offset, src);
        self.data_cache.sync_write_range(offset, src);
    }
}
```

Every `pwrite` is immediately followed by:
1. **Bitmap mirrors** updated for any overlapping byte range.
2. **Journal mirror** updated if the write touches the journal region.
3. **MetadataBlockCache** entries overlapping the range updated in-place (via `Arc::make_mut` COW if pinned).
4. **DataPageCache** entries overlapping the range updated in-place.

This keeps all in-memory mirrors and caches **coherent with durable storage** after each write.

### Flush Semantics

| Method | Mmap | FileIo |
|--------|------|--------|
| `flush()` | `msync(MS_SYNC)` full mapping | `sync_data()` on file descriptor |
| `flush_range()` | `msync` on byte range | **Always** `sync_data()` full file (Linux `sync_file_range` does not issue storage cache flush barriers) |
| `flush_async()` | `msync(MS_ASYNC)` | no-op |

FileIo does not support ranged durability — strict durability requires full `sync_data()`.

## Cache Interaction Summary

```mermaid
flowchart LR
    subgraph Mmap["Mmap Backend"]
        M1["OS Page Cache"]
        M2["Zero-copy slices"]
    end

    subgraph FileIo["FileIo Backend"]
        F1["MetadataBlockCache\n16-shard, 4 MiB\n(indirect ptrs, dirs, bitmap pages)"]
        F2["DataPageCache\n64-shard, 32 MiB default\n(file payload, scan-resistant)"]
        F3["Bitmap Mirrors\nLazyBitmapMirror (eager/lazy)"]
        F4["Journal Buffer\n132 KiB eager (RW only)"]
    end

    M1 --> M2
    F1 -.-> F2
    F3 -.-> F1
    F4 -.-> F1

    style Mmap fill:#e8f5e9,stroke:#2e7d32
    style FileIo fill:#fff3e0,stroke:#ef6c00
```

| Cache | Backend | Scope | Eviction | Coherence |
|-------|---------|-------|----------|-----------|
| OS Page Cache | Mmap | Entire file | LRU (kernel) | Automatic via `msync` |
| MetadataBlockCache | FileIo | 4 KiB metadata blocks | 2nd-Chance Clock | `sync_write_range` + `invalidate` |
| DataPageCache | FileIo | 4 KiB payload blocks | 2nd-Chance Clock, scan-resistant | `sync_write_range` + `invalidate` |
| Bitmap Mirrors | FileIo | Inode/Data bitmaps | N/A (explicit load) | `sync_overlap` on every `pwrite` |
| Journal Buffer | FileIo | WAL ring | N/A | `JournalRegionMut` writeback |

## Trade-off Matrix

| Dimension | Mmap (Default) | FileIo |
|-----------|----------------|--------|
| **Peak throughput (hot)** | 40–58 GB/s (page cache) | Lower (userspace copy + syscall overhead) |
| **Memory predictability** | Virtual size = image size; RSS = working set | Bounded by cache configs (4 MiB + 32 MiB default) |
| **SIGBUS safety** | Vulnerable to external truncation / I/O errors | **Immune** — no memory mapping |
| **Unsafe surface** | `mmap`/`munmap` in `MmapMut::map_mut` | **Zero** — 100% Safe Rust |
| **Read-only on 0444 files** | Works via `MmapReadOnly` (`PROT_READ`) | Works via `pread` |
| **Ranged durability** | `flush_range` (msync) | **Full `sync_data` only** |
| **Async writeback** | `flush_async` (msync async) | Not supported |
| **Best for** | Large images, read-heavy, trusted environment | Containers, untrusted images, memory-constrained, SIGBUS-averse |

## Engine Selection in `DiskManager::open`

```mermaid
flowchart TD
    Open["DiskManager::open / open_read_only / open_with_storage_mode"]
    Mode{"StorageMode"}
    Mmap["StorageMode::Mmap"]
    FileIo["StorageMode::FileIo"]
    RW{"read-write?"}
    RO["MmapReadOnly (PROT_READ)"]
    RW2["MmapMut (MAP_SHARED)"]
    FI["FileBacking::new (RW)"]
    FIRO["FileBacking::new_read_only"]

    Open --> Mode
    Mode -->|Mmap| Mmap
    Mode -->|FileIo| FileIo
    Mmap --> RW
    RW -->|yes| RW2
    RW -->|no| RO
    FileIo --> RW
    RW -->|yes| FI
    RW -->|no| FIRO
```

The effective `StorageMode` is resolved by `default_storage_mode()` which checks:
1. Process-wide override (`set_default_storage_mode`)
2. `OIFS_STORAGE_MODE` environment variable
3. Default `StorageMode::Mmap`

## Extension Points

| Extension | Location | Purpose |
|-----------|----------|---------|
| `OIFS_FILE_IO_CACHE_MB` | `DataPageCache::default_capacity_bytes()` | Tune data cache size |
| `OIFS_FILE_IO_LAZY_BITMAP_KB` | `default_lazy_bitmap_threshold_bytes()` | Control eager vs. lazy bitmap loading |
| `ImageBacking::set_data_cache_capacity_bytes()` | Runtime API | Resize data cache on live mount |
| `ImageBacking::invalidate_block_range_caches()` | External FD writes | Invalidate caches after `FICLONERANGE`, `copy_file_range`, raw `pwrite` |

## Failure Modes & Invariants

| Invariant | Enforcement |
|-----------|-------------|
| **Bitmap mirrors coherent with disk** | `sync_overlap` called on every `pwrite` touching bitmap region |
| **Journal mirror coherent with disk** | `JournalRegionMut::flush_writeback` writes exact dirty sub-ranges; rolls back mirror on `pwrite` failure |
| **MetadataBlockCache coherent** | `sync_write_range` updates overlapping entries; `invalidate` on `zero_block`, `truncate`, external writes |
| **DataPageCache coherent** | Same as metadata cache; additionally invalidated on `copy_block` dst |
| **Read-only mounts never mutate** | `storage_op_permitted(read_only, op)` gate at every mutating entry point |
| **No SIGBUS in FileIo** | No `mmap` calls; all I/O via `pread`/`pwrite` with explicit error handling |
| **Cache capacity bounds respected** | `ShardedBlockCache` evicts under shard write lock; `count` atomic tracks total for fast-path empty check |

## Related Pages

- [Async I/O and Engines](../architecture/async_io_and_engines.md) — io_uring backend integration with DataPageCache
- [Concurrency and Session](../architecture/concurrency_and_session.md) — advisory locking and session isolation
- [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) — higher-level mount, format, grow, checkpoint
