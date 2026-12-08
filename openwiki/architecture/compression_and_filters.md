---
type: architecture
title: Compression & Pre-Compression Filters
description: Seekable 64 KiB chunked compression (Zstd), ZstdContextPool with persistent scoped worker pool, SIMD pre-compression filters (Delta, ByteShuffle, BitShuffle, TruncPrecision), and two read-acceleration caches (ChunkReadCache for seekable chunks, DecodedBlobCache for whole-file blobs).
tags: [compression, zstd, filters, blosc2, entropy, cow, zero-copy, seekable-64k, caching, thread-pool, simd]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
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

## Compression pipeline flow diagram

```mermaid
flowchart TB
    subgraph WritePath["Write Pipeline (file_offset == 0)"]
        A["Raw Payload"] --> B["apply_filters_cow<br/>(FilterConfig → FilterPipeline)"]
        B --> C{"CompressionMode"}
        C -->|Always/Auto/Stream| D["zstd_pool::compress_frame<br/>(thread-local CCtx)"]
        C -->|Seekable| E["write_chunked_64k_pipeline<br/>(64KB chunks, parallel)"]
        C -->|Never| F["Pass through"]
        D --> G["Encryption (XChaCha20-Poly1305)<br/>if key present"]
        E --> G
        F --> G
        G --> H["Write to disk"]
    end

    subgraph ReadPath["Read Pipeline"]
        I["Read from disk"] --> J{"Encrypted?"}
        J -->|Yes| K["Decrypt"]
        J -->|No| L
        K --> L{"Compressed?"}
        L -->|Stream| M["zstd_pool::decompress_frame_into<br/>(thread-local DCtx)"]
        L -->|Seekable 64K| N["read_at_chunked_64k<br/>(single chunk decode + cache)"]
        L -->|None| O["Direct copy"]
        M --> P["unapply_filters_cow<br/>(reverse pipeline)"]
        N --> P
        O --> P
        P --> Q["Caller buffer"]
    end

    subgraph FilterPipeline["FilterPipeline.apply / unapply"]
        direction LR
        FP1["Delta"] --> FP2["ByteShuffle"]
        FP2 --> FP3["BitShuffle"]
        FP3 --> FP4["TruncPrecision"]
        FP4 -.->|Reverse order on read| FP3
    end

    subgraph ZstdPool["zstd_pool.rs"]
        Z1["Thread-local CCtx/DCtx"] --> Z2["Global pool (32 per level / 32 total)"]
        Z3["par_for_index<br/>persistent workers"] --> Z4["oifs-chunk-w{N} threads<br/>(num_cpus-1, clamp 1..15)"]
        Z2 --> Z3
    end

    subgraph Caches["disk/caches.rs"]
        C1["ChunkReadCache<br/>16-shard, max 4/shard<br/>key: (inode,chunk,raw_entry,valid_len)"]
        C2["DecodedBlobCache<br/>16-shard, max 2/shard, 16MB/entry<br/>key: (inode,size,comp_size,block,nonce)"]
    end

    WritePath -.-> ZstdPool
    ReadPath -.-> ZstdPool
    ReadPath -.-> Caches
```

## Seekable 64 KiB chunked compression

### Write path: 3-stage out-of-lock parallel pipeline

`write_chunked_64k_pipeline_with_mode` ([`src/disk/chunked.rs#L1077-L1170`]) executes three distinct stages:

1. **Stage 1 (shared read lock)** — `prepare_chunked_64k_stage1` inspects the inode, borrows full-chunk slices directly as `Cow::Borrowed` when the write covers an entire 64KB chunk, and allocates `Cow::Owned` buffers only for read-modify-write (RMW) or format-upgraded chunks. Returns a `ChunkedStage1` snapshot containing the inode generation, new file size, and a vector of `(chunk_idx, Cow<[u8]>, valid_len)`.

2. **Stage 2 (zero filesystem locks)** — Parallel Zstd compression and XChaCha20 encryption across CPU cores via `par_for_index`. Each chunk independently calls `prepare_chunk_payload_with_batch` which:
   - Compresses with pooled `CCtx` (or `CDict` if dictionary compression is active)
   - Checks `compressed_len < valid_len` AND post-AEAD size `< 65535` **before** encrypting, so incompressible encrypted chunks skip the AEAD pass entirely
   - Encrypts with batch-AEAD (precomputed `PrecomputedBatchAead` + derived per-chunk nonce) or per-chunk nonce
   - Returns `(payload_bytes, flag, compressed_len, blocks_needed)`

3. **Stage 3 (exclusive write lock)** — Validates the inode generation hasn't changed (`can_use_prepared`), then atomically commits via WAL (`commit_prepared_chunked_write`) or legacy path. On conflict, falls back to `write_chunked_64k_internal` (sequential re-preparation under lock).

### Read path: single-chunk decode with cache and prefetch

`read_at_chunked_64k` ([`src/disk/chunked.rs#L811-L980`]) has two fast paths:

- **Parallel multi-chunk (≥192 KiB spans)**: Splits the read range into per-chunk tasks, submits to `par_for_index`. Each task calls `read_single_chunk_into` directly into the caller's buffer for full-chunk requests, or via a thread-local scratch buffer for sub-chunk slices. The `WipeRefMutOnDrop` guard zeroes decrypted plaintext on drop when the file is encrypted.

- **Sequential single-chunk loop**: For each chunk:
  1. Full valid chunk → `read_single_chunk_into` straight into caller's buffer (zero allocation, zero cache lock).
  2. Sub-chunk slice → `ChunkReadCache.copy_slice_if_hit` under shared read lock; copies only the requested slice from the cached `Arc<Vec<u8>>`.
  3. Cache miss → decodes chunk into a temporary `Vec<u8>`, copies the slice, then inserts the full decoded chunk into `ChunkReadCache` as an `Arc`.
  4. **Sequential prefetch**: When a cache miss occurs at chunk offset 0 and the previous chunk was cached, triggers parallel prefetch of up to 4 subsequent chunks via `par_for_index`, inserting all into the cache.

`read_single_chunk_into` ([`src/disk/chunked.rs#L522-L730`]) resolves the logical chunk entry, reads the compressed/encrypted blocks from the backing store, decrypts (if encrypted), decompresses (if `FLAG_COMPRESSED`), and writes directly into the provided destination buffer.

### Chunk payload preparation and encryption/compression interaction

`prepare_chunk_payload_with_batch` ([`src/disk/chunked.rs#L360-L430`]) is the core per-chunk preparation routine. It encodes the **compression-then-encryption** ordering and the size-gating logic:

```text
if compress:
    compressed = zstd(chunk_buf)
    # Size check BEFORE encrypting:
    if encryption_key exists:
        fits = (24 + compressed.len() + 16) < valid_len && < 65535
    else:
        fits = compressed.len() < valid_len && < 65536
    if fits: keep compressed
    else: discard compressed → treat as RAW
else:
    compressed = None

if encryption_key exists:
    if compressed exists:
        flag = FLAG_COMPRESSED
        payload = encrypt(compressed, AAD(flag=COMPRESSED))
    else:
        flag = FLAG_RAW
        payload = encrypt(chunk_buf, AAD(flag=RAW))
else:
    if compressed exists:
        flag = FLAG_COMPRESSED
        payload = compressed
    else:
        flag = FLAG_RAW
        payload = chunk_buf
```

This ensures:
- Compressed-then-encrypted chunks carry `FLAG_COMPRESSED` in their AAD (authenticated).
- Raw-encrypted chunks carry `FLAG_RAW`.
- Incompressible data never pays the encryption overhead for a compressed frame that would be discarded anyway.
- The `compressed_len` stored in the `ChunkEntry` is always the **post-AEAD ciphertext length** for encrypted files, and the raw Zstd frame length for unencrypted files.

## ZstdContextPool and persistent worker pool

### Thread-local context pooling

`zstd_pool.rs` ([`src/zstd_pool.rs`]) maintains per-thread pools of Zstd contexts to avoid per-call `CCtx`/`DCtx` allocation (hundreds of KB each):

- `COMPRESSORS`: `HashMap<i32, Compressor>` — one compressor per compression level used by the thread.
- `DECOMPRESSOR`: single-frame `Decompressor`.
- `DICT_COMPRESSOR` / `DICT_DECOMPRESSOR`: dedicated contexts for dictionary-based compression so dictionary state never leaks into non-dict calls.
- `FAST_VEC_DECOMPRESSOR`: `DCtx` for zero-`memset` `Vec<u8>` decompression via `zstd_safe::WriteBuf`.
- `STREAM_DECOMPRESSOR`: streaming `DCtx` with 64KB scratch buffer and loaded-dictionary fingerprint for concatenated multi-frame Zstd streams.

On thread exit, `Drop` impls return contexts to global `Mutex<Vec<...>>` pools (max 32 decompressors, 32 compressors per level). `release_pooled_contexts()` clears the current thread's pools explicitly.

### Persistent scoped worker pool (`par_for_index`)

`par_for_index(total, f)` ([`src/zstd_pool.rs#L800-L940`]) executes `f(0..total)` in parallel using a persistent worker pool:

- **Worker threads**: Created once at first use, named `oifs-chunk-w{N}`. Count = `num_cpus().saturating_sub(1).clamp(1, 15)`.
- **Dispatch**: Caller holds a `dispatch_lock` (try-lock; falls back to inline sequential on contention). Submits a `SharedTask` with atomic `next` index (work-stealing), `remaining_workers` counter, and `panicked` flag.
- **Wakeup logic**: `workers_to_wake(total, num_workers)` computes the exact number of background workers to notify: `min(num_workers, total.saturating_sub(1))`. The calling thread always participates inline.
- **Synchronization**: `Condvar` wakeups use exact-count `notify_one`/`notify_all` proven live via Kani model checking. `WaitGuard` blocks the caller until `remaining_workers == 0`.
- **Panic propagation**: Worker panics set `panicked=true`, drain remaining work, and re-panic on the caller thread after `WaitGuard` drops.

Used by:
- Chunked write Stage 2 (parallel `prepare_chunk_payload_with_batch` across chunks)
- Chunked read parallel multi-chunk path (≥192 KiB)
- Sequential read prefetch (up to 4 chunks)
- Filter recommendation (parallel candidate evaluation)

### Dictionary registry

`ZstdDictRegistry` ([`src/zstd_pool.rs#L200-L400`]) manages trained Zstd dictionaries:
- Keyed by 32-bit `dict_id` (plus level for `CDict`).
- Caches raw bytes, `DDict`, and `CDict` (max 64 dicts, 256 `CDict`s).
- Optional `default_dict_id` governs new writes.
- `is_subset_of(other)` enables snapshot-based cache coherency checks across registry instances.

## Read-acceleration caches

### ChunkReadCache — per-chunk decompression cache (seekable files)

**Structure** ([`src/disk/caches.rs#L20-L150`]):
- 16 shards (`CachePadded<RwLock<VecDeque<...>>>`), sharded by `(inode_id, chunk_idx)` via Fibonacci hashing (`>> 60`).
- Key: `(inode_id: u64, chunk_idx: usize, raw_entry: u64, valid_len: usize)` — `raw_entry` encodes the on-disk block pointer and compressed length, so cache entries are invalidated automatically when the chunk is rewritten.
- Value: `Arc<Vec<u8>>` — full 64KB decoded plaintext, shared across readers.
- Max 4 entries per shard (`MAX_PER_SHARD`), LRU eviction via `VecDeque` push-back / pop-front.
- `entry_count` atomic fast-path bypass: non-chunked workloads pay a single `AtomicUsize::load(Acquire)` on invalidation.

**Operations**:
- `copy_slice_if_hit(inode_id, chunk_idx, raw_entry, valid_len, in_chunk_offset, dst)` — copies only the requested sub-slice directly into caller's buffer under shared read lock; returns bytes copied.
- `has_chunk(inode_id, chunk_idx)` — existence check used by sequential prefetch heuristic.
- `insert(inode_id, chunk_idx, raw_entry, valid_len, Arc<Vec<u8>>)` — deduplicates by key, enforces per-shard capacity.
- `invalidate_inode(inode_id)` — called on write/truncate/defrag; scans all 16 shards, removes matching `inode_id`, updates `entry_count`.

**Integration in read path** ([`src/disk/chunked.rs#L947-L1040`]):
```rust
let hit_len = guard.chunk_read_cache.copy_slice_if_hit(
    inode_id, chunk_idx, raw_entry, chunk_valid_len,
    in_chunk_offset, &mut buf[bytes_read..]
);
let is_sequential = hit_len.is_none()
    && in_chunk_offset == 0
    && chunk_idx > 0
    && guard.chunk_read_cache.has_chunk(inode_id, chunk_idx - 1);
```
On miss at chunk offset 0 with previous chunk cached → parallel prefetch of up to 4 subsequent chunks.

### DecodedBlobCache — whole-file decoded blob cache (non-seekable files)

**Structure** ([`src/disk/caches.rs#L183-L280`]):
- 16 shards, keyed by `inode_id` only.
- Key: `(inode_id, size, compressed_size, first_block, nonce)` — any metadata change (size, compression, encryption nonce, block pointer) produces a new key, implicitly invalidating the old entry.
- Value: `Arc<Vec<u8>>` — fully decoded (decompressed + decrypted) file contents.
- Max 2 entries per shard, max 16 MB per entry, max 32 MB total across all shards.
- Global memory cap enforced by evicting from peer shards without holding two shard locks simultaneously.

**Operations**:
- `get(inode_id, inode)` — returns `Arc<Vec<u8>>` if key matches.
- `insert(inode_id, inode, blob)` — evicts same-inode entries first, then LRU, then cross-shard to respect global cap.
- `invalidate_inode(inode_id)` — removes all entries for the inode.

**Use case**: Non-seekable compressed/encrypted files (stream compression mode) where `read_at` would otherwise require full-file decode on every call. `read_data_internal` ([`src/disk.rs`]) checks this cache before falling back to streaming decode.

### Cache invalidation across mutations

`DiskManagerInner::invalidate_payload_caches(inode_id)` ([`src/disk.rs#L807-L812`]) is called after every successful write, truncate, defrag, or rename that mutates file data:

```rust
pub(crate) fn invalidate_payload_caches(&mut self, inode_id: u64) {
    self.chunk_read_cache.invalidate_inode(inode_id);
    self.decoded_blob_cache.invalidate_inode(inode_id);
}
```

This ensures:
- Seekable chunked files: `ChunkReadCache` entries keyed by `raw_entry` are naturally invalidated when the chunk's on-disk location or compressed length changes; `invalidate_inode` provides a belt-and-suspenders sweep.
- Non-seekable files: `DecodedBlobCache` entries keyed by `(size, compressed_size, first_block, nonce)` are invalidated by the metadata change; explicit invalidation handles edge cases (e.g., encryption nonce unchanged but content changed).

## Chunked truncation and cache interaction

`truncate_chunked_64k` ([`src/disk/chunked.rs#L2024-L2500`]) handles both expansion (sparse) and shrinking:
- **Shrinking**: Iterates chunks beyond `new_chunks`, frees their data blocks via `AllocSim` (journal) or direct allocator, prunes unused indirect pointer blocks, and re-encodes the new last chunk if it becomes partial.
- **Expansion**: If extending past a partial encrypted tail chunk whose `compressed_len == 65535` (saturated), re-encrypts that tail at full 64KB length.
- In both paths, calls `invalidate_payload_caches(inode_id)` after commit.

## Extension points and configuration

| Extension point | Location | Description |
|-----------------|----------|-------------|
| Custom `FilterPipeline` | `filters.rs` | Chain arbitrary `FilterType` via `FilterPipeline::new(typesize).then(FilterType::Delta)...` |
| `FilterConfig` on inode | `inode.rs`, `disk.rs` | Persisted in inode metadata; read path reconstructs pipeline from flags. |
| Dictionary registration | `zstd_pool.rs` | `ZstdDictRegistry::register(dict_bytes)` → `dict_id`; `set_default(dict_id)` for new writes. |
| Compression level | `CompressionMode` | Per-file or per-write via `write_chunked_64k(inode_id, offset, data, level)`. |
| Batch AEAD | `encryption.rs` | `PrecomputedBatchAead::new(key, seed, scheme)` + `derive_batch_chunk_nonce(seed, chunk_idx)` for multi-chunk encryption with single key derivation. |

## Focused tests and verification

| Test target | Location | Property verified |
|-------------|----------|-------------------|
| Delta round-trip | `filters.rs` Kani proof | `delta_decode(delta_encode(x)) == x` for u32 |
| Filter recommend idempotence | `filters.rs` tests | Same input → same best config |
| Zstd context pool leakage | `zstd_pool.rs` tests | Contexts returned to global pool on thread exit |
| Worker pool exact wakeup | `zstd_pool.rs` Kani proof | `workers_to_wake` bounds + liveness (no deadlock on `notify_one`) |
| Chunked write Stage 2 parallelism | `chunked.rs` tests | `par_for_index` used for >1 chunk, sequential fallback for 1 |
| Cache invalidation on write | `disk.rs` integration tests | `invalidate_payload_caches` called after commit |
| Chunked read prefetch heuristic | `chunked.rs` tests | Sequential miss at offset 0 triggers ≤4 chunk prefetch |
