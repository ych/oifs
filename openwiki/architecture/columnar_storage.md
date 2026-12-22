---
type: "Reference"
title: "Columnar Numeric Storage"
openwiki_generated: true
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-803edaecf1f865b4bfc742ef
    resource: repo://src/columnar.rs
  - id: openwiki-source-388414179b3b4a07da1a42a4
    resource: repo://src/filters.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---


# Columnar Numeric Storage

The OIFS columnar numeric container (`"OICOL1\0\0"`) is an immutable, self-describing columnar format layered over OIFS files. It targets EDA workloads—waveforms, timing/parasitic vectors, sparse coordinate arrays—and provides SIMD-accelerated pre-compression filters, Zstandard compression, per-chunk CRC32C integrity, and NaN-safe zone-map pruning with late materialization.

## File Layout

```
+-------------------------------------------------------------------+
| Header (32 B): magic, version, row_group_rows, cols, rgs, crc32c  |
+-------------------------------------------------------------------+
| RowGroup 0: Col 0 chunk | Col 1 chunk | ... | Col C-1 chunk        |
| RowGroup 1: Col 0 chunk | Col 1 chunk | ... | Col C-1 chunk        |
| ...                                                               |
+-------------------------------------------------------------------+
| Metadata: total_rows, schema, rg row counts, 48B chunk metas      |
+-------------------------------------------------------------------+
| Footer (20 B): meta_offset, meta_len, meta_crc32c, footer_crc32c  |
+-------------------------------------------------------------------+
```

Each chunk applies SIMD pre-compression filters (`FilterConfig`) + Zstandard via the pooled `zstd_pool` workers and is protected by an independent CRC32C. Each chunk also records a NaN-safe `ZoneMap` (`min`/`max`, `-0.0` normalized to `+0.0`, separate `has_nan` bit) so `ColumnReader::query` skips non-matching row groups via zone maps and performs late materialization (decoding predicate columns before fetching projected columns) over a single pinned `ReadSession` and `FileReadHandle`.

## Core Types

### ColumnType

Numeric element types supported by the columnar container:

| Variant | Wire Tag | Element Size |
|---------|----------|--------------|
| `I64`   | 0        | 8            |
| `U64`   | 1        | 8            |
| `I32`   | 2        | 4            |
| `U32`   | 3        | 4            |
| `F32`   | 4        | 4            |
| `F64`   | 5        | 8            |

### ColumnEncoding

Per-column filter + compression configuration:

```rust
pub struct ColumnEncoding {
    pub filter: FilterConfig,   // SIMD pre-compression pipeline
    pub zstd_level: i32,        // Zstd level; <= 0 disables Zstd
}
```

Factory methods:
- `default_for(dtype)` — Delta + ByteShuffle for integers; ByteShuffle only for floats; Zstd level 3
- `none()` — Unfiltered, uncompressed
- `bitshuffle(dtype, level)` — BitShuffle + Zstd for dense bitfields/sorted telemetry

### ColumnSpec

Column schema descriptor combining name, data type, and encoding:

```rust
pub struct ColumnSpec {
    pub name: String,
    pub dtype: ColumnType,
    pub encoding: ColumnEncoding,
}
```

Construction helpers:
- `ColumnSpec::new(name, dtype)` — uses `ColumnEncoding::default_for(dtype)`
- `.with_encoding(encoding)` — override encoding

### ColumnData / ColumnSlice

Owned (`ColumnData`) and borrowed (`ColumnSlice<'a>`) typed vectors/slices for column values. Variants exist for all six `ColumnType` variants.

## SIMD Pre-Compression Filters (`FilterConfig`)

The `FilterConfig` struct (from `crate::filters`) defines a compact, inode-stored description of the pre-compression pipeline:

```rust
pub struct FilterConfig {
    pub typesize: u8,   // 1, 2, 4, 8 (0 = disabled)
    pub delta: bool,    // First-order delta encoding
    pub shuffle: bool,  // Byte-wise shuffle (matrix transposition)
    pub bitshuffle: bool, // Bit-wise shuffle
}
```

Pipeline ordering when active: **Delta → ByteShuffle → BitShuffle** (forward); reverse order on decode. `FilterConfig::is_active()` returns true when `typesize > 0` and any filter flag is set.

### Default Encodings by Type

| Type                  | Filter Pipeline        | Zstd Level |
|-----------------------|------------------------|------------|
| Integer (I64,U64,I32,U32) | Delta + ByteShuffle    | 3          |
| Float (F32, F64)      | ByteShuffle only       | 3          |
| BitShuffle override   | BitShuffle (+ByteShuffle if typesize>1) | configurable |

The filters are implemented in `FilterPipeline::apply`/`unapply_in_place` using SIMD-accelerated kernels (shuffle, bit-transposition, delta).

## ZoneMap: NaN-Safe Min/Max Pruning

`ZoneMap` is a 24-byte per-chunk summary enabling sound (zero false negative) predicate pruning:

```rust
pub struct ZoneMap {
    pub has_non_nan: bool,
    pub has_nan: bool,
    pub min_bits: u64,   // Bit-pattern of minimum non-NaN value
    pub max_bits: u64,   // Bit-pattern of maximum non-NaN value
}
```

### Construction

Created per-chunk during `ColumnWriter::encode_to_vec` from the raw typed slice:
- Integers: straight min/max
- Floats: `-0.0` normalized to `+0.0`; `NaN` tracked separately via `has_nan`; `±Inf` handled naturally by IEEE-754 bit ordering

### Predicate Evaluation: `ZoneMap::may_match(dtype, pred)`

Returns `true` if **any** element in the chunk could satisfy the predicate. Guarantees **soundness** (no false negatives) for all integer and IEEE-754 values including `-0.0`, `±Inf`, and `NaN`.

Key behaviors:
- `Eq(NaN)` → always `false` (IEEE-754)
- `has_nan` only affects range predicates that could include NaN (never; NaN is unordered)
- `-0.0` equals `+0.0` for `Eq` and range comparisons due to normalization
- Zone maps with `has_non_nan=false` (all-NaN chunks) never match any comparison predicate

## Row Groups

Data is partitioned into **row groups** of configurable size (`row_group_rows`, default 65,536). Each row group contains one chunk per column. The header stores `row_group_rows` (u32), `num_columns` (u32), `num_row_groups` (u32).

Row group boundaries are explicit: the last row group may be partial. Metadata records per-row-group row counts (`rg_counts` in metadata section) to support variable final group size.

## Chunk Metadata (`ColumnChunkMeta`)

48-byte on-disk descriptor per `(row_group, column)` chunk:

```rust
pub struct ColumnChunkMeta {
    pub offset: u64,              // Absolute file offset of chunk payload
    pub compressed_len: u32,      // Length after filters+Zstd
    pub uncompressed_len: u32,    // Expected length after decode (validated on read)
    pub payload_crc32c: u32,      // CRC32C of compressed payload
    pub chunk_flags: u8,          // Bit 0 = Zstd used
    pub zone_map: ZoneMap,        // 24 bytes
}
```

Flags: `CHUNK_FLAG_ZSTD = 1 << 0`. Zone map flags packed into byte 21: bit 0 = `has_non_nan`, bit 1 = `has_nan`.

## ColumnWriter: Building Tables

```rust
let writer = ColumnWriter::new(specs: Vec<ColumnSpec>, row_group_rows: usize)?;
writer.append_batch(&[ColumnSlice::I64(&...), ...])?; // repeat as needed
let (bytes, stats) = writer.encode_to_vec()?;
// or
let stats = writer.write_to_file(&dm, inode_id)?;
// or
let (inode_id, stats) = writer.create_file(&dm, parent_inode, name)?;
```

### Append Semantics

- `append_batch` takes equal-length `ColumnSlice` arrays matching schema order and types
- Batches accumulate in memory until `encode_to_vec` / `write_to_file` / `create_file`
- Row groups are formed implicitly during encoding: every `row_group_rows` rows

### Encoding Pipeline (per chunk)

1. Convert typed `ColumnData` → little-endian byte slice (`to_le_bytes_slice`)
2. Compute `ZoneMap` from raw typed slice
3. Apply `FilterConfig` pipeline via `FilterPipeline::apply` (if active)
4. Zstd compress via `zstd_pool::compress_frame` (if `zstd_level > 0` and filtered output smaller)
5. CRC32C of final payload
6. Write chunk payload to output buffer; record `ColumnChunkMeta`

Parallel chunk encoding via `zstd_pool::par_for_index` when `total_chunks >= 4`.

### Write Statistics (`ColumnWriteStats`)

- `total_rows`, `num_columns`, `num_row_groups`
- `uncompressed_payload_bytes` — sum of raw typed data sizes
- `encoded_file_bytes` — final on-disk size (header + chunks + metadata + footer)

## ColumnReader: Query Engine

```rust
let reader = ColumnReader::open(&dm, inode_id)?;
let result = reader.query(&dm, predicate: Option<&RowPredicate>, projection: &[usize])?;
```

### Open Path (Metadata Only)

`ColumnReader::open` reads and validates **only** header, footer, and metadata section:
1. Read 32-byte header → validate magic, version, geometry, CRC32C
2. Read 20-byte footer → locate metadata window, validate CRC32C
3. Read metadata section → verify metadata CRC32C
4. Parse: `total_rows`, column specs (name, dtype, filter flags, zstd level), row group counts, chunk metas
5. Validate all chunk offsets/lengths lie within payload region

Zero data chunks are read during `open`.

### Query Execution (`ColumnReader::query`)

**Inputs:**
- `predicate: Option<&RowPredicate>` — optional row filter (conjunctions/disjunctions)
- `projection: &[usize]` — column indices to return

**Algorithm (late materialization + zone-map pruning):**

```
for each row_group RG:
    metas = chunk_metas[RG * num_cols .. (RG+1) * num_cols]
    if predicate exists and !predicate.may_match_row_group(metas, schema):
        row_groups_skipped += 1; continue
    
    row_groups_scanned += 1
    rg_rows = row_group_counts[RG]
    
    // 1. Load predicate columns only
    if predicate exists:
        for each column P referenced by predicate:
            load chunk (RG, P) → ColumnData
        
        // 2. Evaluate predicate row-by-row → row mask
        mask = [r for r in 0..rg_rows if predicate.eval_row(loaded_cols, r)]
        if mask.is_empty(): continue
        
        // 3. Late materialization: load projected columns, gather by mask
        for each projected column C:
            if not already loaded: load chunk (RG, C)
            out_col.gather_indices(loaded_col, mask)
    else:
        // No predicate: append all rows of projected columns
        for each projected column C:
            load chunk (RG, C)
            out_col.append_subslice(loaded_col, 0, rg_rows)
```

**Outputs (`ColumnQueryResult`):**
- `columns: Vec<ColumnData>` — projected columns in projection order
- `row_count: usize` — total matching rows
- `row_groups_scanned`, `row_groups_skipped: usize`
- `bytes_read: u64` — total compressed bytes read from disk

### Predicate System

```rust
pub enum RowPredicate {
    Col { col_idx: usize, pred: ScalarPred },
    And(Box<RowPredicate>, Box<RowPredicate>),
    Or(Box<RowPredicate>, Box<RowPredicate>),
}

pub enum ScalarPred {
    Eq(ScalarValue), Gt(ScalarValue), Ge(ScalarValue),
    Lt(ScalarValue), Le(ScalarValue),
    Between(ScalarValue, ScalarValue),
}
```

- `RowPredicate::col`, `RowPredicate::and`, `RowPredicate::or` constructors
- `validate_against(schema)` — checks column indices and literal types
- `collect_columns` — gathers column indices for predicate evaluation
- `may_match_row_group` — zone-map pruning using `ZoneMap::may_match`
- `eval_row` — row-level evaluation after materialization

### Single-Chunk Read

`read_column_chunk(dm, row_group, col_idx)` → `ColumnData`:
- Opens read session/handle
- Reads compressed payload, verifies CRC32C
- Zstd decompress if flag set
- Unapply filter pipeline in-place
- Decode little-endian bytes to typed `ColumnData`

### Full Verification

`verify_all(dm)` → reads and CRC32C-verifies every chunk across all row groups/columns. Returns count of verified chunks.

## Integrity & Error Handling

| Layer | Protection |
|-------|------------|
| Header | CRC32C (bytes 0..28), magic, version, geometry bounds |
| Footer | CRC32C (bytes 0..15), metadata window bounds |
| Metadata section | CRC32C (full section), structural parsing validation |
| Chunk payload | Per-chunk CRC32C, uncompressed length cross-check |
| Chunk decode | Filter pipeline reversibility, length validation |
| ZoneMap | NaN-safe, IEEE-754 sound pruning (Kani-proven) |

Error types (`ColumnarError`): `Io`, `Disk(DiskManagerError)`, `InvalidFormat`, `CorruptChecksum`, `SchemaMismatch`.

## SIMD Filter Integration

The `FilterConfig` → `FilterPipeline` chain provides SIMD-accelerated transforms:

| Filter | Forward | Reverse | Notes |
|--------|---------|---------|-------|
| Delta | `delta_encode_inplace` | `delta_decode_inplace` | First-order difference, in-place |
| ByteShuffle | `shuffle_encode` (alloc) | `shuffle_decode` (alloc) | Matrix transpose by `typesize` |
| BitShuffle | `transpose_bit_blocks_inplace` | `transpose_bit_blocks_inplace` (self-inverse) | Bit-level transpose; preceded by ByteShuffle if `typesize > 1` |

Pipeline ordering: **Delta → ByteShuffle → BitShuffle** (encode); reverse (decode). `TruncPrecision` (lossy mantissa zeroing) is defined but not used by columnar defaults.

## Configuration & Limits

| Constant | Value | Purpose |
|----------|-------|---------|
| `COLUMNAR_MAGIC` | `b"OICOL1\0\0"` | File identification |
| `COLUMNAR_VERSION` | 1 | Wire format version |
| `COLUMNAR_HEADER_SIZE` | 32 | Header byte size |
| `COLUMNAR_FOOTER_SIZE` | 20 | Footer byte size |
| `COLUMNAR_CHUNK_META_SIZE` | 48 | Per-chunk metadata entry size |
| `DEFAULT_ROW_GROUP_ROWS` | 65,536 | Default rows per row group |
| `MAX_COLUMNAR_COLS` | 4,096 | Maximum columns per table |
| `MAX_COLUMNAR_NAME_BYTES` | 4,096 | Maximum column name length |
| `MAX_COLUMNAR_META_BYTES` | 128 MiB | Maximum metadata section size |
| `MAX_COLUMNAR_CHUNK_BYTES` | 256 MiB | Maximum encoded chunk size |

## Formal Verification (Kani)

The columnar module includes Kani proof harnesses verifying:
- `ZoneMap::may_match` **zero false negatives** for `i64` and IEEE-754 `f64` (including `-0.0`, `±Inf`, `NaN`)
- `ColumnarHeader::decode_raw` / `ColumnarFooter::decode_raw`: zero-heap, panic-free, overflow-safe, all bounds validated against `file_size`
- Compositional metadata window integrity: `header_size ≤ meta_offset < meta_offset+meta_len ≤ file_size-footer_size`

## Usage Example

```rust
use oifs::prelude::*;
use oifs::columnar::{ColumnWriter, ColumnReader, ColumnSpec, ColumnType, RowPredicate, ScalarPred, ScalarValue};

let dm = OpenOptions::new().size_mb(64).journal(true).open("data.img")?;
let root = dm.superblock().root_inode;

// Schema: timestamp (I64), sensor_id (U32), temperature (F64)
let schema = vec![
    ColumnSpec::new("ts", ColumnType::I64),
    ColumnSpec::new("sensor", ColumnType::U32),
    ColumnSpec::new("temp", ColumnType::F64),
];

// Write
let mut w = ColumnWriter::new(schema.clone(), 10_000)?;
for chunk in data.chunks(10_000) {
    w.append_batch(&[
        ColumnSlice::I64(&chunk.ts),
        ColumnSlice::U32(&chunk.sensor),
        ColumnSlice::F64(&chunk.temp),
    ])?;
}
let (fid, stats) = w.create_file(&dm, root, "telemetry.col")?;
println!("Wrote {} rows, {} bytes on disk", stats.total_rows, stats.encoded_file_bytes);

// Read: zone-map pruned, late-materialized query
let reader = ColumnReader::open(&dm, fid)?;
let pred = RowPredicate::and(
    RowPredicate::col(0, ScalarPred::Ge(ScalarValue::I64(1_000_000))),
    RowPredicate::col(1, ScalarPred::Eq(ScalarValue::U32(42))),
);
let result = reader.query(&dm, Some(&pred), &[2])?; // project temperature only
println!("Scanned {} RGs, skipped {}, read {} bytes, {} matches",
    result.row_groups_scanned, result.row_groups_skipped, result.bytes_read, result.row_count);
```

## Related Pages

- [Compression and Filters](../architecture/compression_and_filters.md) — SIMD filter pipeline details
- [KV Store](../architecture/kv_store.md) — Embedded MVCC key-value tables
- [Basic Operations](../workflows/basic_operations.md) — Common workflows with DiskManager
