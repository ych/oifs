---
type: architecture
title: Inode Layout and Multi-Block Directories
description: Detailed specification of OIFS's 256-byte inode structure (format v2), directory entry format with filename encryption, block pointer hierarchy (BlockPath), multi-block directory structure with SipHash-2-4 indexing, and directory cache interactions.
tags: [inode, directory, directory-entry, block-pointers, filetype, kani-verified, chunked-compression, encryption]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-04T06:48:39.641Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-04T06:48:39.641Z" }
---

## Responsibility and ownership

The inode and directory subsystem defines the structural foundation of the OIFS filesystem across these modules:

- [`src/inode.rs`](repo://src/inode.rs): Defines the 256-byte fixed-size [`Inode`](repo://src/inode.rs#L33-L69) struct, the [`FileType`](repo://src/inode.rs#L10-L15) discrimination model, block pointer tiers, encryption nonces, filter flags, chunked compression support, `ChunkEntry` bit layout, and `BlockPath` addressing.
- [`src/inode_format.rs`](repo://src/inode_format.rs): Implements deterministic on-disk encoding/decoding for the **format v2** 256-byte inode record (`INODE_SLOT_SIZE = 256`), including the frozen field layout `[0..166)`, `record_version` at offset 166, `flags` (u32) at offset 167, CRC32C at offset 171, and zero-filled padding to byte 256. Legacy v1 (`bincode`) decoding is retained for backward compatibility.
- [`src/directory.rs`](repo://src/directory.rs): Defines the on-disk variable-length [`DirectoryEntry`](repo://src/directory.rs#L5-L10) record format, streaming [`DirectoryIterator`](repo://src/directory.rs#L84-L93), and zero-allocation lookup algorithms ([`find_entry_in_block`](repo://src/directory.rs#L211-L232), [`find_entry_in_block_with_hash`](repo://src/directory.rs#L170-L208), [`find_insert_offset_in_block`](repo://src/directory.rs#L234-L250)). Also provides SipHash-2-4 filename hashing for fast filtering.
- [`src/disk/caches.rs`](repo://src/disk/caches.rs): Defines [`DirIndex`](repo://src/disk/caches.rs#L301-L328) with `stored` (on-disk ciphertext) and `plain` (plaintext) maps, cold-scan promotion threshold (`DIR_INDEX_BUILD_AFTER_SCANS = 8`), `may_have_holes` and `tail_offset` for O(1) inserts, and the 32-shard [`ShardedDirCache`](repo://src/disk/caches.rs#L353-L395) using Fibonacci hashing.
- [`src/encryption.rs`](repo://src/encryption.rs): Implements deterministic filename encryption via 192-bit SIV nonce (`derive_filename_siv_nonce`), XChaCha20-Poly1305 AEAD with `parent_inode` bound in AAD (`filename_aad_stack`), and Base64URL `_e_` prefix encoding. Legacy v1 (12-byte nonce) fallback is supported. Encryption v3 uses RFC 8452 `AES-256-GCM-SIV` with per-directory nonces.
- [`src/fuse.rs`](repo://src/fuse.rs): Implements UTF-8 NFD→NFC filename normalization for macOS FUSE compatibility, filtering macOS metadata filenames (`._*`, `.DS_Store`, etc.), and providing the FUSE VFS layer backed by `DiskManager`.
- [`src/superblock.rs`](repo://src/superblock.rs): Manages filesystem layout, format versioning (`format_version`), and inode table placement. Controls whether inodes use legacy v1 or fixed v2 format via `inode_record_version_for()`.
- [`src/disk.rs`](repo://src/disk.rs): Implements inode lookup (`dir_lookup`), directory index building (`build_dir_index`), insertion slot finding (`find_dir_insert_slot`), and journaled entry creation (`create_entry_journaled`).

---

## The 256-byte Inode structure (format v2)

Every file and directory in OIFS is represented by an [`Inode`](repo://src/inode.rs#L33-L69) stored within the contiguous Inode Table starting at `superblock.inode_table_block`. The on-disk format is **format v2**: a deterministic 256-byte record (`INODE_SLOT_SIZE = 256`) with frozen field offsets `[0..166)`, a `record_version` byte at offset 166, `flags` (u32) at offset 167, CRC32C at offset 171, and zero padding to byte 256. The in-memory `#[repr(C)]` struct mirrors this layout.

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
    /// Direct block pointers (10 blocks) + single indirect (blocks[10]) + double indirect (blocks[11])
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

    /// Extended inode flags (e.g. INODE_FLAG_SEEKABLE_64K)
    pub flags: u32,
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
| 158–165| 8    | `triple_indirect` | Triple indirect block pointer |

### Versioned tail (offsets `[166..256)`)

| Offset | Size | Field | Description |
|--------|------|-------|-------------|
| 166    | 1    | `record_version` | 2 = no CRC, 3 = includes CRC32C over `[0..171)` |
| 167–170| 4    | `flags` | Extended inode flags (e.g. `INODE_FLAG_SEEKABLE_64K`) |
| 171–174| 4    | `crc32c` | CRC32C checksum over bytes `[0..171)` when `record_version == 3` |
| 175–255| 81   | padding | Zero-filled reserved space for future additive fields |

**Versioning rules:** Offsets `[0..166)` are frozen for all revisions ≥ 2. New fields may only be appended into the reserved tail `[167..256)`. The split between superblock `format_version` (selects decoder family: v1 `bincode` vs v2+ fixed record) and in-slot `record_version` (selects revision within the fixed family) allows lazy per-record migration.

### FileType

```rust
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum FileType {
    File,
    Directory,
}
```

The discriminant is a single byte: `0 = File`, `1 = Directory`. The v2 decoder rejects unknown tags rather than guessing.

---

## Block pointer hierarchy & BlockPath addressing

An inode can address up to ~513 GB at 4 KB blocks via a 4-tier pointer tree:

| Tier | Location | Capacity | Logical range |
|------|----------|----------|---------------|
| Direct | `blocks[0..9]` | 10 blocks | 0–9 |
| Single indirect | `blocks[10]` → 512 slots | 512 blocks | 10–521 |
| Double indirect | `blocks[11]` → 512 × 512 slots | 262,144 blocks | 522–262,665 |
| Triple indirect | `triple_indirect` → 512 × 512 × 512 slots | 134,217,728 blocks | 262,666–134,480,393 |

Constants:
- `DIRECT_BLOCKS = 10`
- `PTRS_PER_BLOCK = 512` (4096 / 8)
- `MAX_LOGICAL_BLOCKS = 10 + 512 + 512² + 512³ = 134,480,394`

### BlockPath

[`BlockPath`](repo://src/inode.rs#L123-L148) is a type-safe decomposition of a logical block index into the exact slot indices at each level:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockPath {
    Direct(usize),              // inode.blocks[i]
    Single(usize),              // inode.blocks[10] -> slot i
    Double(usize, usize),       // inode.blocks[11] -> slot a -> slot b
    Triple(usize, usize, usize) // inode.triple_indirect -> slot a -> slot b -> slot c
}
```

Key methods:
- `BlockPath::from_logical(idx)` — decomposes a logical index; returns `None` past the addressable limit.
- `BlockPath::to_logical()` — inverse, reconstructs the logical index.
- `BlockPath::slots_in_bounds()` — validates every slot index is within bounds for its level.

Both the Kani harness (`proof_block_path_roundtrip_all_indices`) and dense unit tests verify that the decomposition is exact and invertible for every possible logical block index.

### Block traversal

[`for_each_inode_block_with_reader`](repo://src/disk.rs#L3994-L4114) walks the pointer tree without materialising full intermediate vectors. It accepts callbacks for:
- `fill_ptrs(backing, block_id, max_entries, out)` — reads up to `max_entries` u64 block pointers from an indirect block.
- `accept_leaf_data(block_id)` — filters which leaf blocks (data or compressed chunks) to visit.
- `visit(block_id)` — called for every indirect block and accepted leaf.

This is used by the journal, defragmenter, and cache invalidation to collect all physical blocks owned by an inode.

---

## ChunkEntry — Seekable 64 KB compressed chunks

When `inode.flags & INODE_FLAG_SEEKABLE_64K != 0`, each 64-bit slot in `blocks[0..12]` (and indirect blocks) represents a **64 KB logical chunk** rather than a single 4 KB block. This enables random-access reads on compressed files.

```rust
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ChunkEntry(pub u64);

impl ChunkEntry {
    pub const FLAG_EMPTY: u8 = 0;
    pub const FLAG_COMPRESSED: u8 = 1;
    pub const FLAG_RAW: u8 = 2;

    pub fn new(start_block: u32, block_count: u8, flags: u8, compressed_len: u16) -> Self { ... }
    pub fn start_block(&self) -> u32 { ... }
    pub fn block_count(&self) -> u8 { ... }
    pub fn flags(&self) -> u8 { ... }
    pub fn compressed_len(&self) -> u16 { ... }
    pub fn is_empty(&self) -> bool { ... }
    pub fn is_compressed(&self) -> bool { ... }
    pub fn is_raw(&self) -> bool { ... }
}
```

Bit layout (64 bits):
- `bits [0..32)`: `start_block: u32` — physical start block on disk
- `bits [32..40)`: `block_count: u8` — number of contiguous 4 KB blocks allocated (1..16)
- `bits [40..48)`: `flags: u8` — `FLAG_EMPTY` / `FLAG_COMPRESSED` / `FLAG_RAW`
- `bits [48..64)`: `compressed_len: u16` — exact compressed byte length (≤ 65 535)

State predicates are mutually exclusive; an all-zero word decodes to `FLAG_EMPTY`.

---

## Inode flags

| Flag | Value | Meaning |
|------|-------|---------|
| `INODE_FLAG_SEEKABLE_64K` | `0x0001` | File uses seekable 64 KB chunked compression; `blocks` and indirect slots hold `ChunkEntry` values. |

Additional flags may be added in the reserved tail without moving existing fields.

---

## Directory entry format (on-disk)

A directory is a sequence of variable-length records packed into 4 KB blocks. Each record:

```
[inode: u64][hash: u64][name_len: u16][name: [u8; name_len]]
```

- `inode` — target inode ID (little-endian)
- `hash` — 64-bit SipHash-2-4 of the **stored** filename (plaintext on unencrypted FS; `_e_` ciphertext on encrypted FS). Zero for legacy entries.
- `name_len` — filename length in bytes (≤ 255)
- `name` — UTF-8 filename bytes (no NUL, no `/`, no `\`, not `.` or `..`)

`DirectoryEntry::MAX_FILENAME_LEN = 255`.

`validate_filename` enforces these rules on write; `deserialize_from` re-validates on read.

---

## SipHash-2-4 filename hashing

[`hash_filename`](repo://src/directory.rs#L143-L196) computes a deterministic 64-bit SipHash-2-4 over the raw filename bytes using fixed keys:

```rust
let k0 = 0x0706050403020100u64;
let k1 = 0x0f0e0d0c0b0a0908u64;
```

The hash is stored in the directory entry and used as a fast filter: `find_entry_in_block_with_hash` compares the stored hash against `hash_filename(target)` and skips string comparison on mismatch. A stored hash of `0` (legacy entries) always passes the filter.

The algorithm is panic-free for all inputs (proven by Kani: `proof_hash_filename_panic_free`).

---

## Zero-allocation directory block operations

All lookup, insertion offset, and removal functions operate on `&[u8]` / `&mut [u8]` directory block slices with **zero heap allocations**:

| Function | Purpose |
|----------|---------|
| `find_entry_in_block(slice, name)` | Linear scan, exact string match |
| `find_entry_in_block_with_hash(slice, name, hash)` | Hash-filtered scan |
| `find_insert_offset_in_block(slice)` | Returns offset of first free space (after last entry or at `len == 0` sentinel) |
| `remove_entry_in_block_bytes(slice, name, hash)` | In-place removal + compaction + tail zeroing; returns removed inode ID |
| `has_valid_entry_in_block(slice)` | Boolean check for any valid entry |
| `for_each_valid_inode_in_block(slice, f)` | Visitor for `fsck` |

---

## Multi-block directories

A directory may span multiple 4 KB blocks. The number of blocks is derived from the directory inode:

```rust
pub fn dir_block_count(size: u64, first_block: u64, block_size: u64) -> usize {
    if size == 0 {
        usize::from(first_block != 0)  // Legacy single-block directories
    } else {
        (size.div_ceil(block_size) as usize).min(MAX_DIR_BLOCKS)
    }
}
```

`MAX_DIR_BLOCKS = 65_536` (256 MB directory table, millions of files).

Logical block index → physical block ID resolution is via `resolve_logical_block_id(backing, inode, blk_idx)` which walks the inode's pointer tree using `BlockPath`.

---

## Directory index cache (DirIndex + ShardedDirCache)

### DirIndex

```rust
pub(crate) struct DirIndex {
    pub(crate) complete: bool,              // Full on-disk scan done
    pub(crate) plain_complete: bool,        // Every stored entry also in plain
    pub(crate) cold_scans: u32,             // Negative scans since last promotion
    pub(crate) may_have_holes: bool,        // Earlier blocks may have free space from deletions
    pub(crate) tail_offset: Option<(u64, u16)>, // (phys_block_id, next_insert_offset) for tail block
    pub(crate) stored: FxHashMap<String, (u64, u64, u64)>, // stored_name -> (inode, phys_block, stored_hash)
    pub(crate) plain: FxHashMap<String, (u64, u64)>,       // plaintext_name -> (inode, plain_hash)
}
```

- `stored` maps the **on-disk** name (ciphertext on encrypted FS) to `(inode_id, physical_block_id, stored_hash)`.
- `plain` maps the **plaintext** name to `(inode_id, plain_hash)` and exists only on encrypted filesystems to avoid re-encrypting the name on every cache hit.
- `plain_complete` becomes true when `plain.len() == stored.len()` and `complete == true`.

### Promotion logic

A directory starts with an empty index. On each `dir_lookup`:

1. **Cache hit** (in `stored` or `plain`) → return immediately.
2. **Complete index miss** (`complete == true`) → return `None` (authoritative negative).
3. **First touch** (no index entry yet) → build **complete index** in one pass via `build_dir_index` (scans all directory blocks), populate `stored`/`plain`/`may_have_holes`/`tail_offset`, set `complete = true`, then answer from the new index.
4. **Cold targeted scan** (index exists but incomplete) → scan on-disk blocks for the name using the stored hash. Increment `cold_scans`.
   - If **not found** OR `cold_scans + 1 >= DIR_INDEX_BUILD_AFTER_SCANS (8)`, build the complete index **outside the shard write lock** and promote.
   - If **found**, cache the hit in `stored` (and `plain` if encrypted) without promoting.

This ensures:
- First negative lookup → full scan once, then all subsequent misses are O(1).
- Repeated cold scans (≤ 7) are fast targeted scans; the 8th triggers a full index.
- On encrypted FS, `plain` is populated on positive hits to avoid re-encryption.

### ShardedDirCache

```rust
pub(crate) const NUM_DIR_CACHE_SHARDS: usize = 32;
```

32 independent `RwLock<FxHashMap<u64, DirIndex>>` shards. Shard index = Fibonacci hash:
```rust
(dir_inode_id.wrapping_mul(0x517cc1b727220a95) as usize) & 31
```

This eliminates cross-directory lock contention: `build_dir_index`, `list_dir` promotion, `create_file`/`delete_file` cache maintenance on one directory never stall concurrent `lookup`/`resolve_path`/`list_dir` on other directories.

---

## Filename encryption

### v2 (XChaCha20-Poly1305 SIV)

On encrypted filesystems (`encryption_version = 2`), directory entries store the **deterministically encrypted** filename with prefix `_e_`:

```
_e_<Base64URL( [24-byte XNonce] || [ciphertext] || [16-byte Poly1305 tag] )>
```

**Nonce derivation (SIV):**
```
nonce = BLAKE2b-512(
    "OIFS_SIV_FILENAME_V2_XCHACHA20" || filename_siv_key || parent_inode (le) || plaintext_name
)[0..24]
```

**Associated data (AAD):** `filename_aad_stack(parent_inode)` = `[AAD_KIND_FILENAME(0x03) || "OIFS-AAD-v1" || parent_inode (le)]` (20 bytes).

This binds the ciphertext to the parent directory: a ciphertext copied to another directory fails authentication.

**Legacy v1 fallback** (12-byte `ChaCha20Poly1305` nonce) is supported only when `encryption_version < 2`.

### v3 (AES-256-GCM-SIV)

When `encryption_version = 3` (default for new images), filenames use RFC 8452 `AES-256-GCM-SIV`:

```
_e_<Base64URL( [ciphertext] || [16-byte tag] )>
```

- **Nonce:** `filename_aes_gcmsiv_nonce(parent_inode)` = `"OFN3" || parent_inode (le)` (12 bytes, deterministic per directory).
- **AAD:** Same `filename_aad_stack(parent_inode)`.
- **Key:** Domain-separated `aes_filename_key` from `EncryptionKey`.

No fallback to v1/v2; v3 filenames are authenticated exclusively by `AES-256-GCM-SIV`.

### Lookup on encrypted FS

`dir_lookup` encrypts the plaintext query name via `stored_filename` (which calls `encrypt_filename_for_scheme` with the current `encryption_version`) and searches the `stored` map (ciphertext keys). On cache hit, the plaintext→`(inode, plain_hash)` mapping is added to `plain` to avoid re-encryption on subsequent accesses.

---

## Reverse parent directory index (ParentIndex)

[`ParentIndex`](repo://src/directory.rs#L537-L672) provides O(1) `parent_of(child_inode)` for FUSE `..` resolution and NFSv3 `READDIRPLUS`.

```rust
pub(crate) struct ParentIndex<const SLOTS: usize> {
    parent_map: RwLock<FxHashMap<u64, u64>>,          // authoritative fallback
    fast_parents: Box<[AtomicU64; SLOTS]>,            // direct-mapped wait-free slots
    mutation_epoch: CachePadded<AtomicU64>,           // monotonic counter
}
```

- **Fast path:** `(child, parent)` packed into `u64` if both fit in `u32`. Slot index = `child & (SLOTS - 1)`. `parent_of` reads the atomic slot; if it matches `child`, returns `parent` with no lock.
- **Collision handling:** If a different `child` hashes to the same slot, the pair falls back to `parent_map` under `RwLock`.
- **Stale observation rejection:** `record_observed(child, parent, obs_epoch)` commits the observation only if `mutation_epoch == obs_epoch`, preventing concurrent `mkdir`/`rmdir`/`rename` from being overwritten.
- **Safe deletion:** `forget_authoritative` clears the fast slot only if it still belongs to `child` (`fast_slot_should_clear`), never clobbering a slot-colliding sibling.

`DEFAULT_FAST_PARENT_SLOTS = 1024`.

---

## Inode format encoding/decoding (format v1 vs v2)

### Format v1 (legacy, `bincode`)

- Packed encoding, 4-byte enum discriminant.
- ~169 bytes, **not** matching the 176-byte `#[repr(C)]` in-memory layout.
- Read-only: `decode_v1` kept for backward compatibility; new writes use v2 once superblock `format_version >= 2`.

### Format v2 (fixed 256-byte record)

- Deterministic little-endian scalar encoding, 1-byte file-type tag.
- Zero-filled padding from byte 166 to 255.
- `encode_v2` / `decode_v2` / `encode_for` / `decode_for` dispatch on superblock `format_version`.
- CRC32C over `[0..171)` when `record_version == 3` (detects any single-bit flip; Kani-proven: `proof_inode_v3_crc32c_detects_any_single_bit_flip`).
- Forward compatible: decoder ignores unknown higher `record_version` bytes and reserved tail.

---

## Inode lookup path in disk.rs

The core lookup function is [`dir_lookup`](repo://src/disk.rs#L2711-L2852) (internal to `DiskManagerInner`). It takes a `DiskManagerInner` read guard, parent inode ID, and plaintext name, and returns `Result<Option<u64>, DiskManagerError>`.

**Algorithm:**
1. **Fast path** — Check shard read lock for cached `DirIndex`. On hit, return `inode_id` from `stored` (unencrypted) or `plain` (encrypted). If index is `complete` (and `plain_complete` on encrypted FS), return authoritative `None` on miss.
2. **Read parent inode** — Verify it's a directory.
3. **Compute stored name** — `stored_filename` encrypts the name if FS is encrypted.
4. **Complete index check** — If a complete index exists (but `plain_complete` false on encrypted FS), check `stored` map; return hit or authoritative miss.
5. **First-touch unindexed directory** — If no index entry exists, call `build_dir_index` (single full scan of all directory blocks), populate `stored`/`plain`/`may_have_holes`/`tail_offset`, set `complete = true`, answer from new index.
6. **Targeted on-disk scan** — Scan directory blocks via `locate_entry_in_dir` using the stored hash filter. Returns `(inode_id, physical_block_id, hash)` on hit.
7. **Promotion decision** — If miss OR `cold_scans + 1 >= 8`, build full index **outside write lock** via `build_dir_index`.
8. **Write-lock update** — Increment `cold_scans`, install promoted index if any, cache positive hit in `stored`/`plain`.
9. **Return** `found` inode ID or `None`.

This path is exercised by `create_entry_journaled` (re-verifies no collision under write lock), `delete_file`, `resolve_path`, and FUSE `lookup`.

---

## Key constants reference

| Constant | Value | Location |
|----------|-------|----------|
| `INODE_SLOT_SIZE` | 256 | `src/inode_format.rs` |
| `INODE_V2_PAYLOAD_LEN` | 166 | `src/inode_format.rs` |
| `INODE_V2_RECORD_VERSION` | 3 (CRC) | `src/inode_format.rs` |
| `DIR_INDEX_BUILD_AFTER_SCANS` | 8 | `src/disk/caches.rs` |
| `NUM_DIR_CACHE_SHARDS` | 32 | `src/disk/caches.rs` |
| `MAX_DIR_BLOCKS` | 65,536 | `src/directory.rs` |
| `DIRECT_BLOCKS` | 10 | `src/inode.rs` |
| `PTRS_PER_BLOCK` | 512 | `src/inode.rs` |
| `MAX_LOGICAL_BLOCKS` | 134,480,394 | `src/inode.rs` |
| `CHUNK_SIZE_64K` | 65,536 | `src/inode.rs` |
| `INODE_FLAG_SEEKABLE_64K` | 0x0001 | `src/inode.rs` |
| `FILENAME_ENC_PREFIX` | `"_e_"` | `src/encryption.rs` |
| `ENCRYPTION_SCHEME_AES256_GCM_V3` | 3 | `src/encryption.rs` |
