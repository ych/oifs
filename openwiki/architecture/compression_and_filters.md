---
type: architecture
title: Compression & Pre-Compression Filters
description: Seekable 64 KiB chunked compression (Zstd), ZstdContextPool with persistent scoped worker pool, SIMD pre-compression filters (Delta, ByteShuffle, BitShuffle, TruncPrecision), filter recommendation CLI, and two read-acceleration caches (ChunkReadCache for seekable chunks, DecodedBlobCache for whole-file blobs).
tags: [compression, zstd, filters, blosc2, entropy, cow, zero-copy, seekable-64k, caching, thread-pool, simd]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-26T14:30:39.595Z
sources:
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-c91c74d83af85a9fc32352c6
    resource: repo://src/disk/batch.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-01ceb1b2a92015c2306721dc
    resource: repo://src/disk/chunked.rs
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-7d8517379a7d69084d77cf05
    resource: repo://src/disk/resize.rs
  - id: openwiki-source-815458f7d1f1606424d91844
    resource: repo://src/disk/transfer.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
  - id: openwiki-source-cf4646d1b98d2e5c392cf784
    resource: repo://src/zstd_pool.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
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

`recommend_filters(data)` ([`src/filters.rs#L1197-L1360`]) evaluates 13 candidate configurations plus a raw baseline using multi-window stride sampling (head/middle/tail 64KB each for files >256KB) and Rayon-parallel simulation across the persistent Zstd worker pool. It returns a `FilterRecommendation` with the best config by projected compressed size, entropy metrics, and space-savings percentages.

#### Filter recommendation CLI (`filter-analyze`)

The `oifs` CLI exposes a `filter-analyze` subcommand ([`src/bin/oifs.rs#L1126-L1442`]) that:
- Reads a host file, runs `recommend_filters`, and prints a formatted report
- Shows entropy, projected compressed size, compression ratio, and space savings for each candidate
- Marks the recommended pipeline and prints equivalent Blosc2 filter names
- Outputs the exact `oifs put` command to import the file with the recommended filter and typesize

## Zstd context pooling (`zstd_pool`)

### Thread-local single-frame contexts

Every `zstd::stream::encode_all` / `zstd::stream::Decoder::new` allocates and initialises a fresh `CCtx` / `DCtx`, which costs hundreds of kilobytes of internal tables. On the hot paths (one frame per append, one frame per 64 KiB chunk) that allocation dominates the actual compression work.

Each thread keeps one compressor per compression level and one decompressor in thread-local storage ([`src/zstd_pool.rs#L54-L94`]):

```rust
thread_local! {
    static COMPRESSORS: RefCell<LocalCompressors> = ...
    static DECOMPRESSOR: RefCell<LocalDecompressor> = ...
    static DICT_COMPRESSOR: RefCell<Option<CCtx>> = ...
    static DICT_DECOMPRESSOR: RefCell<Option<DCtx>> = ...
    static FAST_VEC_DECOMPRESSOR: RefCell<Option<DCtx>> = ...
    static STREAM_DECOMPRESSOR: RefCell<StreamDecompressorSlot> = ...
}
```

`LocalCompressors` and `LocalDecompressor` implement `Drop` that return their contexts to **global pools** bounded at 32 entries per compressor level and 32 total decompressors ([`src/zstd_pool.rs#L16-L94`]). This eliminates per-call `CCtx`/`DCtx` allocation overhead on hot paths.

### Dictionary-aware contexts

Separate `DICT_COMPRESSOR` and `DICT_DECOMPRESSOR` thread-local slots hold dedicated `CCtx`/`DCtx` for dictionary-based compression so dictionary state never leaks into non-dict `compress_frame` calls. The streaming decoder (`STREAM_DECOMPRESSOR`) caches a 64 KiB scratch buffer and the loaded `(dict_id, hash)` fingerprint to skip dictionary reload on consecutive frames sharing the same dictionary.

### Public API

- `compress_frame(data, level)` — single-frame compress using pooled per-level compressor
- `decompress_frame_into(source, destination)` — single-frame decompress into pre-allocated buffer using pooled decompressor
- `decompress_frame_to_vec(source, expected_len)` — decompress directly into an unzeroed `Vec<u8>` via `zstd_safe::WriteBuf`, eliminating up-front `memset(0)`
- `compress_frame_with_cdict(data, cdict)` / `decompress_frame_into_with_ddict(...)` — dictionary variants using dedicated TLS contexts
- `decompress_frame_streaming_append(frame, dict, out, max_total)` — concatenated multi-frame streaming with dictionary fingerprint caching
- `frame_dict_id(source)` / `dict_id_from_bytes(dict)` — extract Zstd dictionary IDs from frames and raw dictionaries
- `train_dictionary(samples, max_bytes)` — train a Zstd dictionary from samples
- `ZstdDictRegistry` — thread-safe registry of `CDict`/`DDict` keyed by 32-bit `dict_id` (plus level for `CDict`), with lock-free fast path for empty registry and default dictionary lookup ([`src/zstd_pool.rs#L190-L450`])

## Persistent scoped worker pool (`par_for_index`)

A lightweight, zero-dependency scoped thread pool powers parallel chunk preparation and multi-chunk reads ([`src/zstd_pool.rs#L459-L769`]).

- Spawns `num_cpus - 1` workers at first use, clamped to 1..15, named `oifs-chunk-w{N}`
- Workers park on a `Condvar`; each dispatch increments a generation counter to avoid `pthread_create` churn
- Calling thread participates inline via dynamic work-stealing (`task.next.fetch_add(1)`)
- Falls back to sequential execution when `total <= 1` or another thread already holds the dispatch lock
- `WaitGuard` on drop blocks until `remaining_workers == 0`; no re-lock of the state mutex needed

Used by:
- `read_chunked_64k_internal` for multi-chunk reads (≥3 chunks) — decodes directly into disjoint output slices
- `read_at_chunked_64k` for large `read_at` spans (≥192 KiB) regardless of alignment
- `recommend_filters` to evaluate candidate filter pipelines in parallel
- `ChunkReadCache` sequential access detection triggers parallel prefetch of up to 4 subsequent chunks

## Seekable 64 KiB chunked fast path (`disk/chunked.rs`)

Files created with `CompressionMode::Seekable { chunk_size: 65536, level }` get the `INODE_FLAG_SEEKABLE_64K` flag. Each logical 64 KiB chunk is compressed independently and stored as a contiguous run of 4 KiB blocks. The `ChunkEntry` packs `start_block: u32`, `block_count: u8` (1..16), `flags: u8` (Empty/Compressed/Raw), and `compressed_len: u16` into a single `u64` slot in the inode's block pointer tree ([`src/inode.rs#L75-L120`]).

### Chunk preparation (`prepare_chunk_payload`)

`prepare_chunk_payload` ([`src/disk/chunked.rs#L1006-L1120`]) runs entirely out of the inode lock:

1. Compresses the chunk (using `zstd_pool::compress_frame` or `compress_frame_with_cdict` for dictionary)
2. Checks post-AEAD size before encrypting (incompressible encrypted chunks never waste AEAD pass)
3. Encrypts with per-chunk AAD (`inode_id`, `chunk_idx`, `FLAG_COMPRESSED`/`FLAG_RAW`, scheme) and fresh nonce
4. Returns `(payload_bytes, flag, compressed_len, block_count)`

### Parallel pipelined writes (`write_chunked_64k_pipeline`)

`write_chunked_64k_pipeline` ([`src/disk/chunked.rs#L1122-L1400`]):
1. Splits the write into affected chunks, calculates valid lengths (partial first/last chunk)
2. Uses `par_for_index` to prepare all chunk payloads in parallel
3. Under the commit lock: allocates or COW-swaps block extents per chunk, issues a single contiguous `write_all_at` per chunk, updates `ChunkEntry` slots in the inode's block tree, journals metadata ops
4. On truncation: `truncate_chunked_64k` frees whole chunks beyond the new size and adjusts the final chunk's `block_count`/`compressed_len`

### Random reads (`read_single_chunk_into`, `read_at_chunked_64k`)

`read_single_chunk_into` ([`src/disk/chunked.rs#L1548-L1800`]) decodes a single chunk into a caller-provided buffer with zero per-chunk heap allocations on steady-state worker threads:
- Resolves the `ChunkEntry`, reads the compressed/encrypted blocks from disk
- Decrypts (if encrypted) into a thread-local scratch buffer with a `WipeRefMutOnDrop` guard that zeroes plaintext on drop
- Decompresses using pooled `decompress_frame_into` (or `decompress_frame_into_with_ddict` for dictionary frames)
- Handles partial chunk reads at boundaries via `TL_BOUNDARY_SCRATCH`

`read_at_chunked_64k` ([`src/disk/chunked.rs#L1800-L2000`]) provides arbitrary-offset reads:
- For spans ≥ 192 KiB: parallel multi-chunk fast path using `par_for_index`, each worker decodes its chunk directly into the caller's output buffer at the correct offset
- For smaller spans: sequential single-chunk reads with boundary scratch buffer

`read_chunked_64k_internal` decodes an entire seekable file by parallel multi-chunk decode directly into a pre-allocated output vector.

## Read-acceleration caches (`disk/caches.rs`)

### `ChunkReadCache` — per-chunk decompression cache for seekable files

- 16 shards, each a `CachePadded<RwLock<VecDeque>>` with max 4 entries per shard
- Key: `(inode_id, chunk_idx, raw_entry, valid_len)` where `raw_entry` encodes the on-disk block pointer and compressed length
- Atomic `entry_count` fast bypass: non-chunked workloads pay a single atomic load on invalidation
- `copy_slice_if_hit` serves sub-chunk reads directly under shared read lock
- Sequential access detection (cache miss at offset 0 with previous chunk cached) triggers parallel prefetch of up to 4 subsequent chunks via `par_for_index`

### `DecodedBlobCache` — whole-file decoded payload cache for non-seekable files

- 16 shards, max 2 entries per shard, 16 MiB per entry, 32 MiB global cap
- Key: `(inode_id, size, compressed_size, first_block, nonce)` — invalidates on any content change
- Used by `read_at_with_inode` to avoid the O(calls × file_size) full-file decode cliff on non-seekable compressed/encrypted files
- Global memory enforcement without holding two shard locks simultaneously

### Invalidation

Two invalidation functions exist:
- `invalidate_payload_caches(inode_id)` — per-inode, clears both caches for a specific inode; invoked on write paths (all chunked write variants, legacy write, truncate, delete, batch/transfer operations)
- `clear_payload_caches()` — global, clears all entries in both caches; invoked on migration v1→v2, defragmentation (safe mode and in-place), and resize

## Dictionary workflow

The `ZstdDictRegistry` provides a thread-safe registry for custom Zstd dictionaries:

1. **Training**: `zstd_pool::train_dictionary(samples, max_bytes)` produces a raw dictionary with embedded non-zero `dict_id`
2. **Registration**: `registry.register(dict_bytes)` validates, constructs `DDict`, caches raw bytes + Blake2b512 content hash (truncated to 32 bytes), returns `dict_id`
3. **Default dictionary**: `registry.set_default(Some(dict_id))` sets the active compression dictionary; `default_cdict(level)` returns a pooled `CDict` for the default dictionary at a given level
4. **Decompression**: Reader calls `frame_dict_id(source)` to get required `dict_id`, then `registry.get_ddict(dict_id)` to obtain the `DDict` for decompression
5. **Coexistence**: Multiple dictionary revisions can coexist (keyed by `dict_id`); `is_subset_of` enables mount-time validation that all dictionaries required by the image are present in the registry

Maximum limits: 64 raw dictionaries, 256 prepared `CDict`s, 16 MiB max raw dictionary size.

## Configuration and operations

### Compression mode selection

| Mode | Use case |
|------|----------|
| `Auto` (default) | General purpose; compresses ≥8KB filtered data only when beneficial |
| `Never` | Incompressible data (pre-compressed media, encrypted blobs) |
| `Always` | Force compression for testing or known-compressible workloads |
| `Stream { level }` | Full-file streaming compression; requires full rewrite on random writes |
| `Seekable { chunk_size: 65536, level: 1 }` | Random-access workloads; O(1) reads, parallel chunk writes |

### Filter selection heuristics

The `filter-analyze` command and `recommend_filters` evaluate these signals:

| Data pattern | Recommended filter | Rationale |
|--------------|-------------------|-----------|
| Strong linear/temporal correlation (time series, counters) | `Delta` | First-order differences collapse dynamic range |
| Structured record alignment (AoS, fixed-width fields) | `Shuffle` (ByteShuffle) | Groups identical significance bytes into runs |
| Sparse bits, boolean masks, bitfields | `BitShuffle` | Bit-level transpose aggregates identical bits |
| Floating-point with excess precision | `TruncPrecision` (lossy) | Zeroes least-significant mantissa bits |
| High entropy / unstructured | `None` | Raw compression is optimal |

### Tuning parameters

- `CompressionMode::Seekable` level: recommend 1 (fast) for seekable; higher levels increase CPU for marginal ratio gains
- `ChunkReadCache` max 4 entries/shard, 16 shards — bounded to avoid unbounded memory growth
- `DecodedBlobCache` 32 MiB total cap, 16 MiB/entry — tuned for typical non-seekable compressed file sizes
- Worker pool: `num_cpus - 1` clamped to 1..15 — avoids oversubscription on many-core systems

## Extension points

- **Custom filters**: `FilterPipeline` is extensible via `FilterType` enum; add new variants and SIMD implementations in `filters.rs`
- **Alternative codecs**: `blosc2_compress`/`blosc2_decompress` ([`src/filters.rs#L72-L95`]) provide native C-Blosc2 integration when the `blosc2` feature is enabled
- **Dictionary registry**: `ZstdDictRegistry` is a standalone component; can be shared across mounts or persisted for cross-session dictionary reuse
- **Worker pool**: `par_for_index` is a general-purpose parallel-for; usable by any crate needing scoped parallelism without Rayon dependency

## Failure modes and invariants

| Scenario | Behavior |
|----------|----------|
| Missing dictionary on read | `DiskManagerError::MissingDictionary { dict_id }` — fail fast, no silent corruption |
| Compressed chunk larger than raw | Anti-inflation fallback: stores as `FLAG_RAW` (uncompressed) |
| Zstd frame corruption | `DecryptionFailed` or `Io` error — decompression validates frame integrity |
| Worker panic during `par_for_index` | `panicked` flag set; remaining work items skipped; first error propagated |
| Cache memory pressure | LRU eviction per shard; global cap enforced by stealing from peer shards |
| Dictionary registry full | `register` returns `InvalidInput` error (max 64 dictionaries) |
| Incompatible `incompat_flags` on mount | `DiskManagerError::IncompatibleFeatures` — prevents silent data loss |

## Related pages

- [Encryption Architecture](../architecture/encryption.md) — encryption pipeline ordering, per-file nonce, AAD construction
- [Storage Engines](../architecture/storage_engines.md) — `Mmap` vs `FileIo` backends, durability modes, block allocation
- [Compression Workflows](../workflows/compression_workflows.md) — end-to-end write/read flows, benchmarking methodology
