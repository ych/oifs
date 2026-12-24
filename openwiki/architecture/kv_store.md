---
type: "Reference"
title: "Embedded MVCC KV Store"
openwiki_generated: true
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-ede3252abcfd488b7c655b72
    resource: repo://src/kv/bloom.rs
  - id: openwiki-source-45e43739a0b21f613dc25fbe
    resource: repo://src/kv/mod.rs
  - id: openwiki-source-70826c5a0ad7cadb0e98d2b1
    resource: repo://src/kv/sst.rs
  - id: openwiki-source-439cd724b8176877ef980376
    resource: repo://src/kv/wal.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---


# Embedded MVCC KV Store

The OIFS embedded key-value engine (`src/kv/`) implements an LSM-lite (Log-Structured Merge) store with multi-version concurrency control (MVCC), layered on top of the OIFS file system. Each table resides in a reserved namespace directory `/.oifs_kv/<table>/` within the same `.img` container as POSIX files.

## Architecture Overview

```
┌─────────────────────────────────────────────────────────────────┐
│                         KvTable                                 │
├─────────────────────────────────────────────────────────────────┤
│  MemTable (BTreeMap<InternalKey, MemValue>)                    │
│         │                                                       │
│         ▼ flush / direct_flush                                  │
│  L0 SSTs (oldest → newest, may overlap)                        │
│         │                                                       │
│         ▼ compaction                                            │
│  L1 SSTs (sorted, non-overlapping)                             │
│         │                                                       │
│         ▼ compaction                                            │
│  L2+ SSTs (leveled, size-tiered)                               │
├─────────────────────────────────────────────────────────────────┤
│  WAL: KVW2 frames (CRC32C, seq_no) → MemTable                   │
│  MANIFEST: OIFSKVM2 atomic switch via MANIFEST.tmp → rename     │
│  Blobs: External files under blobs/b_<id> for values ≥ threshold│
└─────────────────────────────────────────────────────────────────┘
```

### Key Design Points

- **Small values** (< `inline_threshold`, default 4 KiB): stored inline inside 4 KiB block-aligned sorted `.sst` files (`OIFSSST2` with prefix compression, sparse restart points, and MVCC `(user_key ASC, seq_no DESC)` internal keys; `OIFSSST1` remains supported for backward compatibility)
- **Large values** (≥ `inline_threshold`): stored as standalone OIFS file inodes under `/.oifs_kv/<table>/blobs/b_<id>` inheriting zero-copy `mmap_slice`, partial `get_range`, Zstd + SIMD pre-compression filters, and `XAES-256-GCM` encryption without compaction write amplification
- **MVCC Snapshots & CAS**: non-blocking point-in-time `KvSnapshot` isolation and linearizable `KvTable::compare_and_swap`
- **Durability**: batch mutations append a CRC32C-checksummed `KVW2` WAL frame (with `seq_no`; legacy `KVWL` remains supported) before updating the sorted in-memory `MemTable`, and `MANIFEST` (`OIFSKVM2` / `OIFSKVM1`) switches multi-level SST sets atomically via `MANIFEST.tmp` → `DiskManager::rename`

---

## Core Types

### `KvTable` — Primary Handle

Created via `DiskManager::kv_open_table` or `kv_open_table_with_options`. All mutations require a writable mount.

```rust
pub struct KvTable {
    inner: Arc<KvTableInner>,
}
```

**Key Methods**

| Method | Description |
|--------|-------------|
| `put(key, value)` | Insert/overwrite a key durably via WAL |
| `delete(key)` | Delete a key (inserts tombstone) |
| `write_batch(batch)` | Commit multiple operations atomically |
| `compare_and_swap(key, expected, new_value)` | Linearizable CAS |
| `flush()` | Force MemTable → immutable L0 SST, reset WAL |
| `compact()` | Full bottom-most compaction across all levels |
| `compact_leveled()` | Incremental partial-overlap leveled compaction |
| `snapshot()` | Create non-blocking MVCC point-in-time snapshot |
| `read_session()` / `begin_read()` | Open a read session at latest committed state |
| `get(key)` / `get_range(key, offset, len)` | Point reads |
| `scan_range(start, end)` / `scan_prefix(prefix)` | Range/prefix scans (collect owned) |
| `iter_range(...)` / `iter_prefix(...)` | Zero-copy streaming iterators |
| `for_each_range(...)` / `for_each_prefix(...)` | Callback-style iteration |
| `stats()` | Runtime statistics |
| `verify()` | Full integrity verification (MANIFEST, all SSTs, blobs) |

### `KvSnapshot` — MVCC Point-in-Time View

```rust
pub struct KvSnapshot {
    table: KvTable,
    snap_id: u64,
    seq_no: u64,
}
```

- Created by `KvTable::snapshot()` — pins the current committed `seq_no`
- **Non-blocking**: writers and readers continue without blocking
- **GC protection**: versions and blobs visible at `seq_no` are preserved from compaction until the snapshot is dropped
- Provides the same read API as `KvTable` (`get`, `scan_range`, `iter_range`, etc.) pinned at `seq_no`

### `KvReadSession` — Pinned Read Context

```rust
pub struct KvReadSession<'t> {
    table: &'t KvTable,
    state: RwLockReadGuard<'t, KvState>,
    dm_session: ReadSession<'t>,
    read_seq: u64,
}
```

- Holds a consistent snapshot of table metadata (`KvState`) and an OIFS `ReadSession`
- Returned by `KvTable::read_session()` (latest) or `KvTable::read_session_at(seq_no)` / `KvSnapshot::read_session()`
- **Zero-copy reads**: returns `KvValue::Pinned` (backed by `Mmap` or `FileIo::DataPageCache`) or `KvValue::Borrowed` (from `MemTable`) whenever possible

### `KvValue<'s>` — Zero-Copy or Owned Value Handle

```rust
pub enum KvValue<'s> {
    Pinned(PinnedReadSlice<'s>),  // Mmap / DataPageCache — zero copy
    Borrowed(&'s [u8]),           // MemTable — zero copy
    Owned(Vec<u8>),               // Decrypted / decompressed blob
}
```

- `as_slice()`, `len()`, `is_empty()`, `is_zero_copy()`, `into_vec()`

### `KvWriteBatch` — Atomic Mutation Batch

```rust
pub struct KvWriteBatch {
    ops: Vec<BatchMutation>,  // Put / Delete
}
```

- `put(key, value)`, `delete(key)`, `len()`, `is_empty()`, `clear()`
- Committed atomically via single WAL frame (`KVW2`) or direct-flushed as sorted L0 SST when large

### `KvOptions` — Tuning Knobs

```rust
pub struct KvOptions {
    pub inline_threshold: usize,              // default: 4 KiB
    pub memtable_flush_bytes: usize,          // default: 2 MiB
    pub target_sst_bytes: usize,              // default: 8 MiB
    pub l0_compaction_trigger: usize,         // default: 4
    pub bloom_bits_per_key: usize,            // default: 10 (0 disables)
    pub verify_block_checksums: bool,         // default: false
    pub blob_compression: CompressionMode,    // default: Never
    pub blob_filters: FilterConfig,           // default: none
    pub enable_prefix_compression: bool,      // default: true
    pub restart_interval: u16,                // default: 16
    pub max_levels: usize,                    // default: 4 (L0..L3)
    pub level1_max_bytes: usize,              // default: auto (4 * target_sst_bytes.max(8MiB))
    pub level_size_multiplier: usize,         // default: 10
}
```

---

## SSTable Format (OIFSSST1 / OIFSSST2)

Each `.sst` file is a sequence of 4 KiB data blocks followed by a Bloom filter, a sparse fence table, and a 64-byte footer.

```
+--------------------------------------------------------------+
| Data Block 0 (4096 B): sorted entries + offsets/restarts + tr|
| Data Block 1 (4096 B)                                        |
| ...                                                          |
| Data Block N-1 (4096 B)                                      |
+--------------------------------------------------------------+
| Bloom Filter bytes (bloom_len B)                             |
| Sparse Fence Table (fence_len B: block[0..N] first keys+max) |
| Footer (64 B): magic, counts, offsets, meta_crc, footer_crc  |
+--------------------------------------------------------------+
```

### OIFSSST1 (Legacy V1)

- Per-entry `u16` offset table at end of block + 8-byte trailer (entry count, zero padding, CRC32C)
- Full uncompressed keys
- No MVCC (all entries have implicit `seq_no = 0`)

### OIFSSST2 (Current V2, Prefix-Compressed MVCC)

- **Internal key ordering**: `(user_key ASC, seq_no DESC)` — newest version first for each user key
- **Prefix compression** with sparse `u16` restart offsets (every `restart_interval` entries, default 16)
- **Record header** (12 bytes): `kind: u8`, `seq_no: u64`, `shared_len: u16`, `unshared_len: u16`, `val_len: u16`
- **Block trailer** (12 bytes): `entry_count: u16`, `restart_count: u16`, `restart_interval: u16`, `version: u16` (1)
- CRC32C always at bytes `[4092..4096]` for both formats

### SST Metadata (In-Memory `SstMeta`)

Only sparse fence pointers (one per 4 KiB block) and an optional Bloom filter are kept in RAM — overhead < 1% of indexed key volume.

```rust
pub struct SstMeta {
    pub format: SstFormat,           // V1 or V2PrefixMvcc
    pub sst_id: u64,
    pub inode_id: u64,
    pub file_size: u64,
    pub num_blocks: u32,
    pub entry_count: u64,
    pub max_seq: u64,
    pub fences: Vec<SstFence>,       // one per block: (user_key, seq_no, continues_prev_key)
    pub max_key: Vec<u8>,
    pub bloom: BloomFilter,
}
```

**Fence entry (V2)**:
- `user_key`: first user key in block
- `seq_no`: sequence number of that entry
- `continues_prev_key`: true if this block continues the same user key from previous block (enables correct MVCC range scans)

**Key lookup flow**:
1. `may_contain_key(key)` — range check + Bloom filter negative lookup
2. `find_block_mvcc(key, read_seq)` — binary search on fences to get inclusive block range `[start..=end]`
3. Binary search inside each candidate block (`search_data_block_versioned`)

---

## WAL: KVWL / KVW2

### Frame Formats

**Legacy `KVWL` (V1)** — 16-byte header:
```
[CRC32C:4][Magic:"KVWL":4][payload_len:4][op_count:4][payload...]
```
- No `seq_no` (decoded as 0, synthesized on replay)

**Current `KVW2` (V2)** — 24-byte header:
```
[CRC32C:4][Magic:"KVW2":4][payload_len:4][op_count:4][seq_no:8][payload...]
```
- Explicit MVCC `seq_no` per frame

### WAL Operations (Payload)

| Kind | Encoding |
|------|----------|
| Inline | `0x00`, `key_len:u16`, `val_len:u32`, `key`, `value` |
| BlobRef | `0x01`, `key_len:u16`, `24`, `key`, `BlobRef{blob_id,blob_inode_id,value_len}` |
| Tombstone | `0x02`, `key_len:u16`, `0`, `key` |

### Recovery & Replay

`decode_wal_stream_records(bytes)` replays valid committed frames sequentially, stopping cleanly at any trailing torn or CRC-invalid frame, returning `(records, valid_byte_len)`. On RW mount, the active WAL file is truncated to `valid_byte_len`.

**Legacy frame handling**: `KVWL` frames without `seq_no` get a synthesized monotonic sequence number during replay (guarantees ordering relative to `KVW2` frames).

---

## MANIFEST: OIFSKVM1 / OIFSKVM2

Atomic binary manifest recording the complete LSM topology.

### `OIFSKVM1` (Legacy, L0 + L1 only)

```
[CRC32C:4][Magic:"OIFSKVM1":4][Version:4][next_sst_id:8][next_blob_id:8]
[active_wal_id:8][L0_count:4][L1_count:4][entries...]
```

### `OIFSKVM2` (Current, up to 7 levels)

```
[CRC32C:4][Magic:"OIFSKVM2":4][Version:4][next_sst_id:8][next_blob_id:8]
[active_wal_id:8][last_seq:8][num_levels:4]
[L0_count:4][L1_count:4]...[L6_count:4]
[entries...]
```

Each entry: `sst_id:8`, `inode_id:8`, `file_size:8`

**Atomic switch**: serialized to `MANIFEST.tmp` → `DiskManager::rename(table_dir, "MANIFEST.tmp", table_dir, "MANIFEST")` — guaranteed atomic on OIFS.

---

## Bloom Filter Integration

Per-SST compact double-hashed Bloom filter (`src/kv/bloom.rs`):

- Deterministic 128-bit hash split into two 64-bit lanes `(h1, h2)` with `h2 |= 1` (odd, coprime to powers of two)
- `k = ln(2) * bits_per_key` probes (clamped 1..30)
- Serialized as `[num_bits:u32][num_probes:u8][bits...]` with bounds-checked decode
- Stored in SST metadata region between data blocks and fence table
- `may_contain(key)` returns `false` if definitely absent, `true` if may be present (or filter disabled)
- Disabled when `bloom_bits_per_key = 0`

**Integration**: `SstMeta::may_contain_key(key)` combines fence range check + Bloom filter for fast negative short-circuit before any block I/O.

---

## MVCC Semantics

### Internal Key Ordering

```rust
cmp_internal_key(a_key, a_seq, b_key, b_seq) -> Ordering
```
Orders by `(user_key ASC, seq_no DESC)`. Newest version of a key comes first.

### Sequence Numbers

- Monotonically increasing `u64` assigned at commit time (`last_seq + 1`)
- `KVW2` frames carry explicit `seq_no`; legacy `KVWL` frames get synthesized sequence on replay
- `KvSnapshot` pins `seq_no` at creation time
- Read sessions use `read_seq` (either `u64::MAX` for latest or a pinned snapshot sequence)

### Snapshot Visibility & Version Retention

**Stripe function** (`snapshot_stripe`):
```rust
fn snapshot_stripe(seq: u64, sorted_snaps: &[u64]) -> usize {
    sorted_snaps.partition_point(|&s| s < seq)
}
```
Maps a version's `seq_no` into a visibility stripe. Versions in the same stripe have identical visibility across all open snapshots and current latest readers.

**Retention rule** (`retain_version_step`):
```rust
fn retain_version_step(seq_no, sorted_snaps, last_kept_stripe) -> bool {
    let stripe = snapshot_stripe(seq_no, sorted_snaps);
    if *last_kept_stripe == Some(stripe) { return false; }
    *last_kept_stripe = Some(stripe);
    true
}
```
When scanning versions newest-to-oldest for a single key, keep exactly one version per stripe. Older versions in the same stripe are garbage-collected.

**Applied during**:
- `MemTable::apply_versioned` (in-memory pruning)
- `direct_flush_locked` (flush to SST)
- `merge_sources_into_ssts` (compaction)

### Blob GC Safety

External blob inodes (`blobs/b_<id>`) are tracked in `KvState.known_blobs: FxHashMap<blob_id, inode_id>`. A blob is only deleted after:
1. No `SstMeta` or `MemValue` references it
2. No active snapshot's `seq_no` could see a version referencing it (enforced by stripe retention)

---

## Compaction Strategy

### Level Structure

| Level | Ordering | Overlap | Trigger |
|-------|----------|---------|---------|
| L0 | Oldest → newest (lookups search reverse) | May overlap | `l0_compaction_trigger` (default 4) SSTs |
| L1+ | Sorted by `min_key`, non-overlapping | Disjoint within level | Byte budget exceeded |

### Level Byte Budgets

```rust
fn level_budget_bytes(&self, level: usize) -> usize {
    let l1_base = if opts.level1_max_bytes > 0 { ... } else { 4 * target_sst_bytes.max(8 MiB) };
    let mult = opts.level_size_multiplier.max(2);
    l1_base * mult^(level-1)
}
```
- Default: L1=32 MiB, L2=320 MiB, L3=3.2 GiB (with `target_sst_bytes=8 MiB`, `multiplier=10`)

### Compaction Algorithms

#### `compact()` — Full Bottom-Up
1. Flush MemTable if non-empty
2. Merge **all** SSTs from all levels into new sorted non-overlapping L1 SSTs
3. Drop unneeded tombstones and expired MVCC versions
4. Single new `MANIFEST` with only L1 populated

#### `compact_leveled()` — Incremental Leveled
1. **Drain L0 → L1**: pick all L0 SSTs, merge with overlapping L1 SSTs via `compact_level_step_locked(0, all_indices, 1)`
2. **Cascade L1 → L2 → ...**: for each level `lvl >= 1`, if bytes exceed budget, pick the SST with fewest overlapping SSTs in `lvl+1` and compact via `compact_level_step_locked(lvl, [idx], lvl+1)`

#### `compact_level_step_locked(src_level, src_indices, dst_level)`
1. Identify overlapping SSTs in `dst_level` via `select_overlapping_range`
2. K-way merge sources (newest-first for L0, sorted for L1+) using `CompactionCursor`
3. Apply stripe-based MVCC retention + tombstone dropping (if key cannot exist in deeper levels)
4. Split output at `target_sst_bytes` boundaries **only at user_key boundaries** (all versions of a key stay together)
5. Atomically update `MANIFEST`, delete input SSTs, delete dead blobs

### K-Way Merge Cursor (`CompactionCursor`)

- Each source: `(source_rank, Vec<SstMeta>)` — `source_rank` = age (0=oldest) for tie-breaking
- Loads blocks on-demand, decodes via `decode_all_block_entries_versioned`
- Groups versions by `user_key`, sorts by `(seq_no DESC, source_rank ASC)`
- Retains one version per snapshot stripe (`retain_version_step`)
- Drops trailing tombstones if `!key_may_exist_in_levels(lower_levels, user_key)`

---

## Read Path

### Point Lookup (`KvReadSession::get_pinned`)

```
1. MemTable.get_at(key, read_seq)          → Borrowed / Blob / Tombstone / None
2. L0 SSTs (newest → oldest):
   - may_contain_key → find_block_mvcc → search_data_block_versioned
   - first hit wins (newest L0 wins)
3. L1+ (single candidate per level via binary search on fences):
   - same block search
4. Blob resolution:
   - verify_blob_inode(BlobRef) → authentic inode check
   - FileReadHandle::pinned_slice → zero-copy Mmap / DataPageCache
   - fallback read_at → Owned
```

### Range / Prefix Scans

**Streaming iterator** (`KvPinnedRangeIter`) — K-way merge across:
1. `MemTable` range iterator
2. Each L0 SST (newest → oldest) as independent chain
3. Each L1+ level as a non-overlapping chain of SSTs

Each chain uses `ZeroCopyCursor::SstChain`:
- `mmap_slice` entire block run when possible
- Decodes blocks via `decode_all_block_entries_versioned`
- Filters by `read_seq` and deduplicates by `user_key` (newest wins)
- Returns `KvValue::Pinned` (Mmap/CachedPage) or `KvValue::Owned` for blobs

**Fast path** (`for_each_non_overlapping_ssts`): when no MemTable and at most one non-overlapping SST chain, iterates blocks sequentially without K-way merge heap.

---

## Durability & Recovery

### Write Path (`write_batch_locked`)

```
1. Deduplicate batch (last-write-wins per key)
2. Allocate blob_ids for external values, create blob files
3. If MemTable + batch ≥ memtable_flush_bytes:
      direct_flush_locked(batch, next_blob_id, commit_seq)
   else:
      append_wal_locked(batch, next_blob_id, commit_seq)
```

#### `append_wal_locked`
1. Encode `KVW2` frame with `commit_seq = last_seq + 1`
2. Append to active WAL file (create new if none)
3. Update `MemTable` with new versions (pruning older stripes)
4. Update `KvState`: `wal_offset`, `last_seq`, `next_blob_id`, `pending_mem_dead_blobs`

#### `direct_flush_locked`
1. Merge batch + existing MemTable into `BTreeMap<InternalKey, MemValue>`
2. Pin `prev_last_seq` as transient snapshot watermark
3. Build SSTs via `SstBuilder` (group by user_key, retain per stripe, split at boundaries)
4. Persist SSTs, build new `MANIFEST` with new L0 SSTs, new WAL id
5. Atomically swap `MANIFEST`, delete old WAL, delete dead blobs
6. Trigger L0 compaction if `L0 count ≥ l0_compaction_trigger`

### Open / Recovery (`KvTable::open_internal`)

```
1. Ensure namespace dirs (/.oifs_kv/<table>/, blobs/)
2. Load MANIFEST (decode V1 or V2)
3. Load SstMeta for every entry (read footer + metadata region)
4. Replay active WAL:
      decode_wal_stream_records → apply to MemTable with synthesized seq for KVWL
5. Clean orphan tmp/SST/stale WAL files on RW mount
6. Scan blobs/ directory → populate known_blobs map
```

---

## Verification (`KvTable::verify`)

Performs full integrity check:
1. Reload and decode `MANIFEST`
2. For every `SstMeta` in every level:
   - Reload footer + metadata from disk, verify CRC32C
   - For every block: verify block CRC32C, decode entries, verify MVCC ordering
   - Verify fence keys match block-first entries
   - Verify global key ordering across blocks
   - Verify `max_key` matches last entry
   - For every `BlobRef`: verify inode exists, size matches (accounting for encryption overhead)
3. Verify L1+ non-overlap invariant: `lvl[i-1].max_key() < lvl[i].min_key()`
4. Verify MemTable blob inodes

Returns `KvStats` on success.

---

## Concurrency Model

| Component | Synchronization |
|-----------|-----------------|
| `KvTable::write_mu` | `Mutex<()>` — serializes all mutations (put, delete, batch, flush, compact, CAS) |
| `KvState` | `RwLock<KvState>` — readers take read guard, writers take write guard |
| `KvReadSession` | Holds `RwLockReadGuard` for duration of session |
| `KvSnapshot` | On drop, removes its `snap_id` from `active_snapshots` under write lock |
| `DiskManager` | Internal locking for inode/allocator; `ReadSession` provides MVCC on OIFS side |

**Non-blocking reads**: `snapshot()` and `read_session()` only take a brief read lock to capture state; they do **not** hold locks during I/O.

**Linearizable CAS**: `compare_and_swap` holds `write_mu`, reads current value via `read_session()`, and if matches, commits a single-op batch.

---

## Key Invariants

1. **SST internal keys** strictly ascending: `(user_key ASC, seq_no DESC)`
2. **L0 SSTs** ordered oldest → newest; lookups search reverse (newest wins)
3. **L1+ SSTs** non-overlapping and sorted by `min_key`
4. **MANIFEST** always reflects a consistent LSM topology; atomic rename ensures crash consistency
5. **Active snapshots** pin `seq_no`; stripe retention guarantees no visible version is GC'd
6. **Blob inode verification** on every read prevents confused-deputy attacks
7. **WAL frames** CRC32C-validated; torn frames truncated on recovery

---

## Configuration Summary

| Parameter | Default | Effect |
|-----------|---------|--------|
| `inline_threshold` | 4096 | Value size boundary for inline vs blob |
| `memtable_flush_bytes` | 2 MiB | MemTable size before flush |
| `target_sst_bytes` | 8 MiB | Target SST size during compaction |
| `l0_compaction_trigger` | 4 | L0 SST count triggering compaction |
| `bloom_bits_per_key` | 10 | Bloom filter density (0=disabled) |
| `verify_block_checksums` | false | Per-block CRC32C verification on read |
| `enable_prefix_compression` | true | SST V2 prefix compression |
| `restart_interval` | 16 | Entries between full-key restarts |
| `max_levels` | 4 | LSM depth (L0..L3) |
| `level_size_multiplier` | 10 | Growth factor per level |

---

## Related Pages

- [Columnar Storage](../architecture/columnar_storage.md) — analytical columnar format (separate from KV)
- [Journal / WAL](../architecture/journal.md) — OIFS metadata journal (distinct from KV WAL)
- [Basic Operations](../workflows/basic_operations.md) — usage patterns
