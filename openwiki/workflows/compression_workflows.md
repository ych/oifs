---
type: "Reference"
title: "Compression Workflows"
description: "Guide for stream vs seekable 64 KiB chunked compression: when to use each, filter recommendation (filter-analyze), dictionary training, DecodedBlobCache tuning, and CLI flags (--compress, --chunked, --filter, --typesize, --dict)."
tags: ["compression", "zstd", "filters", "blosc2", "entropy", "seekable-64k", "cli", "performance", "numerical-data", "workflow"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-c4c0d1a8305275c15968c047
    resource: repo://src/bin/oifs.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-01ceb1b2a92015c2306721dc
    resource: repo://src/disk/chunked.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
  - id: openwiki-source-cf4646d1b98d2e5c392cf784
    resource: repo://src/zstd_pool.rs
  - id: openwiki-source-95790d7cf7011b1d80e862fd
    resource: repo://tests/compression_modes_test.rs
  - id: openwiki-source-403ff6f20e4743988c888cbe
    resource: repo://tests/seekable_chunked_test.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

# Compression Workflows

OIFS integrates **zstd** compression with **Blosc2-style pre-compression filters** to achieve optimal space savings for diverse data patterns. The system supports **five compression modes**, a **flexible filter pipeline**, a **persistent scoped worker pool** for parallel chunk (de)compression, and two **read-acceleration caches** (`DecodedBlobCache` for stream files, `ChunkReadCache` for seekable chunked files).

This guide covers:
- Compression mode selection and CLI usage
- Filter pipeline design and the `filter-analyze` recommendation tool
- Read-path cache interaction (`read_at` fast paths)
- Decision flowchart: file size + access pattern → compression mode + filters
- Numerical data patterns: delta, shuffle, bitshuffle for telemetry/ML
- Zstd level tuning and context pool sizing
- Compression + encryption interaction
- Zstd dictionary training and registration

---

## Compression Modes

Compression mode determines **when** and **how** zstd compression is applied during write operations. The mode is stored in the inode metadata and automatically honored on read.

| Mode | CLI Flag | Internal Variant | Behavior | Typical Use Case |
|------|----------|------------------|----------|------------------|
| **Auto** (default) | *(none)* | `Auto` | Compress only when filtered data ≥ 8 KiB **and** compressed result is strictly smaller. With a registered Zstd dictionary, threshold drops to 1 byte. | General-purpose cold/warm storage |
| **Always** | `--compress` | `Always` | Force zstd compression regardless of size or ratio (stream mode, level 0). | Archival / cold storage where CPU is available |
| **Never** | `--no-compress` | `Never` | Store raw bytes; filters still run but output is kept uncompressed. | High-entropy data (already compressed, encrypted) or latency-critical writes |
| **Stream** | *(API only)* | `Stream { level }` | Full-file stream compression with explicit Zstd level (1–22). | Tuned compression for known data profiles |
| **Seekable 64K** | `--chunked` / `--seekable` / `--chunked-64k` | `Seekable { chunk_size: 65536, level }` | Fixed 64 KiB logical chunks, each independently compressed/encrypted with COW extent swap. | Random-access large files (databases, VM images, scientific arrays) |

### Mode Selection Flowchart

```mermaid
flowchart TD
    Start["New file to import"] --> Q1{"Random access<br/>required?"}
    Q1 -- Yes --> Q2{"File size<br/>> 128 KiB?"}
    Q2 -- Yes --> M1["Seekable 64K<br/>(--chunked)"]
    Q2 -- No --> M2["Auto / Stream<br/>(--compress or default)"]
    Q1 -- No --> Q3{"Data already<br/>high-entropy?"}
    Q3 -- Yes --> M3["Never<br/>(--no-compress)"]
    Q3 -- No --> Q4{"Small files<br/>< 8 KiB<br/>or latency-critical?"}
    Q4 -- Yes --> M4["Never or Auto"]
    Q4 -- No --> M5["Auto (default)<br/>or Always (--compress)"]

    M1 --> Detail1["Fixed 64 KiB chunks, COW extent swap,\nO(1) random read/write, parallel decode"]
    M2 --> Detail2["Full-file zstd frame, level 0 (Auto)\nor explicit level 1-22 (Stream API)"]
    M3 --> Detail3["Filters only, raw storage,\nzero compression CPU"]
    M4 --> Detail4["Auto skips < 8 KiB;\nNever skips always"]
    M5 --> Detail5["Auto: keep if smaller;\nAlways: force compress"]
```

### Auto Mode Threshold

The 8 KiB threshold is evaluated **after** filters run. If the filtered payload is < 8 KiB, or if zstd does not shrink it, the file is stored as `FLAG_RAW` (uncompressed). This avoids negative compression overhead on small or incompressible data.

When a Zstd dictionary is registered, the threshold is lowered to 1 byte (since dictionary compression can benefit even tiny payloads).

**Source**: [`src/disk.rs` lines 7360–7375](repo://src/disk.rs#L7360-L7375) — `should_compress_payload` evaluates `CompressionMode::Auto` with the 8 KiB post-filter check (or 1 byte with dictionary).

---

## Pre-compression Filters

Before zstd compression, data can be processed through a **filter pipeline** to increase compressibility. Filters are **lossless** (except `TruncPrecision`) and are recorded in the inode so the read path can reverse them automatically.

### Filter Types

| Filter | `FilterType` Variant | Best For | Notes |
|--------|----------------------|----------|-------|
| **Delta Encoding** | `Delta` | Sequential data, timestamps, sensor readings, monotonic sequences | Computes first-order differences per typed element (`typesize` ∈ {1,2,4,8}) |
| **Byte Shuffle** | `ByteShuffle` | Structured records / Array-of-Structures (AoS), integer/float data with limited range | Transposes bytes across adjacent elements (MSBs together, then next bytes, …) |
| **Bit Shuffle** | `BitShuffle` | Sparse bitmasks, boolean arrays, bitfields, binary data | 8×8 bit-matrix transposition per 64-bit word (symmetric Delta-Swap involution) |
| **Truncation Precision** | `TruncPrecision { prec_bits }` | Floating-point sensor data where controlled precision loss is acceptable | **Lossy**: zeros least-significant mantissa bits of f32/f64; inverse is identity |

### Filter Configuration

`FilterConfig` (stored compactly on the inode) specifies:
- `typesize`: element size in bytes (1, 2, 4, or 8) — required for shuffle/delta/bitshuffle
- `delta`: enable first-order delta encoding
- `shuffle`: enable byte shuffle
- `bitshuffle`: enable bit shuffle

Factory methods on `FilterConfig`:
- `FilterConfig::none()` — no filters
- `FilterConfig::numeric(typesize)` — Delta + ByteShuffle (standard numeric pipeline)
- `FilterConfig::delta_only(typesize)` — Delta only
- `FilterConfig::shuffle_only(typesize)` — ByteShuffle only
- `FilterConfig::bitshuffle_only(typesize)` — BitShuffle only
- `FilterConfig::custom(typesize, delta, shuffle)` — arbitrary combination

`FilterConfig::to_pipeline()` expands to a `FilterPipeline` (ordered `Vec<FilterType>`), which is the runtime representation used by `apply()` / `unapply()`.

### Filter Pipeline Order

Filters apply in this fixed sequence on the **forward** (compression) path:
1. **Delta** (if enabled)
2. **ByteShuffle** (if enabled)
3. **BitShuffle** (if enabled)
4. **TruncPrecision** (if configured)

On the **reverse** (decompression) path, they run in reverse order, with `TruncPrecision` as a no-op (lossy).

### SIMD Acceleration

All hot filter paths use architecture-specific SIMD when available, with a portable fallback:

| Filter | x86_64 (SSE2) | AArch64 (NEON) | Portable |
|--------|---------------|----------------|----------|
| `delta_encode_inplace` / `delta_decode_inplace` | ✅ 128-bit vectorized, backwards-scan for encode; tree-scan prefix-sum for decode | ✅ 128-bit NEON, same algorithms | ✅ scalar LE fallback |
| `shuffle_encode` / `shuffle_decode` | ✅ `_mm_loadu_si128` + deinterleave via `sse2_deinterleave_u16_bytes` (2/4/8-byte types) | ✅ `vld2q/vld4q_u8` (2/4-byte) and `vld4q`+`vuzp1q/2q` (8-byte) | ✅ scalar byte transpose |
| `transpose_bit_blocks_inplace` (BitShuffle core) | ✅ branchless Delta-Swap on `u64` | ✅ same branchless Delta-Swap | ✅ same (pure integer ops) |

**Key implementations**:
- **Delta decode** uses a **tree-scan prefix sum** (SSE2 `_mm_add_epi*` + shuffle; NEON `vaddq` + `vextq`) achieving O(1) carry propagation per 128B block.
- **ByteShuffle** uses deinterleave (encode) / interleave (decode) with architecture-native shuffle instructions.
- **BitShuffle** uses the symmetric 8×8 Delta-Swap involution (`transpose_8x8_u64`) — applying it twice restores original data, so encode/decode share the same primitive.

**Source**: [`src/filters.rs` lines 316–600](repo://src/filters.rs#L316-L600) for SIMD macros and algorithms.

### TruncPrecision (Lossy)

`TruncPrecision { prec_bits }` zeros the least-significant mantissa bits of f32 (23-bit mantissa) or f64 (52-bit mantissa). The forward filter is `trunc_precision_encode_inplace`; the reverse filter is **identity** (information is permanently lost). Use `prec_bits` ≤ 23 for f32, ≤ 52 for f64.

---

## Filter Analysis & Recommendation (`filter-analyze`)

The CLI subcommand `oifs filter-analyze <file>` runs an automated recommendation engine that evaluates filter configurations against the input data.

### Algorithm

1. **Sampling**: For files ≤ 256 KiB, the entire file is evaluated. For larger files, three 64 KiB windows are sampled (head, middle, tail), each 8-byte aligned for filter integrity.
2. **Candidates**: 13 configurations are tested in parallel via the persistent worker pool:
   - Delta only: typesize 1, 2, 4, 8
   - Shuffle only: typesize 2, 4, 8
   - BitShuffle only: typesize 2, 4, 8
   - Delta+Shuffle (numeric): typesize 2, 4, 8
   - Baseline: no filters (raw zstd level 0)
3. **Metrics**: For each candidate, compute Shannon entropy (bits/byte) and zstd level 0 compressed size. Scale sampled results back to full file size.
4. **Selection**: Pick the configuration with the **smallest projected compressed size**.
5. **Output**: Human-readable table + rationale + Blosc2 filter equivalents + exact `oifs put` command.

### Rationale Heuristics

| Best Config | Rationale |
|-------------|-----------|
| Delta enabled | "Data displays strong linear/temporal correlation; first-order delta collapses dynamic range, shrinking entropy." |
| BitShuffle enabled | "Data displays sparse bits, boolean masks, or low entropy per bit; bit-level shuffle aggregates identical bits." |
| Shuffle only | "Data displays structured record alignment (AoS); byte shuffle groups identical significance bytes into contiguous runs." |
| None | "Data appears high-entropy or unstructured; raw compression without pre-filtering is optimal." |

### Blosc2 Equivalents

The tool emits equivalent `blosc2::Filter` values for cross-tool compatibility:
- `Delta` → `blosc2::Filter::Delta`
- `ByteShuffle` → `blosc2::Filter::ByteShuffle`
- `BitShuffle` → `blosc2::Filter::BitShuffle`

**Source**: [`src/filters.rs` lines 1197–1350](repo://src/filters.rs#L1197-L1350) — `recommend_filters` implementation; [`src/bin/oifs.rs` lines 1072–1150](repo://src/bin/oifs.rs#L1072-L1150) — CLI handler.

---

## Seekable 64K Chunked Mode

`--chunked` / `--seekable` / `--chunked-64k` enables **fixed 64 KiB logical chunks**, each independently compressed, encrypted, and addressed via a packed `ChunkEntry` in the inode's block pointer array.

### Write Pipeline (3-Stage, Out-of-Lock Parallelism)

```mermaid
flowchart TD
    A["write_chunked_64k()"] --> B["Stage 1: Read Lock<br/>(prepare_chunked_64k_stage1)"]
    B --> C1["Inspect inode, resolve chunk range"]
    C1 --> C2["For each affected chunk:<br/>- Borrow full-chunk slices (Cow::Borrowed)<br/>- For RMW chunks: read old data, apply patch<br/>- Build `uncompressed_chunks: Vec<(idx, Cow<[u8]>, valid_len)>`"]
    C2 --> D["Stage 2: Zero Locks<br/>(prepare_chunk_payload_with_batch)"]
    D --> E1["Parallel over chunks via `zstd_pool::par_for_index`<br/>- Zstd compress (pooled CCtx/CDict)<br/>- XChaCha20Poly1305 encrypt (batched nonces if available)<br/>- Anti-inflation check: keep compressed+encrypted only if smaller than plaintext + 40B overhead AND ≤ 65535"]
    E1 --> F["Stage 3: Write Lock<br/>(commit_prepared_chunked_write)"]
    F --> G1["Validate inode generation unchanged"]
    G1 --> G2["Allocate blocks via AllocSim, emit WAL ops"]
    G2 --> G3["Write chunk payloads (single contiguous write per chunk)"]
    G3 --> G4["Install ChunkEntry pointers, update inode size/flags"]
```

### Chunk Entry Format

Each 64 KiB chunk maps to one logical block pointer (`ChunkEntry`), a `u64` packing:
- `start_block`: 48 bits (block index in data area)
- `block_count`: 8 bits (1–255 blocks per chunk)
- `compressed_len`: 16 bits (0 = raw/full, 1–65535 = compressed+encrypted payload length)
- Flags: `FLAG_COMPRESSED` (bit 48), `FLAG_RAW` (bit 49)

### Read Path (`read_at_chunked_64k`)

- Resolves chunk indices for the requested byte range.
- For each chunk: checks `ChunkReadCache` (16-shard lock-free, keyed by `(inode_id, chunk_idx, raw_entry, valid_len)`).
- On miss: reads compressed/encrypted blocks → decrypts (thread-local scratch with wipe-on-drop) → decompresses (pooled DCtx/DDict) → caches result → copies requested slice.
- Cross-chunk reads iterate sequentially; cache hits on adjacent chunks are common.
- Parallel fast path for reads ≥ 192 KiB spanning ≥ 3 chunks via `zstd_pool::par_for_index`.

### COW Extent Swap on Partial Overwrites

When a write touches only part of a chunk:
1. Stage 1 reads the existing chunk (via cache or direct read) into a new owned buffer.
2. Applies the write patch into that buffer.
3. Stage 2 recompresses/re-encrypts the **entire chunk**.
4. Stage 3 allocates new blocks for the new payload, frees old blocks atomically in the same WAL transaction.

This preserves O(1) random write semantics while maintaining per-chunk compression/encryption independence.

### Concurrency

- `zstd_pool::par_for_index` dispatches to a **persistent scoped worker pool** (thread count = `num_cpus::get()`), reusing thread-local Zstd contexts and scratch buffers across calls.
- Batch AEAD (`PrecomputedBatchAead`) derives per-chunk nonces from a single seed, avoiding per-chunk RNG overhead.
- `ChunkReadCache` uses an `entry_count` atomic fast-bypass: non-chunked workloads pay a single atomic load on invalidation.

**Source**: [`src/disk/chunked.rs` lines 1000–1250](repo://src/disk/chunked.rs#L1000-L1250) (3-stage pipeline); [`src/disk/chunked.rs` lines 531–750](repo://src/disk/chunked.rs#L531-L750) (read path, decryption, decompression); [`src/zstd_pool.rs` lines 1–100](repo://src/zstd_pool.rs#L1-L100) (persistent worker pool).

---

## Compression + Encryption Interaction

The interaction differs between stream (whole-file) and chunked modes:

### Stream Files (Auto/Always/Stream/Never modes)

Order of operations on **write**:
1. Apply filter pipeline (`FilterConfig::apply`)
2. **If** `should_compress_payload(mode, len, has_dict)`:
   - Compress with zstd (level 0 for Auto/Always; explicit level for Stream/Seekable)
   - For Auto: keep compressed only if strictly smaller
3. **If** encryption enabled:
   - Encrypt with XChaCha20Poly1305 (or AES-256-GCM-SIV) using per-file nonce
   - AAD = inode metadata (inode_id, size, flags, etc.)

Order on **read** is the exact reverse: decrypt → decompress (if compressed flag set) → unapply filters.

### Seekable 64K Chunked Files

Each chunk is independent:
1. Apply filter pipeline (per-chunk, same `FilterConfig` from inode)
2. Compress with zstd (level from mode, default 1)
3. **Anti-inflation gate**: Only proceed to encryption if `compressed_len + 40 (nonce+tag) < chunk_valid_len` **and** `compressed_len + 40 ≤ 65535`.
4. Encrypt with XChaCha20Poly1305, AAD includes `inode_id`, `chunk_idx`, chunk flag (`FLAG_COMPRESSED` or `FLAG_RAW`), and encryption scheme version.
5. Store `[nonce(24) | ciphertext | tag(16)]` in data blocks.

On read: decrypt (verify AAD) → if `FLAG_COMPRESSED`, decompress → unapply filters.

### Critical Invariants

- **Filters run before encryption** (plaintext → filters → zstd → encrypt). This maximizes compression ratio since encryption produces high-entropy output.
- **Per-chunk AAD binds ciphertext to position**: Tampering with chunk order or replaying a chunk at a different index fails authentication.
- **COW extent swap is atomic**: Partial overwrite of a chunk allocates new blocks, writes new payload, then swaps the `ChunkEntry` pointer in a single WAL transaction. Old blocks are freed in the same transaction.
- **Decryption uses wipe-on-drop thread-local scratch** (`WipeRefMutOnDrop`) to scrub plaintext from worker thread memory without freeing buffer capacity.

**Source**: [`src/disk.rs` lines 7380–7440](repo://src/disk.rs#L7380-L7440) (stream path); [`src/disk/chunked.rs` lines 338–450](repo://src/disk/chunked.rs#L338-L450) (chunked `prepare_chunk_payload_with_batch`).

---

## Zstd Dictionary Support

Custom Zstd dictionaries can be trained from sample data and registered at mount time (`--dict file.zst`) or via the `Dict` CLI subcommand.

### Training

```bash
oifs -i img.img dict train --dir /logs --output logs.zst --max-size 112640 --max-samples 256
```

- Samples up to `max_samples` regular files from the specified directory tree.
- Concatenates file contents and trains a dictionary up to `max_size` bytes (256–16 MiB).
- Output is a standard Zstd dictionary with a non-zero `dict_id` header.

### Registration

- First `--dict` file becomes the **default compressor** for new writes.
- Additional dictionaries are available for decompression (looked up by `dict_id` in frame headers).
- Registration API: `ZstdDictRegistry::register(bytes) -> dict_id`, then `set_default(Some(dict_id))`.

### Pooling & Eviction

- **Raw dictionaries**: max 64 cached.
- **DDicts** (decompression): max 64, one per `dict_id`.
- **CDicts** (compression): max 256, keyed by `(dict_id, level)`.
- Eviction is LRU-like within each bucket when limits are exceeded.
- Thread-local single-frame contexts: one compressor (`CCtx`) per compression level; one shared decompressor (`DCtx`) for all levels; plus dedicated contexts for dictionary compression (`DICT_COMPRESSOR`), dictionary decompression (`DICT_DECOMPRESSOR`), zero-memset vector decompression (`FAST_VEC_DECOMPRESSOR`), and streaming decompression (`STREAM_DECOMPRESSOR` with 64 KiB scratch buffer and dictionary fingerprint caching).
- Global pools: up to 32 pooled compressors per level, 32 pooled decompressors total.
- Dictionary-aware contexts are kept separate to avoid dictionary leakage.

### Auto Mode Threshold

With a default dictionary registered, `should_compress_payload` returns `true` for any non-empty payload (threshold = 1 byte).

**Source**: [`src/zstd_pool.rs` lines 18–19](repo://src/zstd_pool.rs#L18-L19) (global context limits); [`src/zstd_pool.rs` lines 194–195](repo://src/zstd_pool.rs#L194-L195) (dictionary registry limits); [`src/zstd_pool.rs` lines 200–350](repo://src/zstd_pool.rs#L200-L350) (`ZstdDictRegistry` implementation).

---

## Read-Acceleration Caches

### ChunkReadCache (Seekable 64K Files)

- 16-shard lock-free cache keyed by `(inode_id, chunk_idx, raw_entry, valid_len)`.
- **Entry limit**: 4 per shard (64 total entries).
- **Eviction**: FIFO within shard; records metrics (hits/misses/evictions).
- **Fast bypass**: `entry_count` atomic — non-chunked workloads pay a single atomic load on invalidation.
- Used by `read_at_chunked_64k` and `read_single_chunk_into` for decompressed chunk payloads.

### DecodedBlobCache (Stream Files)

- 16-shard lock-free cache for full-file decoded payloads.
- Keyed by `DecodedBlobKey`: `(inode_id, size, compressed_size, first_block, nonce)`.
- **Entry limit**: 2 per shard (32 total).
- **Size limits**: 16 MiB per entry, 32 MiB global budget.
- Eviction enforces both per-shard count and global byte budget without holding two shard locks simultaneously.
- Eliminates the `O(calls × file_size)` full-file decode cliff for repeated `read_at` on compressed/encrypted stream files.

**Source**: [`src/disk/caches.rs` lines 1–400](repo://src/disk/caches.rs#L1-L400) (both cache implementations).

---

## CLI Quick Reference

```bash
# Import with explicit mode
oifs -i img.img put data.bin --compress              # Always
oifs -i img.img put data.bin --no-compress           # Never
oifs -i img.img put data.bin --chunked               # Seekable 64K
oifs -i img.img put data.bin --filter both --typesize 8  # Delta+Shuffle, 8-byte elements

# Let the tool decide
oifs -i img.img filter-analyze data.bin              # Prints recommendation + command
oifs -i img.img put data.bin                         # Auto mode (default)

# Zstd dictionary
oifs -i img.img dict train --dir /logs --output logs.zst
oifs -i img.img --dict logs.zst put data.bin
```

---

## Performance Tuning Checklist

| Knob | Guidance |
|------|----------|
| **Compression level** | Auto/Always use level 0 (fastest). Stream/Seekable accept 1–22. Level 1–3 recommended for Seekable; higher levels increase CPU with diminishing returns. |
| **Worker pool** | Persistent pool size = `num_cpus::get()`. For Seekable writes, each chunk is a parallel task. For large batch imports, consider `OIFS_ZSTD_THREADS` env override (if exposed). |
| **Dictionary** | Train on representative samples (≥ 100 files, 100 MB total). Register at mount. Lowers Auto threshold to 1 byte; improves ratio on small chunks. |
| **Filter selection** | Run `filter-analyze` once per data type. Use `--filter auto` to apply recommendation automatically (not yet implemented; manual `--filter both --typesize N` for now). |
| **Chunked vs Stream** | Random access → Seekable 64K. Sequential/archival → Auto/Always. |
| **Cache sizing** | `ChunkReadCache` max 4 entries/shard (64 total). `DecodedBlobCache` 2 entries/shard, 16 MiB/entry, 32 MiB total. Tune via source constants if working set exceeds. |

---

## Related Pages

- [Compression and Filters Architecture](../architecture/compression_and_filters.md) — internal design, data structures, invariants
- [Storage Engines](../architecture/storage_engines.md) — stream vs chunked layout, block allocation
- [CLI Reference](../operations/cli_reference.md) — full command syntax
- [Encrypted Workflows](./encrypted_workflows.md) — encryption details, key management, AAD construction
