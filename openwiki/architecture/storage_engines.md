---
type: "Reference"
title: "Storage Engines"
description: "OIFS dual storage backends—Mmap (zero-copy MAP_SHARED/PROT_READ) and FileIo (pread/pwrite + 64-shard DataPageCache)—operating over the exact same on-disk format. Covers mode selection, trade-offs, cache interactions, and coherence protocols."
tags: ["storage", "mmap", "fileio", "backend", "architecture"]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-62eef0b8799186dd9e2faae9
    resource: repo://src/storage.rs
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
---

# Dual Storage Engine: Mmap and FileIo

OIFS provides two distinct storage backends that operate over the **exact same on-disk format**. The choice of backend is made at mount time and affects performance characteristics, failure modes, and operational constraints—but not the on-disk layout.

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

## StorageMode Enum

The `StorageMode` enum selects the backend at mount time:

```rust
// src/storage.rs:83-123
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum StorageMode {
    /// Memory-mapped container (memmap2::MmapMut, default).
    #[default]
    Mmap = 0,
    /// Pure positional pread/pwrite I/O without calling mmap().
    FileIo = 1,
}
```

Accepted string values for `OIFS_STORAGE_MODE` or `StorageMode::parse()`:
- `mmap` → `StorageMode::Mmap`
- `pread`, `pwrite`, `file`, `file_io`, `fileio`, `no-mmap`, `nommap` → `StorageMode::FileIo`

## Mmap Backend (StorageMode::Mmap)

### Variants

| Variant | Mapping | Protection | Use Case |
|---------|---------|------------|----------|
| `Mmap` | `MmapMut` | `MAP_SHARED`, read-write | Read-write mounts (default) |
| `MmapReadOnly` | `Mmap` | `PROT_READ` | Read-only mounts, works on `0444` files |

### Characteristics

- **Zero-copy**: Direct pointer access to mapped pages; `read_data_cached` and `read_exact_at` are single `copy_from_slice` operations.
- **Throughput**: 40–58 GB/s on resident pages.
- **Coherence**: OS page cache guarantees process-crash durability (writes survive SIGKILL). Machine power-loss durability requires explicit `flush()` or `DurabilityMode::Strict`/`RangeAsync`.
- **SIGBUS risk**: Truncation or filesystem full on the backing device can raise `SIGBUS` on page fault. `FileIo` eliminates this entirely.
- **Unsafe**: Requires `unsafe` for `mmap`/`munmap` operations (memory map creation/teardown).

### Write Path

```rust
// src/storage.rs:1761-1775
Self::Mmap(m) => {
    m[start..end].copy_from_slice(src);
    Ok(())
}
```

- Writes are `memcpy` into the shared mapping.
- Dirty pages are flushed by OS writeback or explicit `msync` (governed by `DurabilityMode`).
- Bitmap mutations use `BitmapSliceMut` which is a **zero-cost wrapper** over `&mut [u8]` with `file_writeback: None`.

## FileIo Backend (StorageMode::FileIo)

### Overview

Pure positional I/O using `pread(2)` / `pwrite(2)` (via `FileExt` on Unix, `seek_read`/`seek_write` on Windows). **Never calls `mmap()`**. 100% Safe Rust (no `unsafe` blocks in the hot path).

### Core Components

```rust
// src/storage.rs:887-908
pub(crate) struct FileBacking {
    file: File,
    len: usize,
    read_only: bool,
    inode_bitmap_off: u64,
    inode_bitmap: Vec<u8>,      // Write-through mirror
    data_bitmap_off: u64,
    data_bitmap: Vec<u8>,       // Write-through mirror
    journal_off: u64,
    journal_buf: Vec<u8>,       // Write-through mirror
    data_off: u64,
    block_cache: MetadataBlockCache,  // 16-shard, 4 MiB
    data_cache: DataPageCache,        // 64-shard, configurable
}
```

### Write-Through Bitmap & Journal Mirrors

On `configure_regions()`, the inode bitmap, data bitmap, and journal region are read **once** into in-memory `Vec<u8>` mirrors. All subsequent mutations update these mirrors **and** issue a `pwrite` to disk. This guarantees:

- Bitmap reads are zero-syscall (direct slice access).
- Crash consistency: mirrors + `pwrite` on every mutation = on-disk state always matches in-memory state.
- `BitmapSliceMut` returned by `inode_bitmap_slice_mut()` / `data_bitmap_slice_mut()` holds `(file, offset)` and auto-flushes its dirty range on `Drop`.

```rust
// src/storage.rs:934-978 (sync_mirrors_on_write)
fn sync_mirrors_on_write(&mut self, offset: u64, src: &[u8]) {
    let write_end = offset.saturating_add(src.len() as u64);

    // 1. Update bitmap/journal mirrors if write overlaps their regions
    let copy_overlap = |mirror_off: u64, mirror: &mut [u8]| { ... };
    copy_overlap(self.inode_bitmap_off, &mut self.inode_bitmap);
    copy_overlap(self.data_bitmap_off, &mut self.data_bitmap);
    copy_overlap(self.journal_off, &mut self.journal_buf);

    // 2. Coherently update or invalidate cached metadata/data blocks
    if !src.is_empty() {
        let first_blk = offset / BLOCK_SIZE as u64;
        let last_blk = (write_end - 1) / BLOCK_SIZE as u64;
        let span = last_blk.saturating_sub(first_blk).saturating_add(1);
        if span <= 64 {
            for blk in first_blk..=last_blk {
                let blk_start = blk * BLOCK_SIZE as u64;
                let ov_start = offset.max(blk_start);
                let ov_end = write_end.min(blk_start + BLOCK_SIZE as u64);
                let s_off = (ov_start - offset) as usize;
                let b_off = (ov_start - blk_start) as usize;
                let n = (ov_end - ov_start) as usize;
                let slice = &src[s_off..s_off + n];
                self.block_cache.update_if_present(blk, b_off, slice);
                self.data_cache.update_if_present(blk, b_off, slice);
            }
        } else {
            // Large streaming write: avoid O(blocks) shard lock traffic
            self.block_cache.invalidate_block_range(first_blk, last_blk);
            self.data_cache.invalidate_block_range(first_blk, last_blk);
        }
    }
}
```

### MetadataBlockCache (16-shard, 4 MiB)

```rust
// src/storage.rs:154-224
struct MetadataBlockCache {
    shards: Box<[MetadataBlockShard]>,
    count: CachePadded<AtomicUsize>,
}

impl MetadataBlockCache {
    const NUM_SHARDS: usize = 16;
    const MAX_PER_SHARD: usize = 64; // 16 * 64 * 4 KiB = 4 MiB total cap
    // ...
}
```

- **Sharding**: 16 independent `RwLock<FxHashMap<u64, Arc<[u8; 4096]>>>` shards using Fibonacci hash (`block_id * 0x9E37_79B9_7F4A_7C15 >> 60`).
- **Entry type**: `Arc<[u8; BLOCK_SIZE]>` — reference-counted 4 KiB block.
- **Lock-free nested calls**: `get()` acquires a **shared read lock**, clones the `Arc`, releases the lock, then returns the `Arc`. This allows `with_block()` → `with_block()` nesting (e.g., double-indirect traversal) even when both blocks hash to the same shard — no deadlock.
- **Direct u64 read**: `read_u64_le(block_id, off)` reads an 8-byte pointer directly under the shard read lock **without cloning the Arc**, eliminating atomic refcount contention on hot indirect pointer blocks.
- **Eviction**: On insert when shard is full, drops **one arbitrary entry** (not full wipe).
- **Capacity**: 16 shards × 64 entries × 4 KiB = **4 MiB** fixed.

### DataPageCache (64-shard, Configurable, Second-Chance Clock)

```rust
// src/storage.rs:226-455
struct DataPageCache {
    shards: Box<[CachePadded<RwLock<DataCacheShard>>]>,
    max_per_shard: CachePadded<AtomicUsize>,
    count: CachePadded<AtomicUsize>,
}

impl DataPageCache {
    const NUM_SHARDS: usize = 64;
    const MAX_CACHED_EXTENT: usize = 64 * 1024; // 64 KiB

    fn default_capacity_bytes() -> usize { ... } // Reads OIFS_FILE_IO_CACHE_MB env
    fn blocks_per_shard_for_bytes(bytes: usize) -> usize { ... }

    fn new(capacity_bytes: usize) -> Self { ... }
}
```

- **Sharding**: 64 independent `RwLock<DataCacheShard>` using Fibonacci hash (`block_id * 0x9E37_79B9_7F4A_7C15 >> 58`).
- **Eviction policy**: **Second-Chance (Clock) algorithm** per shard. Each entry has a `referenced: AtomicBool`. On eviction scan, entries with `referenced=true` get a second chance (bit cleared, moved to back of ring); entries with `referenced=false` are evicted.
- **Default capacity**: **32 MiB** (configurable via `OIFS_FILE_IO_CACHE_MB` environment variable, max **4 GiB**).
- **Scan resistance**: Extents > `MAX_CACHED_EXTENT` (64 KiB) **bypass the cache entirely** — served by a single contiguous `pread`. This preserves sequential streaming throughput and prevents large scans from evicting hot random-access pages.
- **Coalesced miss handling**: On a cache miss for a full block, adjacent missed full blocks in the same request are coalesced into a single `pread` syscall, then each block is inserted into the cache.
- **Zero-copy hits**: `try_copy_into()` copies directly from the cached `Box<[u8; 4096]>` under a shared read lock, updating the `referenced` bit atomically.
- **Write coherence**: `update_if_present()` and `invalidate()`/`invalidate_block_range()` keep cache coherent with `pwrite` mutations.

### FileBacking Write Path

```rust
// src/storage.rs:1776-1785
Self::File(f) => {
    file_write_all_at(&f.file, offset, src)?;
    f.sync_mirrors_on_write(offset, src);
    Ok(())
}
```

Every `pwrite` is immediately followed by `sync_mirrors_on_write()` which:
1. Updates the in-memory bitmap mirrors (inode bitmap, data bitmap, journal buffer) if the write overlaps their regions.
2. For spans ≤ 64 blocks: updates `MetadataBlockCache` and `DataPageCache` in-place per block.
3. For spans > 64 blocks: invalidates the affected block range in both caches (avoids O(blocks) shard lock contention).

### Block Access API

| Method | Mmap | FileIo |
|--------|------|--------|
| `with_block(block_id, f)` | Zero-copy `&[u8]` from mapping | Cache hit: `Arc<[u8; 4096]>` from `MetadataBlockCache` (lock released before `f`); miss: `pread` + insert |
| `with_block_mut(block_id, f)` | Direct `&mut [u8]` into mapping | Load from cache or `pread`, run `f`, `pwrite` updated block, update `MetadataBlockCache`, invalidate `DataPageCache` |
| `read_block_ptr(block_id, idx)` | Direct from mapping | `read_u64_le` from `MetadataBlockCache` (no Arc clone) or `with_block` fallback |
| `write_block_ptr(block_id, idx, ptr)` | Direct into mapping | `pwrite` 8 bytes + `update_if_present` on both caches |

## ImageBacking Enum (Unified Interface)

```rust
// src/storage.rs:1038-1053
pub(crate) enum ImageBacking {
    Mmap(MmapMut),
    MmapReadOnly(Mmap),
    File(Box<FileBacking>),
}
```

Key methods:
- `open(file, mode)` / `open_read_only(file, mode)` — factory.
- `configure_regions(&mut self, sb)` — loads bitmap/journal mirrors for `FileIo`; no-op for `Mmap`.
- `as_mmap_slice(&self)` — returns `Some(&[u8])` for `Mmap`/`MmapReadOnly`, `None` for `FileIo`.
- `read_data_cached(offset, dst)` — Mmap: direct copy; FileIo: `DataPageCache` for ≤64 KiB, `pread` for larger.
- `try_read_data_cached_only(offset, dst)` — non-blocking cache-only read (returns `None` if any block would need `pread`).
- `write_all_at(offset, src)` — Mmap: `copy_from_slice`; FileIo: `pwrite` + `sync_mirrors_on_write`.
- `inode_bitmap_slice(sb)` / `data_bitmap_slice(sb)` — Mmap: slice from mapping; FileIo: `&inode_bitmap` / `&data_bitmap` mirrors.
- `inode_bitmap_slice_mut(sb)` / `data_bitmap_slice_mut(sb)` — returns `BitmapSliceMut` guard (auto-flushes dirty range on `Drop` for FileIo; zero-cost for Mmap).
- `journal_region_mut(sb)` / `journal_region_ref(sb)` — returns `JournalRegionMut` guard (auto-flushes on `Drop` for FileIo) or `&[u8]`.
- `apply_journal_op(sb, op)` — Mmap: delegates to `apply_op_in_place`; FileIo: updates mirrors + `pwrite` per op variant.
- `flush()` / `flush_range()` / `flush_async_range()` — Mmap: `msync`; FileIo: `sync_data()` (full file sync).

## BitmapSliceMut — Write-Through Bitmap Guard

```rust
// src/storage.rs:839-886
pub(crate) struct BitmapSliceMut<'a> {
    slice: &'a mut [u8],
    file_writeback: Option<(&'a File, u64)>,
    dirty_range: Option<(usize, usize)>,
}
```

- **Mmap**: `file_writeback = None`, `Drop` is a no-op.
- **FileIo**: `file_writeback = Some((file, bitmap_offset))`. On `Drop`, writes `dirty_range` (or full slice if unset) via `pwrite`.
- **Dirty range narrowing**: `set_dirty_range(byte_start, byte_end)` and `set_dirty_bits(start_bit, bit_count)` let callers limit writeback to modified bytes only.
- **Explicit flush**: `flush_writeback()` performs the `pwrite` immediately and marks the guard clean.

## JournalRegionMut — Write-Through WAL Guard

```rust
// src/storage.rs:908-971
pub(crate) struct JournalRegionMut<'a> {
    slice: &'a mut [u8],
    file_writeback: Option<(&'a File, u64)>,
    writeback: JournalWriteback,
}
```

- **Writeback modes**: `Full` (entire 132 KiB), `HeaderOnly` (64-byte header), `Append` (frame + optional wrap padding + header), `None` (read-only).
- **FileIo**: `pwrite` on `Drop` per mode.
- **Mmap**: `file_writeback = None`, `Drop` is no-op.

## Read-Only Mount Enforcement

```rust
// src/storage.rs:1014-1024
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageOpKind {
    Read,
    Write,
    BitmapRead,
    BitmapWrite,
    JournalRead,
    JournalWrite,
    Flush,
}

#[inline]
pub(crate) const fn storage_op_permitted(read_only: bool, op: StorageOpKind) -> bool {
    match op {
        StorageOpKind::Read | StorageOpKind::BitmapRead | StorageOpKind::JournalRead => true,
        StorageOpKind::Write
        | StorageOpKind::BitmapWrite
        | StorageOpKind::JournalWrite
        | StorageOpKind::Flush => !read_only,
    }
}
```

All mutating methods (`write_all_at`, `zero_block`, `copy_block`, `with_block_mut`, `inode_bitmap_slice_mut`, `data_bitmap_slice_mut`, `journal_region_mut`, `apply_journal_op`, `flush*`) check `storage_op_permitted(self.is_read_only(), kind)` and return `PermissionDenied` on read-only mounts.

## Cache Configuration

### DataPageCache (FileIo only)

| Parameter | Default | Range | Env Var |
|-----------|---------|-------|---------|
| Capacity | 32 MiB | 0 (disabled) – 4 GiB | `OIFS_FILE_IO_CACHE_MB` |
| Shards | 64 | fixed | — |
| Max cached extent | 64 KiB | fixed | — |
| Eviction | Second-Chance Clock | fixed | — |

Runtime resize: `ImageBacking::set_data_cache_capacity_bytes(bytes)` (clamps to 4 GiB, 0 disables cache and clears it).

### MetadataBlockCache (FileIo only)

| Parameter | Value |
|-----------|-------|
| Shards | 16 |
| Entries per shard | 64 |
| Total capacity | 4 MiB (fixed) |
| Entry type | `Arc<[u8; 4096]>` |
| Eviction | Drop one arbitrary entry on full |

## Trade-offs Summary

| Aspect | Mmap (default) | FileIo |
|--------|----------------|--------|
| **Read latency (hot)** | ~1–2 ns (L1 hit) | ~50–100 ns (cache hit + lock) |
| **Read throughput (streaming)** | OS page cache | Single `pread` per 64 KiB+ extent |
| **Write latency** | `memcpy` + async writeback | `pwrite` syscall per mutation |
| **Durability (process crash)** | Automatic (shared mapping) | Automatic (pwrite + mirrors) |
| **Durability (power loss)** | `msync` required | `pwrite` + `sync_data()` on flush |
| **SIGBUS risk** | Yes (truncation, disk full) | **None** |
| **Unsafe code** | `mmap`/`munmap` only | **100% Safe Rust** |
| **Memory usage** | OS page cache (unbounded) | Bounded user-space caches (4 MiB + 32 MiB default) |
| **Read-only `0444` files** | Yes (`MmapReadOnly`) | Yes (`pread`) |
| **Cache coherence** | N/A (OS page cache) | Explicit write-through mirrors + cache invalidation |

## Related Pages

- [Async I/O and Engines](../architecture/async_io_and_engines.md)
- [Block Allocation](../architecture/block_allocation.md)
- [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md)
- [Journal](../architecture/journal.md)
