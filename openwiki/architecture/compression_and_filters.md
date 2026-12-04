---
type: architecture
title: Compression & Pre-Compression Filters
description: Seekable 64 KiB chunked compression (Zstd), SIMD pre-filters (Delta, Shuffle, BitShuffle, TruncPrecision), ZstdContextPool with persistent scoped worker pool, DecodedBlobCache and ChunkReadCache for read acceleration, and cache invalidation across write/truncate/defrag.
tags: [compression, zstd, filters, blosc2, entropy, cow, zero-copy, seekable-64k, caching, thread-pool, simd]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
---

## Responsibility and ownership

The write, read, and filter pipeline live across several modules:

- `write_data_with_filters` ([`src/disk.rs#L4322-L4728`]) orchestrates the full staging sequence — pre-compression filter → zstd compression → encryption.
- `filters.rs` ([`src/filters.rs`]) provides the filter primitives, `FilterConfig` stored on the inode, the native C-Blosc2 wrapper, and entropy analysis.
- `disk/chunked.rs` ([`src/disk/chunked.rs`]) implements the seekable 64KB chunked fast path (random reads/writes, COW extent swap).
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

`apply_filters_cow` ([`src/filters.rs#L1116-L1124`]) returns a `Cow<[u8]>`: `Cow::Borrowed(data)` (zero allocation) when the filter is inactive or the typesize is not one of {1, 2, 4, 8}, and `Cow::Owned` only when a pipeline actually runs. On the common unfiltered/unencrypted path this eliminates every intermediate buffer copy — reported as up to ~28,500x speedup on 1MB payloads — and lets the uncompressed bytes flow straight into the write. `unapply_filters_cow` mirrors the same strategy on the read path ([`src/filters.rs#L1129-L1137`]).

## Compression pipeline flow diagram

```mermaid
flowchart TB
    subgraph WritePath["Write Pipeline (file_offset == 0)"]
        A["Raw Payload"] --> B["apply_filters_cow<br/>(FilterConfig → FilterPipeline)"]
        B --> C{"CompressionMode"}
        C -->|Always/Auto/Stream| D["zstd_pool::compress_frame<br/>(thread-local CCtx)"]
        C -->|Seekable| E["write_chunked_64k_pipeline<br/>(64KB chunks)"]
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
        L -->|Seekable 64K| N["read_at_chunked_64k<br/>(single chunk decode)"]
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

    WritePath -.-> ZstdPool
    ReadPath -.-> ZstdPool
```

## Filter pipeline (pre-compression)

`FilterConfig` ([`src/filters.rs#L668-L685`]) stores four independent boolean toggles (`delta`, `shuffle`, `bitshuffle`, `trunc_precision`) and a `typesize ∈ {1,2,4,8}` that applies to the whole pipeline. The pipeline applies in fixed order:

1. **Delta** — per-element wrapping subtraction of the previous element (`x[i] - x[i-1]`). Effective on monotonic or slowly varying sequences (timestamps, counters).
2. **ByteShuffle** — deinterleaves bytes within each element (byte 0 of all elements, then byte 1, …). Improves compression of integer/floating-point arrays where high-order bytes are often constant or zero.
3. **BitShuffle** — transposes the 8×8 bit matrix of 8 elements of `typesize` bytes. Designed for C-Blosc2 compatibility; the implementation is bitwise-involutive (`transpose_8x8_u64(transpose_8x8_u64(x)) == x`).
4. **TruncPrecision** — masks low bits of float32/float64 mantissas to a configurable precision, trading exactness for entropy reduction. Also used for integer quantization.

On read the inverse filters run in reverse order: TruncPrecision (no-op, irreversible) → BitShuffle → ByteShuffle → Delta. `unapply_filters_cow` mirrors the same `Cow` staging strategy: returns borrowed when inactive, owned only when a pipeline ran.

### SIMD implementations

All hot paths have explicit SIMD fast paths under `#[cfg(all(not(kani), target_arch = "..."))]` with scalar fallbacks:

| Filter | AArch64 (NEON) | x86_64 (SSE2/AVX2) | Scalar fallback |
|--------|----------------|---------------------|-----------------|
| ByteShuffle (encode) | `vld4q_u8` / `vst1q_u8` | `_mm_loadu_si128` + deinterleave | byte-wise copy |
| ByteShuffle (decode) | `vld1q_u8` / `vst2q_u8` | `_mm_loadu_si128` + interleave | byte-wise copy |
| BitShuffle | `vld4q_u8` + `vuzp1q_u8` / `vuzp2q_u8` | `_mm_loadu_si128` + SSE2 deinterleave | bitwise transpose 8×8 |
| BitShuffle decode | `vld1q_u8` + `vzip1q_u8` / `vzip2q_u8` | `_mm_loadu_si128` + SSE2 interleave | bitwise transpose 8×8 |
| TruncPrecision (f32) | `vandq_u32` mask | `_mm_and_si128` mask | per-element mask |
| TruncPrecision (f64) | `vandq_u64` mask | `_mm_and_si128` mask | per-element mask |

### Kani bijectivity proofs

The filter family is validated by Kani formal proofs under `#[cfg(kani)]` ([`src/filters.rs#L1757-L1848`]):
- `proof_delta_roundtrip_u32`
- `proof_shuffle_roundtrip` (typesize 2 and 4)
- `proof_full_pipeline_roundtrip` (Delta+Shuffle)
- `proof_delta_wrapping_extremes` (u8 wrapping behavior)
- `proof_delta_only_roundtrip`
- `proof_shuffle_only_roundtrip`
- `proof_bitshuffle_roundtrip`
- `proof_bitshuffle_8byte_roundtrip`
- `proof_transpose_8x8_u64_involution` (proves BitShuffle is a strict mathematical involution)
- `proof_delta_roundtrip_u16`, `proof_delta_roundtrip_u64`
- `proof_trunc_precision_zero_bits_identity`
- `proof_delta_zero_typesize_panic_free`
- `proof_delta_arbitrary_typesize_panic_free`
- `proof_pipeline_composite` (Delta + ByteShuffle pipeline)
- `proof_unaligned_tail_roundtrip`

These prove bijectivity of encode/decode for all active filter combinations, guarding against regressions when SIMD paths are updated.

## CompressionMode and the Auto threshold

`CompressionMode` ([`src/disk.rs#L66-L78`]):

- **Always** — forces Zstd level 0 compression.
- **Never** — disables compression entirely.
- **Auto** (default) — compresses *only* when the filtered data is ≥ 8192 bytes, and keeps the compressed result *only if* it is strictly smaller than the working data. This avoids negative compression on incompressible payloads.
- **Stream { level }** — full-file single-frame Zstd with explicit level.
- **Seekable { chunk_size, level }** — fixed 64KB chunked Zstd frames with per-chunk metadata enabling O(1) random access.

When `CompressionMode::Seekable` is chosen, the file is marked with `INODE_FLAG_SEEKABLE_64K` and uses the chunked fast path ([`src/disk/chunked.rs`]). For non-seekable modes, the whole payload is a single Zstd frame (optionally multi-frame when appending) stored in the inode's direct/indirect blocks.

## Zstd context pooling (zstd_pool.rs)

Creating a `CCtx`/`DCtx` allocates hundreds of kilobytes of internal tables. `zstd_pool.rs` eliminates this overhead on hot paths ([`src/zstd_pool.rs#L1-L100`], [`src/zstd_pool.rs#L101-L218`]):

- **Thread-local single-frame contexts** — each thread keeps one `Compressor` per compression level (max 32 levels) and one `Decompressor` in thread-local storage. On thread exit (or explicit `release_pooled_contexts()`) the contexts are returned to a global pool capped at 32 per level for compressors and 32 total for decompressors.
- **Dedicated TLS slots** — separate thread-local slots for dictionary compression (`DICT_COMPRESSOR`), dictionary decompression (`DICT_DECOMPRESSOR`), fast non-dict `Vec<u8>` decompression (`FAST_VEC_DECOMPRESSOR`), and streaming multi-frame decompression (`STREAM_DECOMPRESSOR` with 64 KiB scratch buffer and dictionary fingerprint tracking).
- **Global pool** — `Mutex<HashMap<i32, Vec<Compressor>>>` and `Mutex<Vec<Decompressor>>` with bounded capacity; excess contexts are dropped.

Public API:
- `compress_frame(data, level)` — single-frame compression using pooled CCtx.
- `compress_frame_with_cdict(data, cdict)` — dictionary compression with dedicated TLS CCtx.
- `decompress_frame_into(source, destination)` — single-frame decompression into caller buffer using pooled DCtx.
- `decompress_frame_into_with_ddict`, `decompress_frame_to_vec`, `decompress_frame_to_vec_with_ddict` — variants that write into unzeroed `Vec<u8>` (eliminating `memset(0)`).
- `decompress_frame_streaming_append(frame, dict, out, max_total_bytes)` — concatenated multi-frame streaming with dictionary state caching.

## Persistent scoped worker pool (par_for_index)

A process-wide persistent worker pool is created on first use ([`src/zstd_pool.rs#L425-L550`]):

- **Thread count** — `num_cpus - 1`, clamped to 1..15.
- **Thread naming** — `oifs-chunk-w{N}` for observability.
- **Synchronization** — workers park on a `Condvar` (`wake_cv`). Each dispatch increments a `generation` counter so no `pthread_create` churn occurs; workers only wake when `generation` changes and `workers_to_claim > 0`.
- **Work distribution** — dynamic work-stealing via atomic `next` index on a `SharedTask`. The calling thread participates inline immediately while workers wake up (no oversubscription).
- **Fallback** — when `total <= 1`, the pool lock is contended (`try_lock` fails), or `active_workers == 0`, execution falls back to sequential inline on the caller thread.
- **Panic handling** — a `panicked` atomic propagates the first worker panic; `WaitGuard` joins all workers and re-panics on the caller.
- **Kani liveness proof** — `kani_worker_pool_exact_wakeup_liveness` proves that `workers_to_wake` never exceeds `num_workers` or `total - 1`, skips waking when `total <= 1`, and guarantees sufficient worker reachability for exact-count `notify_one` wakeups to never deadlock.

Used by:
- `read_chunked_64k_internal` and `read_at_chunked_64k` ([`src/disk/chunked.rs#L661-L780`], [`src/disk/chunked.rs#L850-L950`]) — parallel multi-chunk decode for reads ≥ 3 chunks (192 KiB).
- `recommend_filters` ([`src/filters.rs#L1557-L1750`]) — parallel candidate simulation across 13 filter configurations.
- Defragmentation round moves ([`src/disk/maintenance.rs#L1400-L1600`]) — parallel extent relocation.

## Read acceleration caches

Two bounded caches in `disk/caches.rs` avoid full-file decode cliffs:

### DecodedBlobCache (non-seekable files)

- **Purpose** — caches whole-file decoded payloads (decrypted, decompressed, unfiltered) for files stored as a single transformed blob (compressed/encrypted/filtered).
- **Capacity** — 16 shards, max 2 entries per shard (32 total), 16 MiB per entry, 32 MiB global cap.
- **Key** — `(inode_id, size, compressed_size, first_block, nonce)` — any metadata mutation invalidates.
- **Fast bypass** — `entry_count` atomic allows non-chunked workloads to pay a single atomic load on invalidation.
- **Eviction** — LRU within shard; global cap enforced by draining peer shards FIFO without holding two shard locks.
- **Used by** — `read_at_with_inode` for non-seekable files to avoid $O(\text{calls} \times \text{file\_size})$ full-file decode.

### ChunkReadCache (seekable 64K files)

- **Purpose** — caches individual 64KB chunk decompressions for random-access seekable files.
- **Capacity** — 16 shards, max 4 entries per shard (64 total). Keyed by `(inode_id, chunk_idx, raw_entry, valid_len)` — the `raw_entry` includes block pointer, flags, and compressed length, so any chunk mutation invalidates.
- **Sub-chunk reads** — `copy_slice_if_hit` serves partial chunk reads directly under shared `RwLock` read guard, copying only the requested slice.
- **Prefetch** — `read_at_chunked_64k` detects sequential access patterns and triggers parallel prefetch of up to 4 subsequent chunks via `par_for_index` ([`src/disk/chunked.rs#L850-L950`]).
- **Used by** — `read_single_chunk_into` (checked first) and `read_at_chunked_64k` for random-access reads.

Both caches use `CachePadded<RwLock<VecDeque<...>>>` shards with `CachePadded<AtomicUsize>` entry counters to minimize cache-line ping-ponging.

## Cache invalidation across operations

`invalidate_payload_caches(inode_id)` ([`src/disk.rs#L805-L810`]) clears both `DecodedBlobCache` and `ChunkReadCache` for a given inode. `clear_payload_caches()` clears all entries globally. Invalidation is triggered at:

| Operation | Location | Invalidation call |
|-----------|----------|-------------------|
| Chunked write (journaled path) | [`src/disk/chunked.rs#L1660`] | `guard.invalidate_payload_caches(inode_id)` after `apply_journal_ops` |
| Chunked write (legacy in-place) | [`src/disk/chunked.rs#L1986`], [`src/disk/chunked.rs#L2120`], [`src/disk/chunked.rs#L2172`], [`src/disk/chunked.rs#L2201`], [`src/disk/chunked.rs#L2211`], [`src/disk/chunked.rs#L2405`], [`src/disk/chunked.rs#L2570`] | `guard.invalidate_payload_caches(inode_id)` after metadata commit |
| Truncate | [`src/disk.rs#L5841`] | `invalidate_payload_caches(inode_id)` |
| Delete (journal replay) | [`src/disk.rs#L2783`] | `invalidate_payload_caches(inode_id)` during replay |
| Migrate v1→v2 | [`src/disk/maintenance.rs#L113`] | `guard.clear_payload_caches()` after superblock persist |
| Defrag safe mode | [`src/disk/maintenance.rs#L791`], [`src/disk/maintenance.rs#L1791`] | `guard.clear_payload_caches()` after atomic swap reload |
| Defrag in-place | [`src/disk/maintenance.rs#L910`] | `guard.clear_payload_caches()` in `remap_dir_cache_and_clear_payloads` |
| Resize | [`src/disk/resize.rs#L1322`] | `guard.clear_payload_caches()` |

The `raw_entry` in `ChunkReadCache` and the `(size, compressed_size, first_block, nonce)` tuple in `DecodedBlobCache` ensure that any metadata mutation (block pointer change, compression size change, encryption nonce rotation) naturally misses the cache.

## Append fast path vs. read-modify-recompress

When appending at EOF (`file_offset == inode.size`) to an unencrypted, unfiltered, non-seekable file, `may_append_zstd_frame` ([`src/disk.rs#L1085-L1110`]) permits a Zstd multi-frame append:

- Writes a new independent Zstd frame at the physical end of the stream using `compress_frame` (pooled CCtx).
- Logical size grows by the *uncompressed* bytes; physical stream grows by the frame length.
- If frame overhead exceeds `size + size/4 + 4096`, the file is rewritten as a single frame instead.

All other cases (encrypted, random offset, active filters, seekable format) fall back to the read-modify-recompress path: decode the full existing payload, splice the new data at the target offset, then run the full filter→compress→encrypt pipeline from offset 0.

## Filter recommendation CLI

`recommend_filters` ([`src/filters.rs#L1557-L1750`]) evaluates 13 candidate pipelines (raw, 4× Delta, 3× Shuffle, 3× BitShuffle, 3× Delta+Shuffle) using:

- **Entropy analysis** — Shannon entropy on full data or multi-window sample (head/mid/tail 64 KB each for files > 256 KB).
- **Actual Zstd size** — `compress_frame` at level 0 on filtered data, scaled back to full size if sampled.
- **Parallel evaluation** — uses `par_for_index` on the persistent worker pool with thread-local Zstd contexts.

Returns a `FilterRecommendation` with the smallest compressed size, backing the `FilterAnalyze` CLI command (`src/bin/oifs.rs#L683`, `#L818`).

## Configuration and operations

- **CompressionMode** — set per-write via `DiskManager::write_data_with_filters` or per-mount via superblock default.
- **FilterConfig** — stored on inode; changed by rewriting the file with a new config (full overwrite path).
- **Seekable 64K** — enabled by `CompressionMode::Seekable`; converts file to chunked format on first write.
- **Cache sizing** — `DecodedBlobCache`: 32 MiB / 16 MiB per entry; `ChunkReadCache`: 64 entries max (no byte cap). Adjust by modifying `MAX_TOTAL_BYTES`, `MAX_ENTRY_BYTES`, `MAX_ENTRIES_PER_SHARD`, `MAX_PER_SHARD` in `disk/caches.rs`.
- **Worker pool size** — hardcoded clamp 1..15; change `workers_to_wake` logic or pool initialization in `zstd_pool.rs` if needed.

## Failure semantics and invariants

- **Filter bijectivity** — Kani proofs guarantee round-trip for all filter combinations; SIMD paths share the same scalar logic for tail handling.
- **Zstd frame validity** — `compress_frame` output is byte-compatible with `zstd::stream::encode_all`; concatenated frames are valid Zstd streams.
- **Cache coherence** — `invalidate_payload_caches` called under the same lock that mutates inode metadata; no stale read can observe committed metadata with stale cache data.
- **Worker pool liveness** — Kani proof ensures exact-count wakeups never deadlock; `WaitGuard` guarantees all workers finish before `par_for_index` returns.
- **Defrag safety** — safe mode writes to a new file, atomically swaps, then reloads with full cache clear; in-place mode clears caches after metadata remap.

## Related documentation

- [Defragmentation](../architecture/defragmentation.md) — defrag interaction with caches and chunked format
- [Disk Manager & Persistence](../architecture/disk_manager_and_persistence.md) — inode layout, journal, and write paths
- [Encryption](../architecture/encryption.md) — XChaCha20-Poly1305 and per-chunk AEAD
- [Compression Workflows](../workflows/compression_workflows.md) — end-to-end write/read sequences
