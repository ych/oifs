---
type: architecture
title: Compression & Pre-Compression Filters
description: Seekable 64 KiB chunked compression (Zstd), ZstdContextPool with persistent scoped worker pool, SIMD pre-compression filters (Delta, ByteShuffle, BitShuffle, TruncPrecision), filter recommendation CLI, and two read-acceleration caches (ChunkReadCache for seekable chunks, DecodedBlobCache for whole-file blobs).
tags: [compression, zstd, filters, blosc2, entropy, cow, zero-copy, seekable-64k, caching, thread-pool, simd]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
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
1. Reads a host file from the local filesystem
2. Runs `recommend_filters` on its contents
3. Prints a human-readable table (or JSON with `--json`) showing:
   - Baseline raw Zstd entropy and compressed size
   - Each candidate pipeline's entropy, compressed size, compression ratio, and space savings %
   - The recommended pipeline marked with `[*RECOMMENDED*]`
   - A rationale explaining *why* that filter was chosen
   - Equivalent Blosc2 filter constants for portability
   - The exact `oifs put` command to import with the recommended filter

Example output:
```
=== OIFS Filter Recommendation Report for "data.bin" ===
Original Size:        1048576 bytes
Baseline Zstd Size:   524288 bytes (Entropy: 4.213 bits/byte)

Filter Pipeline              Entropy   Zstd Size    Ratio   Savings
--------------------------------------------------------------------------------
None (Raw Zstd)              4.213        524288    2.00x     50.0%
Delta (typesize=8, u64)      3.102        312451    3.36x     70.2% [*RECOMMENDED*]
Shuffle (typesize=8, u64)    3.891        412102    2.54x     60.7%
...
Recommendation Rationale: Data displays strong linear/temporal correlation; first-order delta collapses dynamic range, shrinking entropy.
Recommended Blosc2 Filter(s): ["blosc2::Filter::Delta", "blosc2::Filter::ByteShuffle"]
Command to import with recommended filter:
  oifs -i <image.img> put "data.bin" --filter both --typesize 8
```

Automatic filter selection can be triggered at write time by passing `FilterConfig::auto()` (not yet exposed in CLI) or by using the `--filter auto` flag which runs `recommend_filters` on the input data before writing.

## ZstdContextPool and persistent scoped worker pool

### Thread-local context pooling

`zstd_pool.rs` ([`src/zstd_pool.rs`]) maintains per-thread caches of Zstd `CCtx`/`DCtx` objects to eliminate per-call allocation overhead on hot paths (one frame per append, one frame per 64 KiB chunk):

- **Compressors**: one per compression level in thread-local `HashMap<i32, Compressor>`. On thread exit, contexts return to a global pool capped at **32 per level** (`MAX_GLOBAL_COMPRESSORS_PER_LEVEL`).
- **Decompressor**: single pooled `Decompressor` per thread, returned to a global pool capped at **32 total** (`MAX_GLOBAL_DECOMPRESSORS`).
- **Dictionary contexts**: dedicated thread-local `CCtx`/`DCtx` for `CDict`/`DDict` so dictionary state never leaks into non-dict calls.
- **Streaming decoder**: thread-local `DCtx` + 64 KiB scratch buffer + loaded dictionary fingerprint for concatenated multi-frame Zstd streams; reloads dictionary only when `dict_id` or content hash changes.

All context acquisition uses `zstd::bulk::Compressor/Decompressor` (single-frame API) for minimum overhead. `compress_frame`, `decompress_frame_into`, `decompress_frame_to_vec` are the primary entry points.

### ZstdDictRegistry

Thread-safe registry of trained Zstd dictionaries keyed by non-zero 32-bit `dict_id`:
- Stores raw bytes, `DDict` (decompression), and per-level `CDict` (compression).
- Lock-free mirrors: `default_dict_id_fast` (`AtomicU32`) and `registered_count` (`AtomicUsize`) for zero-lock empty checks.
- Caps: 64 raw dicts, 256 `CDict`s.
- `default_cdict(level)` returns a pooled `CDict` for the active default dictionary; constructs and caches on first use.
- `is_subset_of(other)` enables fast dictionary equivalence checks during image clone/migration.

### Persistent scoped worker pool

`zstd_pool::par_for_index(total, |idx| { ... })` ([`src/zstd_pool.rs#L736-L850`]) runs a parallel loop over `0..total` using a **persistent pool of background threads** (core count − 1, clamped to 1..15):
- Threads are spawned once at first use, named `oifs-chunk-w{idx}`, and park on a `Condvar`.
- The calling thread **always participates inline**; `workers_to_wake(total, num_workers)` computes the exact number of additional workers to wake (`min(total − 1, num_workers)`), eliminating thundering-herd wakeups on small workloads.
- Work distribution is a single `AtomicUsize` `next` counter; each worker claims indices via `fetch_add(1)`.
- Panic propagation: a shared `AtomicBool` `panicked` stops all workers; the caller re-throws on join.
- Zero external dependencies (no `rayon`, `crossbeam`, etc.) — pure `std` synchronization.

Primary call sites:
- `read_chunked_64k_internal` (multi-chunk parallel read, `total_chunks >= 3`)
- `recommend_filters` (parallel candidate evaluation, 13 configurations)
- `write_chunked_64k_pipeline` (parallel chunk preparation)

## Seekable 64 KiB chunked format

Files written with `CompressionMode::Seekable { chunk_size: 65536, level }` (or the `INODE_FLAG_SEEKABLE_64K` inode flag) use a **fixed 64 KiB logical chunk size** with on-disk indexing for O(1) random access.

### On-disk layout

- **Chunks**: logical 64 KiB regions, each compressed independently into 1+ physical blocks (4 KiB each).
- **ChunkEntry** ([`src/inode.rs`]): 64-bit packed value storing `start_block` (40 bits), `block_count` (8 bits), `flags` (8 bits: RAW/COMPRESSED/ENCRYPTED), `compressed_len` (16 bits for compressed chunks).
- **Index tree**: same direct/single/double/triple indirect block layout as regular inodes, but indexed by *chunk index* instead of block index. Up to `DIRECT_BLOCKS` (10) chunks inline, then single/double/triple indirect blocks of block pointers.
- **Dictionary support**: optional per-file Zstd dictionary via `ZstdDictRegistry.default_cdict(level)`; dictionary ID is embedded in each chunk's frame header.

### Partial-write upgrade to Seekable 64K

`write_data` ([`src/disk.rs#L8901-L8960`]) transparently upgrades eligible files to the chunked format:
- **Encrypted partial upgrade**: non-seekable encrypted Format-v2+ files with partial writes (non-zero offset or short overwrite) upgrade to per-chunk AEAD, turning O(N²) whole-file decrypt+splice+re-encrypt into O(1) COW updates.
- **Compressed partial upgrade**: stream-compressed Format-v2+ files ≥ 128 KiB (2 chunks) with partial writes upgrade to Seekable 64K unless `CompressionMode::Never` is explicit.
- Both upgrades require no active filters (`filter_config.is_active() == false`).

### Chunk payload preparation

`prepare_chunk_payload` / `prepare_chunk_payload_with_batch` ([`src/disk/chunked.rs#L384-L470`]):
1. **Compress** (if enabled) via pooled `compress_frame` or `compress_frame_with_cdict`.
2. **Size check**: keep compressed only if post-AEAD size `< chunk_valid_len` and `≤ 65535`.
3. **Encrypt** (if key present) with XChaCha20-Poly1305; AAD binds `inode_id`, `chunk_idx`, `flags`, and encryption scheme.
4. **Output**: `(payload: Vec<u8>, flag: u8, comp_len: u16, blocks_needed: usize)`.

### Random read path

`read_single_chunk_into` ([`src/disk/chunked.rs#L473-L700`]) decodes a single chunk directly into a caller-provided buffer:
- Resolves `ChunkEntry` via the indirect block tree.
- Reads compressed/encrypted blocks contiguously (mmap slice or cached read).
- Decrypts → decompresses (with dictionary fallback via `frame_dict_id`) → copies into `dst`.
- Thread-local scratch buffers (`TL_CIPHER_SCRATCH`, `TL_DECOMP_SCRATCH`, `TL_IO_SCRATCH`) avoid per-call allocations; `WipeRefMutOnDrop` zeroes plaintext on drop.

`read_chunked_64k_internal` ([`src/disk/chunked.rs#L700-L800`]) reads the full file:
- For ≥3 chunks, dispatches parallel per-chunk decoding via `par_for_index` into disjoint slices of a pre-allocated output buffer.
- For <3 chunks, sequential loop (overhead of worker wakeup not worth it).

### Truncation and write variants

`truncate_chunked_64k` ([`src/disk/chunked.rs#L2180-L2350`]) handles growing/shrinking:
- **Growing**: zero-fills the tail chunk, prepares new payload, allocates new blocks, frees old, updates `compressed_size` incrementally.
- **Shrinking**: frees chunks beyond `new_size`, skips unallocated indirect subtrees to bound work, updates `compressed_size` via delta.

`write_chunked_64k_pipeline` ([`src/disk/chunked.rs#L1600-L1800`]) performs out-of-lock parallel chunk preparation, then acquires exclusive lock only for block allocation and inode commit.

## DecodedBlobCache and ChunkReadCache interaction

Two independent sharded caches in `DiskManagerInner` ([`src/disk/caches.rs`]) accelerate reads:

### ChunkReadCache (seekable files)
- **Key**: `(inode_id, chunk_idx, raw_entry, valid_len)` — includes physical `raw_entry` so cache auto-invalidates on COW block relocation.
- **Value**: `Arc<Vec<u8>>` of fully decompressed (and decrypted) 64 KiB chunk.
- **Sharding**: 16 shards, Fibonacci hash of `(inode_id, chunk_idx)`.
- **Capacity**: 4 entries per shard (LRU via `VecDeque`).
- **Fast bypass**: `entry_count` `AtomicUsize` — single atomic load on miss when empty.
- **Invalidation**: `invalidate_inode(inode_id)` scans all shards, removes matching entries, decrements `entry_count`.

### DecodedBlobCache (non-seekable compressed/encrypted files)
- **Key**: `(inode_id, size, compressed_size, first_block, nonce)` — binds to exact file content version.
- **Value**: `Arc<Vec<u8>>` of fully decoded file payload.
- **Sharding**: 16 shards, Fibonacci hash of `inode_id`.
- **Capacity**: 2 entries per shard, 16 MiB per entry, 32 MiB global budget (enforced cross-shard on insert).
- **Fast bypass**: `entry_count` + `total_bytes` atomics.
- **Invalidation**: `invalidate_inode(inode_id)` removes only the target inode's shard entries.

### Cache invalidation API (two distinct functions)

| Function | Scope | Called from |
|----------|-------|-------------|
| `invalidate_payload_caches(inode_id)` | Per-inode | All write paths (chunked writes in [`src/disk/chunked.rs#L1704`], [`src/disk/chunked.rs#L2030`], [`src/disk/chunked.rs#L2164`], [`src/disk/chunked.rs#L2216`], [`src/disk/chunked.rs#L2245`], [`src/disk/chunked.rs#L2255`], [`src/disk/chunked.rs#L2513`], [`src/disk/chunked.rs#L2725`]; legacy writes in [`src/disk.rs#L4743`], [`src/disk.rs#L5737`], [`src/disk.rs#L8959`], [`src/disk.rs#L9869`], [`src/disk.rs#L10620`]); truncate ([`src/disk/chunked.rs#L2275`], [`src/disk/chunked.rs#L2772`]); delete (journal replay [`src/disk.rs#L2783`]); batch/transfer ops |
| `clear_payload_caches()` | Global (all entries) | Migration v1→v2 ([`src/disk/maintenance.rs#L111`]); defrag safe mode ([`src/disk/maintenance.rs#L777`], [`src/disk/maintenance.rs#L895`]); in-place defrag ([`src/disk/maintenance.rs#L1918`]); resize ([`src/disk/resize.rs#L1422`]) |

Both functions clear **both** `ChunkReadCache` and `DecodedBlobCache` for their respective scope.

### Interaction with chunked reads

- Seekable chunked reads **first check `ChunkReadCache`** via `has_chunk` / `copy_slice_if_hit` before issuing I/O.
- Non-seekable (stream) compressed/encrypted reads **first check `DecodedBlobCache`** via `get(inode_id, inode)`; on miss, full-file decode occurs and result is inserted.
- The caches are **independent** — a file cannot be both seekable-chunked and non-seekable at the same time.
- COW block relocation on chunked writes changes `raw_entry` in the `ChunkReadCache` key, causing automatic cache miss and re-decode (no explicit invalidation needed for that chunk). Per-inode invalidation still runs on commit to clear any stale entries for other chunks.

## C-Blosc2 native wrapper (feature-gated)

When `blosc2` feature is enabled, `filters.rs` provides:
- `blosc2_compress(data, typesize, filters, codec, clevel)` — arbitrary C-Blosc2 filter pipeline + codec.
- `blosc2_decompress(compressed)` — frame decompression.

This enables direct compatibility with Blosc2 ecosystems and the filter recommendation's `blosc_equivalents` output.

## Extension points and configuration

| Knob | Location | Effect |
|------|----------|--------|
| `CompressionMode` enum | [`src/disk.rs#L66-L78`] | Select stream vs seekable vs auto vs never |
| `INODE_FLAG_SEEKABLE_64K` | [`src/inode.rs`] | Per-file seekable-chunked flag |
| `FilterConfig` on inode | [`src/filters.rs#L140`] | Pre-compression pipeline (delta/shuffle/bitshuffle + typesize) |
| Zstd dictionary | `ZstdDictRegistry::register` / `set_default` | Shared dictionary for chunked files |
| `DurabilityMode` | [`src/disk.rs`] | Sync behavior (affects cache flush ordering) |
| `OIFS_PASSWORD` / CLI flags | [`src/bin/oifs.rs`] | Encryption key derivation |

## Invariants and failure semantics

- **Filter reversibility**: Delta/Shuffle/BitShuffle are exact inverses; TruncPrecision is lossy (unapply = no-op).
- **Zero-copy guarantee**: `apply_filters_cow` / `unapply_filters_cow` return `Cow::Borrowed` when inactive or unsupported typesize.
- **Cache coherence**: `invalidate_payload_caches(inode_id)` is called **after** inode commit (under exclusive lock or in journal commit closure), guaranteeing no stale reads post-write.
- **Dictionary safety**: `frame_dict_id` checked at decompress time; missing dictionary → `MissingDictionary` error.
- **Worker pool panic**: any worker panic stops all workers; caller receives `PanicError` and pool remains usable for next call.
- **Compression upgrade**: once upgraded to Seekable 64K, the `INODE_FLAG_SEEKABLE_64K` flag persists; downgrades do not occur.

## Tests and verification

- `src/filters.rs`: Kani proofs for delta roundtrip (`proof_delta_roundtrip_u32`).
- `src/disk/chunked.rs`: `bugfix_repro_tests` module with storage trace verification for truncate sync ranges, COW extent swap, and partial write upgrades.
- `src/zstd_pool.rs`: `par_for_index` stress tests with panic propagation.
- `src/disk/caches.rs`: metrics snapshot/reset, shard isolation, eviction ordering.

## Related pages

- [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md) — overall DiskManager architecture, locking, journaling
- [Storage Engines](../architecture/storage_engines.md) — engine abstraction and format versions
- [Compression Workflows](../workflows/compression_workflows.md) — end-to-end write/read flows with diagrams
