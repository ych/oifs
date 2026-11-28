---
type: architecture
title: Inode Layout and Multi-Block Directories
description: Detailed specification of OIFS's 256-byte inode structure (format v2), directory entry format with filename encryption, block pointer hierarchy (BlockPath), multi-block directory structure with SipHash-2-4 indexing, and directory cache interactions.
tags: [inode, directory, directory-entry, block-pointers, filetype, kani-verified, chunked-compression, encryption]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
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
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
---

## Responsibility and ownership

The inode and directory subsystem defines the structural foundation of the OIFS filesystem across these modules:

- [`src/inode.rs`](repo://src/inode.rs): Defines the 256-byte fixed-size [`Inode`](repo://src/inode.rs#L33-L69) struct, the [`FileType`](repo://src/inode.rs#L10-L15) discrimination model, block pointer tiers, encryption nonces, filter flags, chunked compression support, and `ChunkEntry` bit layout.
- [`src/inode_format.rs`](repo://src/inode_format.rs): Implements deterministic on-disk encoding/decoding for the **format v2** 256-byte inode record (`INODE_SLOT_SIZE = 256`), including the frozen field layout `[0..166)`, `record_version` at offset 166, `flags` (u32) at offset 167, CRC32C at offset 171, and zero-filled padding to byte 256. Legacy v1 (`bincode`) decoding is retained for backward compatibility.
- [`src/directory.rs`](repo://src/directory.rs): Defines the on-disk variable-length [`DirectoryEntry`](repo://src/directory.rs#L5-L10) record format, streaming [`DirectoryIterator`](repo://src/directory.rs#L84-L93), and zero-allocation lookup algorithms ([`find_entry_in_block`](repo://src/directory.rs#L211-L232), [`find_entry_in_block_with_hash`](repo://src/directory.rs#L170-L208), [`find_insert_offset_in_block`](repo://src/directory.rs#L234-L250)). Also provides SipHash-2-4 filename hashing for fast filtering.
- [`src/disk/caches.rs`](repo://src/disk/caches.rs): Defines [`DirIndex`](repo://src/disk/caches.rs#L301-L328) with `stored` (on-disk ciphertext) and `plain` (plaintext) maps, cold-scan promotion threshold (`DIR_INDEX_BUILD_AFTER_SCANS = 8`), `may_have_holes` and `tail_offset` for O(1) inserts, and the 32-shard [`ShardedDirCache`](repo://src/disk/caches.rs#L353-L395) using Fibonacci hashing.
- [`src/encryption.rs`](repo://src/encryption.rs): Implements deterministic filename encryption via 192-bit SIV nonce (`derive_filename_siv_nonce`), XChaCha20-Poly1305 AEAD with `parent_inode` bound in AAD (`filename_aad_stack`), and Base64URL `_e_` prefix encoding. Legacy v1 (12-byte nonce) fallback is supported.
- [`src/fuse.rs`](repo://src/fuse.rs): Implements UTF-8 NFD→NFC filename normalization for macOS FUSE compatibility, filtering macOS metadata filenames (`._*`, `.DS_Store`, etc.), and providing the FUSE VFS layer backed by `DiskManager`.
- [`src/superblock.rs`](repo://src/superblock.rs): Manages filesystem layout, format versioning (`format_version`), and inode table placement. Controls whether inodes use legacy v1 or fixed v2 format via `inode_record_version_for()`.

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
| 158–165| 8    | `triple_indirect` | Third-level indirect block pointer |

Offsets `[0..166)` are **frozen** for all format v2 revisions; new fields may only be appended into the reserved tail `[167..256)`.

### Versioned metadata (offsets `166..175`)

| Offset | Size | Field | Description |
|--------|------|-------|-------------|
| 166    | 1    | `record_version` | Record revision within format v2 family (`2` = no CRC, `3` = includes CRC32C) |
| 167–170| 4    | `flags` | Extended inode flags (`INODE_FLAG_SEEKABLE_64K = 0x0001`) |
| 171–174| 4    | `crc32c` | CRC32C checksum over bytes `[0..171)` when `record_version == 3` |

Bytes `175..256` are zero-filled padding. The deterministic layout guarantees reproducible on-disk images and prevents memory leaks from uninitialized `repr(C)` padding.

### Chunked compression (`INODE_FLAG_SEEKABLE_64K`)

When `flags & INODE_FLAG_SEEKABLE_64K != 0`, the inode uses **seekable 64 KB chunked compression**. Each 64-bit slot in `blocks[0..12]` (and indirect blocks) represents a 64 KB logical chunk instead of a single 4 KB block. The [`ChunkEntry`](repo://src/inode.rs#L126-L158) layout packs four fields into 64 bits:

| Bits | Field | Meaning |
|------|-------|---------|
| 0–31 | `start_block: u32` | Physical start block on disk |
| 32–39| `block_count: u8` | Contiguous 4 KB blocks allocated (1..16) |
| 40–47| `flags: u8` | `FLAG_EMPTY=0`, `FLAG_COMPRESSED=1`, `FLAG_RAW=2` |
| 48–63| `compressed_len: u16` | Exact compressed byte length (≤ 65535) |

---

## Block pointer hierarchy (`BlockPath`)

OIFS addresses file data through a four-tier pointer tree encoded in the inode. The [`BlockPath`](repo://src/inode.rs#L206-L264) enum provides a canonical decomposition of a logical block index into the pointer tree coordinates.

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 2: ...Direct: inode.blocks[i]] A ->|10..5 Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'SQS' -->
```text
flowchart TD
    A[Logical Block Index] -->|0..9| B[Direct: inode.blocks[i]]
    A -->|10..521| C[Single Indirect: inode.blocks[10] -> slot i]
    A -->|522..262665| D[Double Indirect: inode.blocks[11] -> slot a -> slot b]
    A -->|262666..134480393| E[Triple Indirect: inode.triple_indirect -> slot a -> slot b -> slot c]
```

| Tier | Inode slot | Capacity | Logical range |
|------|------------|----------|---------------|
| Direct | `blocks[0..9]` | 10 blocks (40 KB) | 0 .. 9 |
| Single indirect | `blocks[10]` | 512 blocks (2 MB) | 10 .. 521 |
| Double indirect | `blocks[11]` | 512² blocks (1 GB) | 522 .. 262,665 |
| Triple indirect | `triple_indirect` | 512³ blocks (512 GB) | 262,666 .. 134,480,393 |

`PTRS_PER_BLOCK = 512` (4 KB block / 8-byte pointer). Maximum file size is ~513 GB.

`BlockPath::from_logical(idx)` returns the tier and slot indices; `BlockPath::to_logical()` is the exact inverse. Both are verified by Kani for **all** possible indices.

---

## Directory entry format

On-disk directory blocks store a concatenated sequence of variable-length [`DirectoryEntry`](repo://src/directory.rs#L5-L10) records:

```
+----------+----------+--------------+-------------------+
| inode:u64 | hash:u64 | name_len:u16 | name bytes (UTF-8) |
+----------+----------+--------------+-------------------+
```

- `hash` = SipHash-2-4 of the **stored** filename (plaintext on unencrypted FS, `_e_` ciphertext on encrypted FS). Zero means "hash not computed" and forces a string comparison.
- `name_len ≤ 255` (`MAX_FILENAME_LEN`).
- A `name_len == 0` terminates the entry list.
- Records are packed contiguously; no alignment padding.

### Zero-allocation lookup primitives

All directory operations work directly on `&[u8]` block slices:

| Function | Purpose |
|----------|---------|
| [`find_entry_in_block`](repo://src/directory.rs#L211-L232) | Linear scan with SipHash fast-path filter |
| [`find_entry_in_block_with_hash`](repo://src/directory.rs#L170-L208) | Caller-provides precomputed hash for hot paths |
| [`find_insert_offset_in_block`](repo://src/directory.rs#L234-L250) | Returns first free offset for append |
| [`remove_entry_in_block_bytes`](repo://src/directory.rs#L255-L290) | In-place deletion + compaction + zero-tail |
| [`has_valid_entry_in_block`](repo://src/directory.rs#L292-L310) | `fsck` validation |
| [`for_each_valid_inode_in_block`](repo://src/directory.rs#L312-L330) | `fsck` enumeration |

SipHash-2-4 uses fixed keys (`k0 = 0x0706050403020100`, `k1 = 0x0f0e0d0c0b0a0908`) for deterministic, fast filtering. The hash is stored in the directory entry itself so repeated scans never recompute it.

---

## Multi-block directories and `DirIndex`

A directory may span multiple 4 KB blocks. The inode `size` field encodes the block count: `num_blocks = (size + BLOCK_SIZE - 1) / BLOCK_SIZE`. Logical block indices `0 .. num_blocks-1` map through the same `BlockPath` hierarchy as file data.

### Directory index cache (`DirIndex`)

[`DirIndex`](repo://src/disk/caches.rs#L301-L328) is a per-directory in-memory cache with two maps:

| Map | Key | Value | Purpose |
|-----|-----|-------|---------|
| `stored` | On-disk name (ciphertext on encrypted FS) | `(inode_id, phys_block_id, stored_hash)` | Authoritative lookup; survives across mounts |
| `plain` | Plaintext name | `(inode_id, plain_hash)` | Encrypted FS: avoids re-encrypting for `list_dir` / cache hits |

Index lifecycle:
1. **Empty** – created on first access.
2. **Partial** – populated by positive lookups or first cold scan.
3. **Complete** (`complete = true`) – every on-disk entry is present in `stored`. After this, **misses are authoritative** (no disk access).
4. **Plain-complete** (`plain_complete = true`) – on encrypted FS, `plain` mirrors `stored`.

Promotion to `complete` happens when:
- A negative lookup occurs (already a full block scan), **or**
- `cold_scans` reaches `DIR_INDEX_BUILD_AFTER_SCANS = 8`.

The cold-scan counter increments on each targeted scan that doesn't find the entry. The full index is built **outside** the shard write lock to minimize contention.

### Insert optimization (`may_have_holes`, `tail_offset`)

- `tail_offset: Option<(phys_block_id, next_insert_offset)>` – cached append position for the last block. Growing directories insert in **O(1)** blocks.
- `may_have_holes: bool` – true if any earlier block (`0 .. num_blocks-2`) might have free space from deletions. When `false`, the allocator skips scanning historical blocks entirely.

### Sharded directory cache

[`ShardedDirCache`](repo://src/disk/caches.rs#L353-L395) stripes `dir_inode_id -> DirIndex` across **32 independent `RwLock` shards** using a 64-bit Fibonacci hash:
```rust
shard = (dir_inode_id.wrapping_mul(0x517cc1b727220a95) as usize) & 31
```
This ensures `lookup`, `list_dir`, `create_file`, and `delete_file` on different directories never contend on the same lock.

---

## Filename encryption

OIFS encrypts directory entry names on encrypted filesystems. The ciphertext stored on disk is a self-contained, authenticated package.

### Format v2 / v3 (default): XChaCha20-Poly1305 SIV (192-bit nonce)

1. **SIV nonce derivation** (deterministic, 192-bit):
   ```
   nonce = BLAKE2b-512(
       "OIFS_SIV_FILENAME_V2_XCHACHA20" || filename_siv_key || parent_inode_le || plaintext_name
   )[0..24]
   ```
   - `filename_siv_key` is a domain-separated subkey of the master `EncryptionKey`.
   - `parent_inode` binds the ciphertext to its containing directory.

2. **AEAD encryption**: XChaCha20-Poly1305 with `nonce` and AAD = `filename_aad_stack(parent_inode)` (20-byte stack buffer: kind `0x03` + domain `"OIFS-AAD-v1"` + `parent_inode_le`).

3. **Encoding**: Base64URL (unpadded) of `[nonce(24) || ciphertext || tag(16)]` prefixed with `"_e_"`.

4. **Decryption** verifies the SIV nonce **in constant time** (`ct_eq_slice`) against a freshly recomputed `derive_filename_siv_nonce(key, parent_inode, candidate_plaintext)`. This guarantees ciphertext integrity and directory binding.

5. **Legacy v1 fallback** (12-byte nonce, ChaCha20Poly1305 without AAD) is attempted **only** when `encryption_version < ENCRYPTION_SCHEME_CONTEXT_BOUND (2)`.

### Format v3 (default for new images): AES-256-GCM-SIV (RFC 8452)

When `encryption_version == ENCRYPTION_SCHEME_AES256_GCM_V3 (3)`:

- **Nonce**: 12 bytes = `"OFN3" || parent_inode_le` (deterministic per directory).
- **AAD**: Same `filename_aad_stack(parent_inode)`.
- **Cipher**: `AES-256-GCM-SIV` via `aes-gcm-siv` crate (misuse-resistant SIV).
- **Encoding**: Base64URL of `[ciphertext || tag(16)]` prefixed with `"_e_"`. The nonce is **not** stored (derived from `parent_inode`).
- **No legacy fallback**: v3 filenames never fall back to v1/v2.

### Prefix filtering

`FILENAME_ENC_PREFIX = "_e_"` is a reserved prefix. On encrypted filesystems, `dir_lookup` **only** matches the authenticated `_e_` ciphertext; plaintext names are never accepted, preventing unauthenticated directory-entry injection.

---

## Kani-verified invariants

| Property | Location | Proof |
|----------|----------|-------|
| `BlockPath` roundtrip invertibility for **all** indices | [`src/inode.rs#L286-L370`](repo://src/inode.rs#L286-L370) | `proof_block_path_roundtrip_all_indices` |
| `BlockPath` tier boundaries exactly match on-disk format | [`src/inode.rs#L300-L318`](repo://src/inode.rs#L300-L318) | `proof_block_path_tier_boundaries` + symbolic |
| `Inode::new` produces zero-initialized inode with correct mode | [`src/inode.rs#L374-L393`](repo://src/inode.rs#L374-L393) | `proof_inode_new_file` / `proof_inode_new_directory` |
| `ChunkEntry` bit-packing roundtrip | [`src/inode.rs#L431-L448`](repo://src/inode.rs#L431-L448) | `proof_chunk_entry_new_getters` / `proof_chunk_entry_raw_roundtrip` |
| Inode format v2 encode/decode roundtrip with CRC32C | [`src/inode_format.rs#L563-L695`](repo://src/inode_format.rs#L563-L695) | `proof_inode_format_v2_roundtrip_crc` |
| Directory entry serialize/deserialize identity | [`src/directory.rs#L742-L848`](repo://src/directory.rs#L742-L848) | `proof_directory_entry_roundtrip` + `proof_find_entry_*` |
| SipHash filter soundness (no false negatives) | [`src/directory.rs#L822-L828`](repo://src/directory.rs#L822-L828) | `proof_hash_filter_soundness` |
| AAD domain separation for file/chunk/filename | [`src/encryption.rs#L2152-L2210`](repo://src/encryption.rs#L2152-L2210) | `proof_aad_domain_separation` |
| Constant-time slice equality | [`src/encryption.rs#L2181-L2193`](repo://src/encryption.rs#L2181-L2193) | `proof_ct_eq_slice_correctness` |
| ShardedDirCache Fibonacci hashing in-bounds | [`src/disk.rs#L10964-L10991`](repo://src/disk.rs#L10964-L10991) | `proof_sharded_dir_cache_shard_index_in_bounds` |

---

## Cross-references

- [Block Allocation](../architecture/block_allocation.md) – Bitmap allocator, block groups, `get_or_alloc_block`.
- [Compression and Filters](../architecture/compression_and_filters.md) – Zstd, pre-compression filters (shuffle/delta/bitshuffle), chunked seekable format.
- [Encryption](../architecture/encryption.md) – Master key derivation, payload encryption, associated data construction.
- [FUSE Engine](../architecture/fuse_engine.md) – VFS layer, path resolution, filename normalization.
- [Superblock and Layout](../architecture/superblock_and_layout.md) – Filesystem geometry, format versioning, inode table placement.
