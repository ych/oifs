---
type: architecture
title: Inodes & Directories
description: Detailed specification of OIFS's 256-byte inode v3 layout (format v5), directory entry format with SIV-encrypted filenames, BlockPath addressing (direct/indirect/double/triple), multi-block directories with SipHash-2-4 indexing, sharded directory cache (32 shards), and promotion logic.
tags: [inode, directory, block-pointers, directory-entry, encryption, kani-verified, chunked-compression, xattr]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-17T14:42:28.745Z
sources:
  - id: openwiki-source-577ab4c8720ea065ae15ce27
    resource: repo://src/directory.rs
  - id: openwiki-source-f9183fa58bb2f10bacc5bd4c
    resource: repo://src/disk.rs
  - id: openwiki-source-fd65460dcd62d8e13b82908b
    resource: repo://src/disk/caches.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-062270e1dcd4de6ec5011c98
    resource: repo://src/fuse.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-17T14:42:28.745Z" }
---

## Responsibility and ownership

The inode and directory subsystem defines the structural foundation of the OIFS filesystem across these modules:

- [`src/inode.rs`](repo://src/inode.rs): Defines the 256-byte fixed-size [`Inode`](repo://src/inode.rs#L19-L96) struct, the [`FileType`](repo://src/inode.rs#L10-L15) discrimination model, block pointer tiers, encryption nonces, filter flags, chunked compression support, `ChunkEntry` bit layout, `BlockPath` addressing, and the `generation` field for optimistic concurrency.
- [`src/inode_format.rs`](repo://src/inode_format.rs): Implements deterministic on-disk encoding/decoding for the **format v5** 256-byte inode record (`INODE_SLOT_SIZE = 256`), including the frozen field layout `[0..166)`, `record_version` at offset 166, `flags` (u32) at offset 167, CRC32C at offset 171, `xattr_block` at offset 175 (v4), `generation` at offset 183 (v5), and zero-filled padding to byte 256. Legacy v1 (`bincode`) decoding is retained for backward compatibility.
- [`src/directory.rs`](repo://src/directory.rs): Defines the on-disk variable-length [`DirectoryEntry`](repo://src/directory.rs#L5-L10) record format, streaming [`DirectoryIterator`](repo://src/directory.rs#L84-L93), and zero-allocation lookup algorithms ([`find_entry_in_block`](repo://src/directory.rs#L211-L232), [`find_entry_in_block_with_hash`](repo://src/directory.rs#L170-L208), [`find_insert_offset_in_block`](repo://src/directory.rs#L234-L250)). Also provides SipHash-2-4 filename hashing for fast filtering.
- [`src/disk/caches.rs`](repo://src/disk/caches.rs): Defines [`DirIndex`](repo://src/disk/caches.rs#L301-L328) with `stored` (on-disk ciphertext) and `plain` (plaintext) maps, cold-scan promotion threshold (`DIR_INDEX_BUILD_AFTER_SCANS = 8`), `may_have_holes` and `tail_offset` for O(1) inserts, and the 32-shard [`ShardedDirCache`](repo://src/disk/caches.rs#L353-L395) using Fibonacci hashing.
- [`src/encryption.rs`](repo://src/encryption.rs): Implements deterministic filename encryption via 192-bit SIV nonce (`derive_filename_siv_nonce`) with XChaCha20-Poly1305 AEAD (v2) and RFC 8452 AES-256-GCM-SIV (v3), both with `parent_inode` bound in AAD (`filename_aad_stack`), and Base64URL `_e_` prefix encoding. Legacy v1 (12-byte nonce) fallback is supported only on pre-v2 images.
- [`src/fuse.rs`](repo://src/fuse.rs): Implements UTF-8 NFD→NFC filename normalization for macOS FUSE compatibility, filtering macOS metadata filenames (`._*`, `.DS_Store`, etc.), and providing the FUSE VFS layer backed by `DiskManager`.
- [`src/superblock.rs`](repo://src/superblock.rs): Manages filesystem layout, format versioning (`format_version`), and inode table placement. Controls whether inodes use legacy v1 or fixed v2+ format via `inode_record_version_for()`.
- [`src/disk.rs`](repo://src/disk.rs): Implements inode lookup (`dir_lookup`), directory index building (`build_dir_index`), insertion slot finding (`find_dir_insert_slot`), and journaled entry creation (`create_entry_journaled`).

---

## The 256-byte Inode structure (format v5)

Every file and directory in OIFS is represented by an [`Inode`](repo://src/inode.rs#L19-L96) stored within the contiguous Inode Table starting at `superblock.inode_table_block`. The on-disk format is **format v5**: a deterministic 256-byte record (`INODE_SLOT_SIZE = 256`) with frozen field offsets `[0..166)`, a `record_version` byte at offset 166, `flags` (u32) at offset 167, CRC32C at offset 171, `xattr_block` at offset 175 (v4+), `generation` at offset 183 (v5), and zero padding to byte 256. The in-memory `#[repr(C)]` struct mirrors this layout.

```rust
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct Inode {
    /// Type of this inode (File or Directory)
    pub mode: FileType,
    /// Logical size in bytes (original/uncompressed size)
    pub size: u64,
    /// Physical size in bytes if compressed, 0 if stored raw
    pub compressed_size: u64,
    /// Creation timestamp (Unix epoch seconds)
    pub created_at: u64,
    /// Last modification timestamp (Unix epoch seconds)
    pub modified_at: u64,
    /// Direct block pointers (12 blocks × 4KB = 48KB max file size)
    /// Block ID 0 indicates unallocated/empty block
    pub blocks: [u64; 12],

    // Encryption fields
    /// Is this file encrypted?
    pub encrypted: bool,
    /// Nonce for XChaCha20-Poly1305 (24 bytes, unique per file)
    pub encryption_nonce: [u8; 24],

    // Pre-compression filter fields (blosc2-style pipeline)
    /// Element size for shuffle/delta filters (1, 2, 4, or 8 bytes). 0 = no filters.
    pub filter_typesize: u8,
    /// Whether delta encoding was applied before compression
    pub filter_delta: bool,
    /// Whether byte shuffle was applied before compression
    pub filter_shuffle: bool,
    /// Whether bit shuffle was applied before compression
    pub filter_bitshuffle: bool,

    /// Triple indirect block pointer for files > 1GB (supports up to 513GB)
    pub triple_indirect: u64,

    /// Extended inode flags (e.g. INODE_FLAG_SEEKABLE_64K, INODE_FLAG_LARGE_DIR)
    pub flags: u32,

    /// Optional 4 KiB extended-attribute metadata block pointer (`0` = no xattrs)
    pub xattr_block: u64,

    /// Persistent optimistic-concurrency generation, advanced on every
    /// content/metadata mutation of this inode (paired with `modified_at`
    /// updates). `0` on legacy records that predate the field. Backs the
    /// CAS APIs (`write_if_unchanged` / `set_xattr_if_unchanged`).
    pub generation: u64,
}
```

### Frozen field layout (offsets `[0..166)`)

| Offset | Size | Field | Description |
|--------|------|-------|-------------|
| 0      | 1    | `mode` | `FileType` discriminant (0 = File, 1 = Directory) |
| 1–8    | 8    | `size` | Logical / uncompressed file size (u64, little-endian) |
| 9–16   | 8    | `compressed_size` | Physical size on disk; 0 when stored raw |
| 17–24  | 8    | `created_at` | Unix epoch seconds |
| 25–32  | 8    | `modified_at` | Unix epoch seconds |
| 33–128 | 96   | `blocks` | 12 × u64 block pointers (direct[0..9], single[10], double[11]) |
| 129    | 1    | `encrypted` | Boolean flag |
| 130–153| 24   | `encryption_nonce` | XChaCha20-Poly1305 nonce |
| 154    | 1    | `filter_typesize` | Element size for pre-compression filters (0 = disabled) |
| 155    | 1    | `filter_delta` | Delta encoding applied |
| 156    | 1    | `filter_shuffle` | Byte shuffle applied |
| 157    | 1    | `filter_bitshuffle` | Bit shuffle applied |
| 158–165| 8    | `triple_indirect` | Triple-indirect block pointer |

### Versioned tail layout (offsets `[166..256)`)

| Offset | Size | Field | record_version |
|--------|------|-------|----------------|
| 166    | 1    | `record_version` | On-disk format revision |
| 167–170| 4    | `flags` | Extended inode flags (e.g. `INODE_FLAG_SEEKABLE_64K`, `INODE_FLAG_LARGE_DIR`) |
| 171–174| 4    | `crc32c` | CRC32C checksum (coverage varies by version) |
| 175–182| 8    | `xattr_block` | Extended-attribute block pointer (v4+) |
| 183–190| 8    | `generation` | Optimistic-concurrency counter (v5+) |
| 191–255| 65   | *reserved* | Zero-filled padding |

**CRC32C coverage**:
- v2 (no CRC): no checksum
- v3: CRC over bytes `[0..171)`
- v4: CRC over bytes `[0..171)` + `[175..183)` (includes `xattr_block`)
- v5: CRC over bytes `[0..171)` + `[175..191)` (includes `xattr_block` + `generation`)

### Block pointer hierarchy (`BlockPath`)

Logical block indices are decomposed into a four-tier pointer tree via [`BlockPath`](repo://src/inode.rs#L154-L170):

```text
Tier         Slots    Block capacity    Cumulative blocks
───────────────────────────────────────────────────────────────
Direct       10       10                0..9
Single       512      512               10..521
Double       512²     262,144           522..262,665
Triple       512³     134,217,728       262,666..134,480,393
```

`MAX_LOGICAL_BLOCKS = 10 + 512 + 512² + 512³ = 134,480,394` logical blocks ≈ **513 GB** at 4 KiB blocks. The `BlockPath` enum is Kani-verified for round-trip invertibility and bounds safety across all tiers (both 512-slot and 511-slot CRC layouts).

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockPath {
    /// `inode.blocks[i]`  (i < 10)
    Direct(usize),
    /// `inode.blocks[10]` → slot `i`  (i < 512)
    Single(usize),
    /// `inode.blocks[11]` → slot `a` → slot `b`  (a,b < 512)
    Double(usize, usize),
    /// `inode.triple_indirect` → slot `a` → slot `b` → slot `c`  (a,b,c < 512)
    Triple(usize, usize, usize),
}
```

### Chunked compression (`INODE_FLAG_SEEKABLE_64K`)

When `flags & INODE_FLAG_SEEKABLE_64K != 0`, the file uses seekable 64 KiB chunked compression. Each 64-bit slot in `blocks[0..12]` (and indirect blocks) encodes a [`ChunkEntry`](repo://src/inode.rs#L98-L152) instead of a raw block pointer:

```text
bits [0..32]   : start_block   (u32, physical start block)
bits [32..40]  : block_count   (u8,  1..16 contiguous 4 KiB blocks)
bits [40..48]  : flags         (u8,  FLAG_EMPTY=0, FLAG_COMPRESSED=1, FLAG_RAW=2)
bits [48..64]  : compressed_len (u16, exact compressed byte length ≤ 65535)
```

Empty chunks (`start_block=0`, `flags=FLAG_EMPTY`) represent sparse holes. The `ChunkEntry` bit layout is also Kani-verified for field isolation and state-predicate exclusivity.

### Extended attributes (`xattr_block`)

Format v4 introduces `xattr_block` at offset 175–182 (u64) pointing to an optional 4 KiB block holding extended-attribute metadata. `record_version` is bumped to 4 and the CRC32C covers `[0..171)` + `[175..183)`. Legacy v2/v3 records decode with `xattr_block = 0`.

### Inode generation (`generation`)

Format v5 introduces `generation` at offset 183–190 (u64), a persistent optimistic-concurrency counter advanced on every content/metadata mutation via `bump_generation()`. This backs the CAS APIs (`write_if_unchanged`, `set_xattr_if_unchanged`). The CRC32C in v5 covers `[0..171)` + `[175..191)`.

### Large directory flag (`INODE_FLAG_LARGE_DIR`)

Format v2+ supports `INODE_FLAG_LARGE_DIR` (bit 0x0002) on directories. When set, the directory has been upgraded to indexed mode (more than `LARGE_DIR_BLOCK_THRESHOLD = 4` directory blocks or `LARGE_DIR_ENTRY_THRESHOLD = 256` entries). This flag is sticky: once set, cold lookups after a reopen promote the in-memory index immediately instead of after repeated transitional scans.

---

## Directory entry format (on-disk)

Each directory block stores a sequence of variable-length [`DirectoryEntry`](repo://src/directory.rs#L5-L10) records, packed contiguously with no alignment padding:

```text
Offset   Size   Field
─────────────────────────────────────────
0        8      inode (u64, little-endian)
8        8      hash  (u64, SipHash-2-4 of plaintext filename)
16       2      name_len (u16, 0 terminates the directory)
18       name_len  filename bytes (UTF-8, max 255)
```

The `hash` field stores `0` for legacy entries (pre-SipHash images); lookup routines treat `stored_hash == 0` or `target_hash == 0` as a wildcard that falls back to byte-wise name comparison.

### Filename validation

`validate_filename` ([`src/directory.rs#L14-L37`](repo://src/directory.rs#L14-L37)) rejects:

- Empty strings
- `.` and `..` (path traversal)
- `/` and `\` (path separators)
- NUL bytes (`\0`)
- Names exceeding 255 bytes

---

## Filename encryption

### Encryption v2 (context-bound XChaCha20-Poly1305, `ENCRYPTION_SCHEME_CONTEXT_BOUND = 2`)

Used when `encryption_version == 2`. The construction is a **deterministic SIV (Synthetic IV) scheme** with domain-separated keys:

1. **SIV nonce derivation** (`derive_filename_siv_nonce`):
   ```
   nonce = BLAKE2b-512(
     "OIFS_SIV_FILENAME_V2_XCHACHA20" || filename_siv_key || parent_inode || plaintext
   )[0..24]
   ```
   - 192-bit (24-byte) nonce uniquely binds `(parent_inode, plaintext_name)`.
   - The `filename_siv_key` is a BLAKE2b domain-separated subkey from the master DEK.

2. **AEAD encryption** (`XChaCha20-Poly1305`):
   - Key: `filename_cipher_key` (another domain-separated subkey).
   - Nonce: the SIV nonce above.
   - AAD: `filename_aad_stack(parent_inode)` = `[0x03 || "OIFS-AAD-v1" || parent_inode (8 bytes)]` (20 bytes).
   - Ciphertext length = plaintext length; 16-byte Poly1305 tag appended.

3. **Wire format**:
   ```
   "_e_" + Base64URL-Unpadded( nonce[24] || ciphertext || tag[16] )
   ```

**Decryption** re-derives the SIV nonce from the candidate plaintext and compares it **constant-time** against the embedded nonce (`ct_eq_slice`). This guarantees ciphertext integrity and prevents oracle attacks. Legacy v1 (12-byte `ChaCha20Poly1305` with BLAKE2b SIV, domain `"OIFS_SIV_FILENAME_V1"`) is accepted **only** when `encryption_version < 2` (pre-v2 images).

### Encryption v3 (RFC 8452 AES-256-GCM-SIV, `ENCRYPTION_SCHEME_AES256_GCM_V3 = 3`)

Used when `encryption_version == 3` (default for new images). No fallback to v2/v1 is performed.

1. **Deterministic nonce**: 12-byte `nonce = "OFN3" || parent_inode (8 bytes)`.
2. **AEAD**: `AES-256-GCM-SIV` with `aes_filename_key` (domain-separated subkey `KDF_CONTEXT_FILENAME_AES256GCMSIV`).
3. **AAD**: Same `filename_aad_stack(parent_inode)` (20 bytes) — binds directory to ciphertext.
4. **Wire format**:
   ```
   "_e_" + Base64URL-Unpadded( ciphertext || tag[16] )
   ```
   No per-entry nonce stored; deterministic per-directory.

**Anti-downgrade**: v3 decryption rejects v2 tokens; v2 decryption rejects v3 tokens.

---

## Multi-block directory structure

A directory spans `dir_num_blocks(inode)` physical blocks (see [`dir_block_count`](repo://src/directory.rs#L323-L340)):

```rust
pub fn dir_block_count(size: u64, first_block: u64, block_size: u64) -> usize {
    if block_size == 0 { return 0; }
    if size == 0 { usize::from(first_block != 0) }
    else { (size.div_ceil(block_size) as usize).min(MAX_DIR_BLOCKS) }
}
```

- Legacy v1 single-block directories: `size == 0 && blocks[0] != 0` ⇒ 1 block.
- Modern: `size = num_blocks * BLOCK_SIZE`; each block is a 4 KiB page of packed `DirectoryEntry` records.
- `MAX_DIR_BLOCKS = 65,536` (256 MiB directory table).

Logical block index → physical block ID is resolved via the inode's block pointer tree (`BlockPath`). When the `FEATURE_INCOMPAT_METADATA_CRC` feature flag is enabled, directory blocks carry an `ODIR` + CRC32C trailer at offset 4088 (data limit 4088 bytes).

### SipHash-2-4 fast filtering

Every `DirectoryEntry` stores a 64-bit SipHash-2-4 hash of its plaintext filename (`hash_filename`). Lookup functions use this as a fast pre-filter:

```rust
pub fn find_entry_in_block_with_hash(slice: &[u8], target_name: &str, target_hash: u64) -> Option<u64>
```

The hash filter is **sound**: it never causes a false negative when `stored_hash == 0` (legacy), `target_hash == 0`, or `stored_hash == target_hash`. Kani proofs verify this property ([`src/directory.rs#L479-L500`](repo://src/directory.rs#L479-L500)).

---

## Directory index cache (`DirIndex` + `ShardedDirCache`)

### `DirIndex` (per-directory in-memory index)

```rust
pub(crate) struct DirIndex {
    pub(crate) complete: bool,            // true once all on-disk entries are in `stored`
    pub(crate) plain_complete: bool,      // true once `plain` map has all entries (encrypted FS)
    pub(crate) cold_scans: u32,           // number of on-disk scans performed
    pub(crate) may_have_holes: bool,      // earlier blocks may have free space from deletions
    pub(crate) tail_offset: Option<(u64, u16)>,  // (phys_block, next_insert_offset) for O(1) append
    pub(crate) stored: FxHashMap<String, (u64, u64, u64)>, // ciphertext_name → (inode, phys_block, stored_hash)
    pub(crate) plain: FxHashMap<String, (u64, u64)>,       // plaintext_name → (inode, plain_hash)
}
```

### `ShardedDirCache` (32 shards)

- **Sharding**: 64-bit Fibonacci hashing: `shard = (dir_inode_id * 0x517CC1B727220A95) >> (64 - 5)` (i.e., multiply and take top 5 bits).
- **Concurrency**: Each shard is an independent `RwLock<FxHashMap<u64, DirIndex>>`; operations on different directories never contend.
- **Metrics**: Per-shard hit/miss/eviction counters (`CacheShardCounters`).

---

## Directory lookup and promotion logic

The complete lookup algorithm (`dir_lookup` in [`src/disk.rs#L3970-L4130`](repo://src/disk.rs#L3970-L4130)):

```text
dir_lookup(parent_id, name):
  1. Fast cache hit:
     - Read shard. If index exists:
         * Encrypted FS: check `plain` map → O(1) hit.
         * Plain FS: check `stored` map → O(1) hit.
         * If `complete` (and `plain_complete` if encrypted) → authoritative miss, return None.
  
  2. Load parent inode; verify it is a directory.
  
  3. Compute target ciphertext name (encrypted FS) or use plaintext (plain FS).
  
  4. Complete index (cached but `plain` not yet complete):
     - Check `stored` map with ciphertext names.
     - On hit: populate `plain` entry; if `plain.len() == stored.len()` → `plain_complete = true`.
     - On miss (and `complete`): authoritative miss.
  
  5. First touch (no cache entry yet):
     - **Build full index in single pass** via `build_dir_index()`:
         * Scan all directory blocks, populate `stored` map (ciphertext → (inode, phys_blk, hash)).
         * Compute `may_have_holes` (earlier blocks not full) and `tail_offset` (last block insert offset).
         * Set `complete = true`; if empty, also `plain_complete = true`.
     - Return hit/miss from newly built index.
  
  6. Targeted on-disk scan (cache existed but not `complete`):
     - Scan blocks with `locate_entry_in_dir()` using SipHash filter.
     - On hit: record `(inode, phys_blk, hash)`.
  
  7. **Promotion to complete index** happens when:
     - **Negative lookup** (entry not found after scan), OR
     - **Cold scan threshold**: `cold_scans + 1 >= DIR_INDEX_BUILD_AFTER_SCANS` (8).
     - **Large directory optimization**: If `parent.is_large_dir()` or `dir_num_blocks > 4`, promote immediately instead of waiting for 8 scans.
     - When promoted: `build_dir_index()` runs **outside** the shard write lock, then results are installed atomically.
  
  8. Cache maintenance:
     - `cold_scans` increments on each scan.
     - `may_have_holes` set to `true` on any deletion.
     - `tail_offset` updated on insert to last block.
     - On delete from tail block: `tail_offset = None`.
```

### `build_dir_index` (single-pass index construction)

```rust
fn build_dir_index(backing, inode) -> (stored_map, may_have_holes, tail_offset)
```

- Iterates all `dir_num_blocks(inode)` blocks.
- Detects cross-linked blocks (same physical block appearing twice) → error.
- For each block:
  - Parses entries, accumulates `used_bytes`.
  - Populates `stored` map (keeps **first** on-disk occurrence, matching scan order).
  - If not last block and `used_bytes + 21 <= BLOCK_SIZE` → `may_have_holes = true`.
  - Last block → `tail_offset = Some((phys_blk, used_bytes))`.
- Returns all three values for O(1) subsequent inserts/deletes and zero-hash `list_dir`.

---

## Insertion slot finding (`find_dir_insert_slot`)

```text
find_dir_insert_slot(parent_id, parent_inode, needed_space):
  1. Read cached `(tail_offset, may_have_holes)` from shard (no write lock).
  2. Check tail block (last logical block):
     - If `tail_offset` valid and space available → return it (O(1) common case).
  3. If `!may_have_holes || num_blocks <= 1` → no holes possible, return `None` (allocate new block).
  4. Otherwise scan earlier blocks (0..num_blocks-2):
     - Find first block with `insert_offset + needed_space <= BLOCK_SIZE`.
     - Track `any_hole_remaining` for `may_have_holes` update.
  5. Return `(slot, all_earlier_full)` where `all_earlier_full = !any_hole_remaining`.
```

---

## Cache interactions on mutation

### Insert (`dir_cache_record_insert`)

```rust
pub(super) fn dir_cache_record_insert(
    parent_id, name, stored_name, stored_hash, new_inode_id, written_blk, next_tail, all_earlier_full
) {
    if let Some(ix) = write_shard(parent_id).get_mut(&parent_id) {
        if encrypted { ix.plain.insert(name, (new_inode_id, hash(name))); }
        ix.stored.insert(stored_name, (new_inode_id, written_blk, stored_hash));
        if encrypted && ix.complete && ix.plain.len() == ix.stored.len() { ix.plain_complete = true; }
        if let Some(tail) = next_tail { ix.tail_offset = Some(tail); }
        if all_earlier_full { ix.may_have_holes = false; }
    }
}
```

### Delete (`dir_cache_record_remove`)

```rust
pub(super) fn dir_cache_record_remove(
    parent_id, name, matched_name, phys_blk
) {
    if let Some(ix) = write_shard(parent_id).get_mut(&parent_id) {
        ix.plain.remove(name);
        ix.stored.remove(matched_name);
        ix.may_have_holes = true;                 // deletion creates a hole
        if ix.tail_offset == Some((phys_blk, _)) { ix.tail_offset = None; }
    }
}
```

---

## Kani formal verification

The following components have exhaustive Kani proofs:

- **`BlockPath`** ([`src/inode.rs#L154-L210`](repo://src/inode.rs#L154-L210)): Round-trip invertibility for all `usize` indices, tier boundary correctness, slot bounds safety (both 512 and 511 fanout).
- **`ChunkEntry`** ([`src/inode.rs#L212-L260`](repo://src/inode.rs#L212-L260)): Field isolation, state predicate exclusivity, round-trip encoding.
- **`Inode::new`** ([`src/inode.rs#L262-L290`](repo://src/inode.rs#L262-L290)): Zero-initialization for both file and directory modes.
- **Directory lookups** ([`src/directory.rs`](repo://src/directory.rs) Kani module): Memory safety on corrupt blocks, hash filter soundness, `dir_block_count` correctness, SipHash panic-freedom.
- **`ParentIndex`** ([`src/directory.rs`](repo://src/directory.rs) Kani): Fast-slot collision safety, epoch-gated stale observation rejection, fallback preservation.
- **Caches** ([`src/disk/caches.rs`](repo://src/disk/caches.rs) Kani): Shard index bounds, `CachePadded` alignment (128-byte).

---

## Cross-references

- [Block Allocation](../architecture/block_allocation.md) — `get_or_alloc_block`, `try_resolve_logical_block_id`, bitmap management.
- [Compression and Filters](../architecture/compression_and_filters.md) — seekable 64K chunked compression pipeline, filter flags.
- [Encryption](../architecture/encryption.md) — master key hierarchy, Argon2id KDF, payload encryption schemes, filename SIV.
- [Superblock and Layout](../architecture/superblock_and_layout.md) — filesystem geometry, format versioning, inode table placement.
- [Disk Manager and Persistence](../architecture/disk_manager_and_persistence.md) — journaled mutations, block allocation, cache invalidation.
