---
type: architecture
title: Compression & Pre-Compression Filters
description: Seekable 64 KiB chunked compression (Zstd), ZstdContextPool with persistent scoped worker pool, SIMD pre-compression filters (Delta, ByteShuffle, BitShuffle, TruncPrecision), and two read-acceleration caches (ChunkReadCache for seekable chunks, DecodedBlobCache for whole-file blobs).
tags: [compression, zstd, filters, blosc2, entropy, cow, zero-copy, seekable-64k, caching, thread-pool, simd]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-01ceb1b2a92015c2306721dc
    resource: repo://src/disk/chunked.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-7d8517379a7d69084d77cf05
    resource: repo://src/disk/resize.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
  - id: openwiki-source-cf4646d1b98d2e5c392cf784
    resource: repo://src/zstd_pool.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
---

## Responsibility and ownership

The write, read, and filter pipeline live across several modules:

- `write_data_with_filters` ([`src/disk.rs#L4322-L4728`]) orchestrates the full staging sequence — pre-compression filter → zstd compression → encryption.
- `filters.rs` ([`src/filters.rs`]) provides the filter primitives, `FilterConfig` stored on the inode, the native C-Blosc2 wrapper, entropy analysis, and filter recommendation.
- `disk/chunked.rs` ([`src/disk/chunked.rs`]) implements the seekable 64KB chunked fast path (random reads/writes, COW extent swap, parallel chunk preparation).
- `disk/caches.rs` ([`src/disk/caches.rs`]) provides `DecodedBlobCache` (whole-file decoded blob cache for non-seekable compressed/encrypted files) and `ChunkReadCache` (per-chunk decompression cache for seekable files).
- `zstd_pool.rs` ([`src/zstd_pool.rs`]) manages thread-local Zstd contexts and a persistent scoped worker pool used for parallel chunk compression/decompression.

## The write-stage pipeline

Every initial write (`file_offset == 0`) flows through `plan_write_prepared` ([`src/disk.rs#L881-L1057`]), which applies a fixed, ordered staging pipeline. The reverse order is used on read (decrypt → decompress → unapply filter).

1. **Pre-compression filter** — `apply_filters_cow` transforms the raw payload into a more compressible form. This runs *before* compression so filters can collapse Shannon entropy that a generic LZ77 compressor cannot reuse.
2. **Compression** — governed by `CompressionMode` ([`src/disk.rs#L66-L78`]):
   - `Always`: always zstd (level 0).
   - `Never`: never compress.
   - `Auto` (default): compress only when the filtered data is ≥ 8KB, and only keep the compressed result if it is actually smaller than the working data.
   - `Stream { level }`: full-file stream compression with explicit Zstd level.
   - `Seekable { chunk_size, level }`: fixed 64KB chunked compression with O(1) random access.
3. **Encryption** — if a key is present, the (already compressed) data is encrypted with XChaCha20-Poly1305 and a fresh per-file nonce. Compressing before encrypting preserves compression ratio while keeping ciphertext entropy flat.

The ordering filter→compress→encrypt is why both `inode.compressed_size` (physical) and `inode.size` (logical) are tracked separately, and why the filter flags (`filter_typesize`, `filter_delta`, `filter_shuffle`, `filter_bitshuffle`) must be recorded on the inode to reverse the pipeline on read.

## Zero-copy filter staging

`apply_filters_cow` ([`src/filters.rs#L1116-L1124`]) returns a `Cow<[u8]>`: `Cow::Borrowed(data)` (zero allocation) when the filter is inactive or the typesize is not one of {1, 2, 4, 8}, and `Cow::Owned` only when a pipeline actually runs. On the common unfiltered/unencrypted path this eliminates every intermediate buffer copy and lets the uncompressed bytes flow straight into the write. `unapply_filters_cow` mirrors the same strategy on the read path ([`src/filters.rs#L1130-L1137`]).

## Filter pipeline ordering and SIMD acceleration

The composite filter pipeline executes filters in a fixed order on the forward path and reverses that order on the read path:

```
Write (forward):    Delta → ByteShuffle → BitShuffle → TruncPrecision
Read  (reverse):    TruncPrecision → BitShuffle → ByteShuffle → Delta
```

`TruncPrecision` is lossy; its unapply is a no-op. All other filters are perfectly reversible.

### SIMD implementations

Each filter has vectorized implementations for little-endian architectures:

| Filter | x86_64 (SSE2) | AArch64 (NEON) | Scalar fallback |
|--------|---------------|----------------|-----------------|
| **Delta encode** | `_mm_sub_epi8/16/32/64` 2× unrolled | `vsubq_u8/u16/u32/u64` 2× unrolled | `wrapping_sub` per element |
| **Delta decode** | Blelloch-style parallel prefix scan (`_mm_add_epi*`, `_mm_slli_si128`) 128B/iter | Tree-scan via `vaddq_*`, `vextq_*`, `vdupq_laneq_*` | Sequential prefix sum |
| **Shuffle encode** | `sse2_deinterleave_u16_bytes` via `_mm_unpacklo/hi_epi8/16/32` | `vld2q/4q_u8`, `vuzp1q/2q_u8` | Byte-wise transpose |
| **Shuffle decode** | `_mm_unpacklo/hi_epi8`, `_mm_unpacklo/hi_epi16` | `vld1q_u8`, `vst2q/4q_u8`, `vzip1q/2q_u8` | Byte-wise transpose |
| **BitShuffle** | `transpose_8x8_u64` delta-swap (branchless XOR/SHR/AND/SHL) | Same algorithm, compiles to ~15 A64 ALU ops | N/A (always SIMD on supported archs) |
| **TruncPrecision** | Aligned mask `&=` on `u32`/`u64` slices | Same | `from_le_bytes` / `to_le_bytes` per element |

Delta decode uses a **parallel prefix scan** (Blelloch-style) that reduces the loop-carried dependency to a single vector add per 128 bytes, achieving near-linear speedup on wide SIMD lanes. BitShuffle's `transpose_8x8_u64` is an involution (T(T(x)) = x), so the same routine serves both encode and decode.

### Filter configuration and recommendation

`FilterConfig` ([`src/filters.rs#L140-L176`]) is a compact bit-packed struct stored in the inode:
- `typesize: u8` — element size in bytes (1, 2, 4, 8); 0 = disabled
- `delta: bool` — first-order delta encoding
- `shuffle: bool` — byte-wise shuffle (matrix transposition)
- `bitshuffle: bool` — bit-wise shuffle (higher compression for binary/boolean/bitfield data)

Convenience constructors: `none()`, `numeric(typesize)` (Delta+Shuffle), `delta_only`, `shuffle_only`, `bitshuffle_only`, `custom`.

`recommend_filters(data)` ([`src/filters.rs#L1236-L1360`]) evaluates 13 candidate configurations plus a raw baseline using multi-window stride sampling (head/middle/tail 64KB each for files >256KB) and Rayon-parallel simulation across the persistent Zstd worker pool. It returns a `FilterRecommendation` with the best config by projected compressed size, entropy metrics, and space-savings percentages.

## ZstdContextPool and persistent scoped worker pool

### Thread-local context pooling

`zstd_pool.rs` ([`src/zstd_pool.rs`]) maintains per-thread caches of Zstd `CCtx`/`DCtx` objects to eliminate per-call allocation overhead on hot paths (one frame per append, one frame per 64 KiB chunk):

- **Compressors**: one per compression level in thread-local `HashMap<i32, Compressor>`. On thread exit, contexts return to a global pool capped at **32 per level** (`MAX_GLOBAL_COMPRESSORS_PER_LEVEL`).
- **Decompressors**: single thread-local `DCtx`, returned to a global pool capped at **32 total** (`MAX_GLOBAL_DECOMPRESSORS`).
- **Dictionary contexts**: dedicated TLS slots for `CDict`/`DDict` compression/decompression so dictionary state never leaks into non-dict calls.
- **Streaming decoder**: dedicated TLS `DCtx` with 64 KiB scratch buffer for concatenated multi-frame Zstd streams.

### Persistent scoped worker pool (`par_for_index`)

Beyond thread-local contexts, `zstd_pool` provides a **persistent scoped worker pool** ([`src/zstd_pool.rs#L680-L930`]) used for parallel chunk preparation and filter recommendation:

- **Worker threads**: `available_parallelism() - 1` threads (clamped to 1..15), named `oifs-chunk-w{idx}`, started once at first use.
- **Work stealing**: caller thread participates inline via dynamic work-stealing (`AtomicUsize::fetch_add` on `task.next`).
- **Dispatch guard**: a `Mutex<()>` (`dispatch_lock`) prevents re-entrant `par_for_index` calls and oversubscription — if another thread is already driving the pool, the caller falls back to inline sequential execution.
- **Synchronization**: `Condvar` wake/notify for task dispatch; `remaining_workers` counter with `done_cv` for join. No external dependencies (Rayon, crossbeam, etc.).
- **Panic handling**: worker panics are caught, `task.panicked` flag is set, remaining work is cancelled, and the panic propagates on join.

**Call sites**:
- `disk/chunked.rs`: parallel chunk compression during write ([`src/disk/chunked.rs#L794`], [`L850`], [`L1407`]) and read-ahead prefetch ([`src/disk/chunked.rs#L998`]).
- `filters.rs`: parallel filter candidate simulation in `recommend_filters` ([`src/filters.rs#L1340`]).
- `disk/batch.rs`: batch write chunk preparation ([`src/disk/batch.rs#L353`]).

**Work sizing**: `workers_to_wake(total, num_workers)` ([`src/zstd_pool.rs#L708`]) computes exact workers needed — the calling thread always participates, so at most `total - 1` additional workers are woken. For 4-chunk read-ahead this means ≤3 wakeups, eliminating thundering-herd overhead.

## Read-acceleration caches

Two distinct caches serve different access patterns. Both use 16 shards with lock-free `entry_count` atomic fast-bypass (single atomic load on cache miss for non-chunked workloads).

### ChunkReadCache — seekable 64 KiB chunk decompression cache

**Purpose**: Cache individual decoded chunks for `Seekable { chunk_size: 64 KiB }` files to enable O(1) random access and sub-chunk reads.

**Structure** ([`src/disk/caches.rs#L20-L150`]):
- 16 shards: `CachePadded<RwLock<VecDeque<(ChunkCacheKey, Arc<Vec<u8>>)>>>`
- `ChunkCacheKey = (inode_id: u64, chunk_idx: usize, raw_entry: u64, valid_len: usize)` — `raw_entry` encodes the on-disk block pointer and compressed length.
- **Max 4 entries per shard** (`MAX_PER_SHARD = 4`), eviction is FIFO (pop front).
- `entry_count: AtomicUsize` — fast bypass; if zero, cache miss returns immediately without shard lock.
- `copy_slice_if_hit` serves sub-chunk reads directly under shared read lock, copying only the requested slice from the cached `Arc<Vec<u8>>`.

**Sequential read-ahead** ([`src/disk/chunked.rs#L947-L1040`]):
- Detected on cache miss at `in_chunk_offset == 0` with previous chunk (`chunk_idx - 1`) present in cache.
- Triggers parallel prefetch of up to **4 subsequent chunks** via `par_for_index`.
- Prefetched chunks are decoded in parallel using the persistent worker pool and inserted into the cache.

**Tradeoff**: Small per-entry footprint (64 KiB max), optimized for random/sequential access on large seekable files. Does not cache whole-file payloads.

### DecodedBlobCache — whole-file decoded blob cache

**Purpose**: Eliminate the $O(\text{calls} \times \text{file\_size})$ full-file decode cliff on `read_at` for non-seekable compressed/encrypted files (stream-compressed, filtered, or encrypted files that must be decoded in one shot).

**Structure** ([`src/disk/caches.rs#L170-L300`]):
- 16 shards: `CachePadded<RwLock<VecDeque<(DecodedBlobKey, Arc<Vec<u8>>)>>>`
- `DecodedBlobKey = (inode_id: u64, size: u64, compressed_size: u64, first_block: u64, nonce: [u8; 24])` — binds to exact on-disk content.
- **Max 2 entries per shard** (`MAX_ENTRIES_PER_SHARD = 2`), **16 MiB per entry** (`MAX_ENTRY_BYTES`), **32 MiB total** (`MAX_TOTAL_BYTES`).
- Global memory cap enforced across shards without ever holding two shard locks simultaneously.
- Eviction is LRU-ish (pop front) with per-shard and global byte-count tracking.

**Tradeoff**: Larger entries, higher memory ceiling (32 MiB vs ChunkReadCache's ~4 MiB worst-case). Optimized for repeated `read_at` on the same non-seekable file. Does not help with seekable chunked files (those use ChunkReadCache).

### Cache invalidation

`invalidate_payload_caches(inode_id)` ([`src/disk.rs#L867-L872`]) clears **both** caches for a given inode:
```rust
pub(crate) fn invalidate_payload_caches(&mut self, inode_id: u64) {
    self.chunk_read_cache.invalidate_inode(inode_id);
    self.decoded_blob_cache.invalidate_inode(inode_id);
}
```

`clear_payload_caches()` ([`src/disk.rs#L874-L878`]) clears **all** entries in both caches (used during migration, defragmentation, resize).

**Invalidation sites** (representative, not exhaustive):
- **Write paths**: all chunked write variants in `disk/chunked.rs` ([`L1704`], [`L2030`], [`L2164`], [`L2216`], [`L2245`], [`L2255`], [`L2513`], [`L2725`]); legacy write in `disk.rs` ([`L4743`], [`L5737`], [`L8959`], [`L9869`], [`L10620`]).
- **Truncate**: `truncate_chunked_64k` in `chunked.rs` ([`L2275`], [`L2772`]).
- **Delete**: journal replay in `disk.rs` ([`L2783`]).
- **Migration v1→v2**: `maintenance.rs` ([`L111`] — `guard.clear_payload_caches()`).
- **Defragmentation**: safe mode ([`L777`], [`L895`] — `clear_payload_caches`), in-place ([`L1918`] — `clear_payload_caches`).
- **Resize**: `resize.rs` ([`L1422`] — `clear_payload_caches`).
- **Batch/transfer**: `batch.rs` ([`L1149`], [`L1155`], [`L1661`]), `transfer.rs` (multiple sites).

> **Note**: The original claim conflated `invalidate_payload_caches(inode_id)` (per-inode) with `clear_payload_caches()` (global). Maintenance, defrag, and resize use the global clear; write/truncate/delete use per-inode invalidate.

## Compression pipeline flow diagram

```mermaid
flowchart TB
    subgraph WritePath["Write Pipeline (file_offset == 0)"]
        A["Raw Payload"] --> B["apply_filters_cow<br/>(FilterConfig → FilterPipeline)"]
        B --> C{"CompressionMode"}
        C -->|Always/Auto/Stream/Seekable| D["zstd_pool::compress_frame<br/>(thread-local CCtx)"]
        C -->|Never| E["Pass through unchanged"]
        D --> F{"Encryption Key?"}
        E --> F
        F -->|Yes| G["XChaCha20-Poly1305<br/>(fresh nonce per file)"]
        F -->|No| H["Write to disk"]
        G --> H
    end

    subgraph ReadPath["Read Pipeline"]
        I["Read from disk"] --> J{"Encrypted?"}
        J -->|Yes| K["XChaCha20-Poly1305 Decrypt"]
        J -->|No| L["Pass through"]
        K --> M{"Compressed?"}
        L --> M
        M -->|Yes| N["zstd_pool::decompress_frame_into<br/>(thread-local DCtx)"]
        M -->|No| O["Pass through"]
        N --> P["unapply_filters_cow<br/>(FilterPipeline.reverse())"]
        O --> P
        P --> Q["Return logical payload"]
    end

    subgraph SeekableChunked["Seekable 64 KiB Chunked Path"]
        R["Random read_at(offset)"] --> S["Resolve chunk_idx = offset / 64KiB"]
        S --> T{"ChunkReadCache hit?"}
        T -->|Yes| U["copy_slice_if_hit<br/>(sub-chunk, zero alloc)"]
        T -->|No| V["Read chunk blocks from disk"]
        V --> W["zstd_pool parallel decompress<br/>(par_for_index if prefetch)"]
        W --> X["Insert into ChunkReadCache"]
        X --> U
        U --> Y["Return slice"]
    end

    subgraph FilterRecommendation["Filter Recommendation (recommend_filters)"]
        Z["Input data"] --> AA{"size > 256KB?"}
        AA -->|Yes| AB["Multi-window sample:<br/>Head 64KB + Mid 64KB + Tail 64KB"]
        AA -->|No| AC["Use full data"]
        AB --> AD["13 filter candidates + raw baseline"]
        AC --> AD
        AD --> AE["par_for_index across<br/>persistent Zstd worker pool"]
        AE --> AF["Compress each candidate<br/>(thread-local CCtx)"]
        AF --> AG["Score by projected compressed size"]
        AG --> AH["Return FilterRecommendation"]
    end
```

## Extension points

- **Custom filters**: `FilterPipeline::then` chains arbitrary `FilterType` variants. Add new `FilterType` enum variants and implement encode/decode in `filters.rs`.
- **Compression modes**: Extend `CompressionMode` enum and handling in `plan_write_prepared` / `read_at_with_inode`.
- **Dictionary registration**: `ZstdDictRegistry::register` / `set_default` for trained Zstd dictionaries (CDict/DDict pooled in `zstd_pool`).
- **Cache tuning**: `ChunkReadCache::MAX_PER_SHARD`, `DecodedBlobCache::MAX_ENTRIES_PER_SHARD`, `MAX_ENTRY_BYTES`, `MAX_TOTAL_BYTES` are `pub(crate) const` — adjustable without API breakage.
- **Worker pool sizing**: `workers_to_wake` logic and `num_workers` clamp (1..15) in `worker_pool()` initialization.

## Invariants and failure semantics

- **Filter metadata consistency**: `WriteCase::rewrites_filter_metadata()` guarantees that any write rebuilding the whole payload (FullOverwrite, Recompress) also persists the effective `FilterConfig` into the inode. Missing this leaves filtered payload with raw-read expectations → silent corruption.
- **Cache coherence**: Every mutation that changes on-disk payload (write, truncate, delete, migrate, defrag, resize) invalidates the corresponding cache entries. Per-inode invalidate for targeted ops; global clear for bulk ops.
- **Worker pool re-entrancy**: `dispatch_lock` try-lock ensures at most one `par_for_index` driver at a time. Nested calls fall back to inline execution — no deadlock, no oversubscription.
- **Panic safety**: Worker panics set `task.panicked`, cancel remaining work via `task.next = total`, and the panic is observed on `WaitGuard` drop. The calling thread's work completes or panics inline.
- **Zstd context lifecycle**: Thread-local contexts return to global pools on thread exit (`Drop` impls). Global pools have hard caps (32/level compressors, 32 decompressors) — excess contexts are dropped, not leaked.
- **BitShuffle involution**: `transpose_8x8_u64` is its own inverse — encode and decode share the exact same routine, eliminating drift risk.

## Focused tests

- `filters.rs`: Kani proofs for round-trip correctness of Delta, Shuffle, BitShuffle, full pipeline, unaligned tails, wrapping extremes ([`src/filters.rs#L1400-L1500`]).
- `chunked.rs`: Bugfix reproduction tests for chunked read/write/truncate edge cases ([`src/disk/chunked.rs#L2780`]).
- `zstd_pool.rs`: `par_for_index` integration tested implicitly via chunked write/read and filter recommendation paths.
- `caches.rs`: Cache hit/miss/eviction metrics exposed via `metrics_snapshot()` for observability.
