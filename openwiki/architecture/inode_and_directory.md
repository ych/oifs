---
type: architecture
title: Inode Layout & Directory Structure
description: Detailed specification of OIFS's 256-byte inode v5 layout (format v5), directory entry format with SIV-encrypted filenames, BlockPath addressing (direct/indirect/double/triple), multi-block directories with SipHash-2-4 indexing, sharded directory cache (32 shards), and promotion logic.
tags: [inode, directory, block-pointers, directory-entry, encryption, kani-verified, chunked-compression, xattr]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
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
  - id: openwiki-source-e3c399d7c7c16fff21ed2fd0
    resource: repo://src/inode_format.rs
  - id: openwiki-source-bc305a37042018e1ebd6d860
    resource: repo://src/inode.rs
  - id: openwiki-source-520c905a80f094c7914b4036
    resource: repo://src/xattr.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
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
| 9–16   | 8    | `compressed_size` | Physical size on disk (0 when stored raw) |
| 17–24  | 8    | `created_at` | Unix epoch seconds |
| 25–32  | 8    | `modified_at` | Unix epoch seconds |
| 33–128 | 96   | `blocks` | 12 × u64 direct block pointers (block ID 0 = unallocated) |
| 129    | 1    | `encrypted` | 0 = plaintext, 1 = encrypted |
| 130–153| 24   | `encryption_nonce` | XChaCha20-Poly1305 file nonce (24 bytes) |
| 154    | 1    | `filter_typesize` | Element size for shuffle/delta filters (0,1,2,4,8) |
| 155    | 1    | `filter_delta` | Delta encoding applied |
| 156    | 1    | `filter_shuffle` | Byte shuffle applied |
| 157    | 1    | `filter_bitshuffle` | Bit shuffle applied |
| 158–165| 8    | `triple_indirect` | Triple-indirect block pointer (files > 1GB) |

### Versioned tail region (offsets `[166..256)`)

| Offset | Size | Field | Introduced in `record_version` |
|--------|------|-------|--------------------------------|
| 166    | 1    | `record_version` | 2 |
| 167–170| 4    | `flags` | 3 |
| 171–174| 4    | `crc32c` | 3 |
| 175–182| 8    | `xattr_block` | 4 |
| 183–190| 8    | `generation` | 5 |
| 191–255| 65   | **zero padding** | — |

**Record versions:**
- `2` (`INODE_V2_RECORD_VERSION_NO_CRC`): Original fixed 256-byte layout, no CRC.
- `3` (`INODE_V2_RECORD_VERSION`): Adds `flags` + CRC32C over `[0..171)`.
- `4` (`INODE_V2_RECORD_VERSION_XATTR`): Adds `xattr_block` at `[175..183)`; CRC covers `[0..171)` + `[175..183)`.
- `5` (`INODE_V2_RECORD_VERSION_GENERATION`): Adds `generation` at `[183..191)`; CRC covers `[0..171)` + `[175..191)`.

The CRC32C is computed via `crate::journal::crc32c` (hardware-accelerated on supported platforms). Decoding verifies the checksum matching the record's version; mismatch returns `InodeFormatError::ChecksumMismatch`.

---

## Block addressing: BlockPath

OIFS uses a four-tier block pointer tree rooted in the inode. `BlockPath` (an enum in [`src/inode.rs`](repo://src/inode.rs#L349-L427)) encodes the exact location of a logical block:

```rust
pub enum BlockPath {
    Direct(usize),              // inode.blocks[i], i < 10
    Single(usize),              // inode.blocks[10] -> slot i, i < 512 (or 511 with CRC)
    Double(usize, usize),       // inode.blocks[11] -> slot a -> slot b
    Triple(usize, usize, usize) // inode.triple_indirect -> slot a -> slot b -> slot c
}
```

**Pointers per indirect block:**
- **Legacy (no CRC):** 512 u64 pointers (PTRS_PER_BLOCK)
- **With CRC (`FEATURE_INCOMPAT_METADATA_CRC`):** 511 pointers + 8-byte `OIND` + CRC32C trailer (PTRS_PER_BLOCK_CRC)

**Addressing capacity (with 512 fanout):**
| Tier | Logical block range | Capacity |
|------|---------------------|----------|
| Direct | 0–9 | 10 blocks |
| Single | 10–521 | 512 blocks |
| Double | 522–262,655 | 512² blocks |
| Triple | 262,656–~134M | 512³ blocks |

Total addressable logical blocks ≈ 134 million → **~513 GiB** at 4 KiB blocks.

`BlockPath::from_logical(idx)` decomposes a logical block index; `path.to_logical()` reconstructs it. Both are Kani-verified for round-trip correctness and bounds.

---

## Chunked compression: ChunkEntry

When `INODE_FLAG_SEEKABLE_64K` is set in `flags`, each 64-bit slot in `blocks[0..12]` (and indirect blocks) represents a **64 KiB logical chunk** rather than a single 4 KiB block. The packed 64-bit layout ([`src/inode.rs#L107-L159`](repo://src/inode.rs#L107-L159)):

```
bits  [0..32)  : start_block  (u32)   — physical start block on disk
bits  [32..40) : block_count  (u8)    — contiguous 4 KiB blocks allocated (1..16)
bits  [40..48) : flags        (u8)    — 0=EMPTY, 1=COMPRESSED, 2=RAW
bits  [48..64) : compressed_len (u16) — exact compressed byte length (≤ 65535)
```

```rust
#[repr(transparent)]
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

A zero `ChunkEntry` is an empty/sparse hole. Maximum per-chunk physical size is 16 blocks × 4 KiB = 64 KiB, matching the logical chunk size, so a compressed chunk never expands.

---

## Directory entry format

On-disk directory entries are variable-length records packed sequentially in 4 KiB directory blocks ([`src/directory.rs`](repo://src/directory.rs#L5-L10)):

```
[0..8)     u64  inode_id           (little-endian)
[8..16)    u64  hash               (SipHash-2-4 of plaintext name, or 0 for legacy)
[16..18)   u16  name_len           (0 = end of entries in this block)
[18..18+len)  UTF-8 filename bytes (no NUL, max 255 bytes)
```

```rust
pub struct DirectoryEntry {
    pub inode: u64,
    pub hash: u64,
    pub name: String,
}
const MAX_FILENAME_LEN: usize = 255;
```

**Serialization** writes the four fields directly into a `Write` impl; **deserialization** reads sequentially until a zero `name_len` or EOF. `DirectoryIterator` streams entries from a raw block slice.

**Filename validation** rejects empty names, `.` and `..`, path separators (`/` `\`), NUL bytes, and names > 255 bytes.

---

## SipHash-2-4 filename hashing

OIFS uses deterministic 64-bit SipHash-2-4 with fixed keys for fast directory entry filtering ([`src/directory.rs#L96-L158`](repo://src/directory.rs#L96-L158)). The hash is stored in the directory entry to avoid string comparisons for mismatched hashes.

```rust
pub fn hash_filename(name: &str) -> u64 { hash_filename_bytes(name.as_bytes()) }
pub fn hash_filename_bytes(bytes: &[u8]) -> u64 { /* SipHash-2-4 with k0=0x0706050403020100, k1=0x0f0e0d0c0b0a0908 */ }
```

**Lookup functions** ([`src/directory.rs#L170-L250`](repo://src/directory.rs#L170-L250)):
- `find_entry_in_block(slice, target_name)` — scans sequentially, compares names directly.
- `find_entry_in_block_with_hash(slice, target_name, target_hash)` — skips entries whose stored hash ≠ target_hash (unless either is 0 for legacy compatibility).
- `find_insert_offset_in_block(slice)` — finds the first zero `name_len` (append position).

All three are zero-allocation and operate on raw `&[u8]` slices.

---

## Multi-block directories & checksummed directory blocks

Directories can span multiple 4 KiB blocks (up to `MAX_DIR_BLOCKS = 65,536` → 256 MiB directory table). The number of blocks is derived from the directory inode's `size` and first block pointer:

```rust
pub fn dir_block_count(size: u64, first_block: u64, block_size: u64) -> usize {
    if block_size == 0 { return 0; }
    if size == 0 { usize::from(first_block != 0) }
    else { (size.div_ceil(block_size) as usize).min(MAX_DIR_BLOCKS) }
}
```

When `FEATURE_INCOMPAT_METADATA_CRC` is enabled, each directory block carries an 8-byte trailer at offset 4088 (`DIR_BLOCK_DATA_LIMIT_CRC`):

```
[4088..4092) "ODIR" magic
[4092..4096) CRC32C over [0..4092)
```

`seal_dir_block` / `verify_dir_block` write/check this trailer. `dir_block_payload_slice` returns the valid entry window (either full block or up to the trailer).

---

## In-memory directory index: DirIndex & ShardedDirCache

To avoid repeated full-directory scans, OIFS maintains a per-directory in-memory index in a **32-shard sharded cache** ([`src/disk/caches.rs#L301-L395`](repo://src/disk/caches.rs#L301-L395)).

### DirIndex structure

```rust
pub struct DirIndex {
    pub complete: bool,            // true once every on-disk entry is in `stored`
    pub plain_complete: bool,      // true once `plain` mirrors `stored` (encrypted FS)
    pub cold_scans: u32,           // number of targeted scans since last promotion
    pub may_have_holes: bool,      // true if earlier blocks may have free space from deletions
    pub tail_offset: Option<(u64, u16)>, // (phys_block_id, next_insert_offset) for O(1) appends
    pub stored: FxHashMap<String, (u64, u64, u64)>, // ciphertext name -> (inode, phys_block, stored_hash)
    pub plain: FxHashMap<String, (u64, u64)>,       // plaintext name -> (inode, plain_hash) [encrypted only]
}
```

- `stored` maps the **on-disk name** (ciphertext `_e_...` on encrypted filesystems) to `(inode_id, physical_block_id, stored_hash)`.
- `plain` (encrypted FS only) maps **plaintext name** to `(inode_id, plain_hash)` so lookups/inserts skip re-encryption.
- `tail_offset` caches the append position in the last block for O(1) inserts.
- `may_have_holes` tracks whether earlier blocks (`0..num_blocks-1`) might have free space from deletions.

### Promotion logic

A directory is promoted to `complete = true` (full in-memory index) when **any** of these conditions triggers during `dir_lookup` ([`src/disk.rs#L4161-L4182`](repo://src/disk.rs#L4161-L4182)):

1. **Negative lookup** — the name was not found (`found.is_none()`).
2. **Cold-scan threshold** — `cold_scans + 1 >= DIR_INDEX_BUILD_AFTER_SCANS` (default 8).
3. **Large directory** — inode has `INODE_FLAG_LARGE_DIR` set, or `dir_num_blocks > LARGE_DIR_BLOCK_THRESHOLD` (4 blocks).

On first-touch of an unindexed directory, `build_dir_index` performs a single full scan and promotes immediately (no transitional scans). The cold-scan counter increments only for directories that already have a partial index.

### ShardedDirCache

```rust
const NUM_DIR_CACHE_SHARDS: usize = 32;
type DirCacheShard = CachePadded<RwLock<FxHashMap<u64, DirIndex>>>;

pub struct ShardedDirCache {
    shards: Box<[DirCacheShard]>,
    counters: Box<[CachePadded<CacheShardCounters>]>,
    num_shards: usize,
}
```

Shard selection uses **64-bit Fibonacci hashing** for near-uniform distribution:

```rust
fn shard_idx(inode_id: u64) -> usize {
    ((inode_id.wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 59) as usize & 31
}
```

This ensures that cold indexing, `list_dir` promotion, or `create_file`/`delete_file` cache maintenance on one directory never stalls concurrent `lookup`, `resolve_path`, or `list_dir` operations on other directories.

---

## Extended attributes (xattrs)

Each inode with one or more xattrs points `Inode::xattr_block` to a single 4 KiB block ([`src/xattr.rs`](repo://src/xattr.rs)):

**Plaintext block (`OXAT`):**
```
[0..4)    "OXAT" magic
[4..6)    version (u16 = 1)
[6..8)    count (u16) — number of TLV entries (max 128)
[8..12)   payload_len (u32)
[12..16)  crc32c over [0..12) + payload
[16..)    TLV entries: [k_len:u16][v_len:u16][key][value]...
```

**Encrypted block (`OXAE`):**
```
[0..4)    "OXAE" magic
[4..6)    version (u16 = 1)
[6..8)    ciphertext_len (u16)
[8..32)   nonce (24 bytes)
[32..)    AEAD ciphertext (XChaCha20-Poly1305, AAD = xattr_aad_stack(inode_id))
          enclosing same TLV payload as plaintext.
```

- Maximum TLV payload: `BLOCK_SIZE - 16` (plain) or `BLOCK_SIZE - 32 - 16` (encrypted).
- Keys: non-empty UTF-8, ≤ 255 bytes, no NUL; stored in lexicographic order (`BTreeMap`).
- `XattrBlock::encode_plain_block` / `encode_encrypted_block` serialize with CRC32C; decode validates magic, version, bounds, UTF-8, duplicate keys, and trailing garbage.

---

## Filename encryption

Encrypted filesystems store directory entry names as authenticated ciphertext prefixed with `_e_`. Three schemes exist, selected by `SuperBlock::encryption_version`:

| Scheme | Constant | Algorithm | Nonce | AAD | Fallback |
|--------|----------|-----------|-------|-----|----------|
| v1 (legacy) | `ENCRYPTION_SCHEME_LEGACY = 1` | ChaCha20Poly1305 | 12-byte BLAKE2b-256 SIV (`OIFS_SIV_FILENAME_V1`) | none | — |
| v2 | `ENCRYPTION_SCHEME_CONTEXT_BOUND = 2` | XChaCha20-Poly1305 | 24-byte BLAKE2b-512 SIV (`OIFS_SIV_FILENAME_V2_XCHACHA20`) | `parent_inode` in 20-byte AAD (`kind|domain|parent_inode`) | v1 only if `encryption_version < 2` |
| v3 | `ENCRYPTION_SCHEME_AES256_GCM_V3 = 3` | RFC 8452 AES-256-GCM-SIV | 12-byte deterministic (`"OFN3" + parent_inode`) | same 20-byte AAD | **none** |

**v2 encryption flow** ([`src/encryption.rs#L1242-L1360`](repo://src/encryption.rs#L1242-L1360)):
1. Derive 192-bit SIV nonce: `BLAKE2b-512("OIFS_SIV_FILENAME_V2_XCHACHA20" || filename_siv_key || parent_inode || plaintext_name)` → take first 24 bytes.
2. AAD = `filename_aad_stack(parent_inode)` = 20-byte stack array: `b"OIFS_FILENAME_AAD_V2" + parent_inode_le`.
3. Encrypt with XChaCha20-Poly1305 using `filename_cipher_key`, SIV nonce, and AAD.
4. Output = `_e_` + Base64URL (unpadded) of `[24-byte nonce || ciphertext || 16-byte tag]`.

**v3 encryption flow** ([`src/encryption.rs#L1362-L1460`](repo://src/encryption.rs#L1362-L1460)):
1. Nonce = `"OFN3" + parent_inode_le` (12 bytes).
2. Same AAD as v2.
3. Encrypt with AES-256-GCM-SIV using `aes_filename_cipher`.
4. Output = `_e_` + Base64URL (unpadded) of `[ciphertext || 16-byte tag]` (no nonce in payload; derived deterministically).

**Decryption** ([`src/encryption.rs#L1462-L1600`](repo://src/encryption.rs#L1462-L1600)):
- v3: Re-derive nonce from `parent_inode`, decrypt with AAD, no fallback.
- v2: Decode Base64URL, extract 24-byte nonce, decrypt with AAD, **verify SIV** by re-deriving nonce from candidate plaintext and constant-time comparing to payload nonce. If `encryption_version < 2`, legacy v1 fallback attempted.

The SIV construction makes filename encryption **deterministic** (same name → same ciphertext) while binding the ciphertext to the parent directory via `parent_inode` in both nonce derivation and AAD, preventing ciphertext relocation attacks.

---

## Directory lookup control flow

```
dir_lookup(parent_id, name)
│
├─ 1. Fast cache hit (DirIndex.complete or partial hit)
│   └─ Return immediately
│
├─ 2. Read parent inode
│
├─ 3. If encrypted: encrypt_filename(name) → target_name (ciphertext)
│
├─ 4. Complete index authoritative miss (plain_complete on encrypted)
│   └─ Return None
│
├─ 5. First touch (no index entry yet):
│   └─ build_dir_index() → full scan → promote to complete → return
│
├─ 6. Targeted scan (locate_entry_in_dir)
│   └─ Scan blocks sequentially using find_entry_in_block_with_hash
│
└─ 7. Promotion decision (after scan):
    ├─ Negative lookup → promote
    ├─ cold_scans+1 >= 8 → promote
    ├─ INODE_FLAG_LARGE_DIR or blocks > 4 → promote
    └─ Else: increment cold_scans, cache positive hit only
```

`build_dir_index` ([`src/disk.rs#L3973-L4012`](repo://src/disk.rs#L3973-L4012)) reads all directory blocks, populates `stored` map, computes `may_have_holes` (earlier blocks with free space), and `tail_offset` (append position in last block). Cross-linked block detection uses a `FxHashSet` of visited physical block IDs.

---

## Key constants reference

| Constant | Value | Location |
|----------|-------|----------|
| `INODE_SLOT_SIZE` | 256 | `inode_format.rs` |
| `INODE_V2_PAYLOAD_LEN` | 166 | `inode_format.rs` |
| `DIRECT_BLOCKS` | 10 | `inode.rs` |
| `PTRS_PER_BLOCK` | 512 | `inode.rs` |
| `PTRS_PER_BLOCK_CRC` | 511 | `inode.rs` |
| `MAX_LOGICAL_BLOCKS` | ~134M | `inode.rs` |
| `CHUNK_SIZE_64K` | 64 KiB | `inode.rs` |
| `INODE_FLAG_SEEKABLE_64K` | 0x0001 | `inode.rs` |
| `INODE_FLAG_LARGE_DIR` | 0x0002 | `inode.rs` |
| `LARGE_DIR_BLOCK_THRESHOLD` | 4 | `inode.rs` |
| `DIR_INDEX_BUILD_AFTER_SCANS` | 8 | `disk/caches.rs` |
| `NUM_DIR_CACHE_SHARDS` | 32 | `disk/caches.rs` |
| `MAX_DIR_BLOCKS` | 65,536 | `directory.rs` |
| `DIR_BLOCK_DATA_LIMIT_CRC` | 4088 | `directory.rs` |
| `XATTR_MAX_ENTRIES` | 128 | `xattr.rs` |
| `XATTR_NAME_MAX` | 255 | `xattr.rs` |
| `FILENAME_ENC_PREFIX` | `"_e_"` | `encryption.rs` |
| `ENCRYPTION_SCHEME_LEGACY` | 1 | `encryption.rs` |
| `ENCRYPTION_SCHEME_CONTEXT_BOUND` | 2 | `encryption.rs` |
| `ENCRYPTION_SCHEME_AES256_GCM_V3` | 3 | `encryption.rs` |
