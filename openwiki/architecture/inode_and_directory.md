---
type: architecture
title: Inode Layout and Multi-Block Directories
description: Detailed specification of OIFS's 256-byte inode structure (format v2), directory entry format with filename encryption, block pointer hierarchy (BlockPath), multi-block directory structure with SipHash-2-4 indexing, and directory cache interactions.
tags: [inode, directory, directory-entry, block-pointers, filetype, kani-verified, chunked-compression, encryption]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-08T19:50:59.331Z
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
generated: { by: "openwiki/0.9.0", at: "2026-12-08T19:50:59.331Z" }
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
| 166    | 1    | `record_version` | Format v2 record version (2 = no CRC, 3 = with CRC32C) |
| 167–170| 4    | `flags` | Extended inode flags (u32 little-endian) |
| 171–174| 4    | `crc32c` | CRC32C checksum over bytes `[0..171)` when `record_version == 3` |
| 175–255| 81   | `reserved` | Zero-filled padding for future expansion |

### Versioning

Two independent version numbers gate decoding:

* **SuperBlock `format_version`** selects the *decoder family*. `1` means the historical `bincode` layout, which carries no self-describing version byte; `>= 2` means the fixed 256-byte record described here.
* **`record_version`** (this module) selects the record revision *within* the fixed family, and is what makes future formats additive.

The split matters because a version byte alone cannot bootstrap the v1 -> v2 step: a v1 `bincode` record and a v2 record are not reliably distinguishable by inspection, so the superblock has to say which decoder to use. Once inside the fixed family, however, `record_version` lets a future v3 append fields at offsets >= 166 **without moving any existing field**, so a v3 image can be migrated lazily one record at a time instead of requiring a whole-image pass.

Consequence for readers: a decoder must ignore bytes at offsets it does not know, and must never assume a record it can decode is the newest one.

### Field stability

Offsets `[0..166)` are frozen for all revisions >= 2. New fields may only be appended into the reserved tail `[167..256)`; existing offsets must never move, or every previously written record becomes unreadable.

---

## Chunked compression (`INODE_FLAG_SEEKABLE_64K`)

When the inode's `flags` field has the `INODE_FLAG_SEEKABLE_64K` bit (0x0001) set, the file uses **seekable 64KB chunked compression**. Each 64-bit slot in `blocks[0..12]` (and in indirect blocks) no longer represents a single 4KB block; instead it represents a 64KB logical chunk that may compress to 1–16 contiguous 4KB physical blocks.

### ChunkEntry bit layout (64 bits)

```
bits [0..32]:   start_block: u32      (physical start block on disk)
bits [32..40]:  block_count: u8       (number of contiguous 4KB blocks allocated, 1..16)
bits [40..48]:  flags: u8             (chunk state: Empty=0, Compressed=1, Raw=2)
bits [48..64]:  compressed_len: u16   (exact compressed byte length ≤ 65535)
```

A zero `ChunkEntry` (all bits clear) denotes an unallocated / sparse hole.

---

## Block pointer hierarchy & `BlockPath`

OIFS addresses file data through a 4-tier pointer tree:

| Tier | Pointer location | Capacity | Max file size contribution |
|------|------------------|----------|----------------------------|
| Direct | `inode.blocks[0..9]` | 10 × 4 KB | 40 KB |
| Single indirect | `inode.blocks[10]` → 512 slots | 512 × 4 KB | 2 MB |
| Double indirect | `inode.blocks[11]` → 512 → 512 | 262,144 × 4 KB | 1 GB |
| Triple indirect | `inode.triple_indirect` → 512 → 512 → 512 | 134,217,728 × 4 KB | 512 GB |

The `BlockPath` enum provides a compact, bounds-checked representation of a logical block's location inside this tree:

```rust
pub enum BlockPath {
    Direct(usize),              // inode.blocks[i]
    Single(usize),              // inode.blocks[10] -> slot i
    Double(usize, usize),       // inode.blocks[11] -> slot a -> slot b
    Triple(usize, usize, usize),// inode.triple_indirect -> a -> b -> c
}
```

`BlockPath::from_logical(idx)` decomposes a logical block index into the correct tier, and `BlockPath::to_logical()` is its exact inverse. These functions are **formally verified with Kani** to be bijection (invertible) and slot-index-bounded for every possible `usize` input ([`src/inode.rs#L154-L212`](repo://src/inode.rs#L154-L212)).

---

## Directory entry format

Each directory entry is a variable-length record stored contiguously inside 4 KB directory blocks:

```
[8 bytes] inode number (u64, little-endian)
[8 bytes] SipHash-2-4 hash of filename (u64, little-endian)
[2 bytes] name length (u16, little-endian)
[N bytes] UTF-8 filename (N = name length, 1..255)
```

A `name_len == 0` serves as an **end-of-block sentinel** (not a valid entry). The maximum filename length is 255 bytes. The on-disk representation uses no alignment padding; entries are packed back-to-back.

### `DirectoryEntry` serialization

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectoryEntry {
    pub inode: u64,
    pub hash: u64,
    pub name: String,
}
```

`serialize_into` writes the 18-byte header + name bytes; `deserialize_from` reads them streaming. Validation (`validate_filename`) rejects empty names, `"."`, `".."`, path separators (`/`, `\`), null bytes, and names > 255 bytes.

---

## SipHash-2-4 directory indexing

OIFS uses a **deterministic 64-bit SipHash-2-4** to accelerate directory lookups. The hash is computed over the raw UTF-8 filename bytes with fixed keys:

```rust
const K0 = 0x0706050403020100u64;
const K1 = 0x0f0e0d0c0b0a0908u64;
```

The hash is stored in each directory entry (bytes 8–15) and used by `find_entry_in_block_with_hash` to skip string comparisons when the stored hash differs from the target hash. A stored hash of `0` (legacy) is treated as a wildcard that matches any query.

---

## Multi-block directories

Directories can span multiple 4 KB blocks. The number of blocks is derived from the directory inode's `size` field (or `blocks[0]` for legacy single-block directories) via `dir_block_count`. Maximum directory size is 65,536 blocks (256 MB).

### On-disk layout

- **Block 0** is pointed to by `inode.blocks[0]`.
- **Blocks 1–511** are stored in the single-indirect block (`inode.blocks[10]`).
- **Blocks 512+** follow the same double/triple indirect hierarchy as files.

### `build_dir_index`

`build_dir_index` ([`src/disk.rs#L3269-L3330`](repo://src/disk.rs#L3269-L3330)) performs a single linear scan of all directory blocks and produces:

1. A `FxHashMap<String, (u64, u64, u64)>` mapping **stored name** → `(inode_id, physical_block_id, stored_hash)`.
2. `may_have_holes: bool` – true if any non-tail block has ≥ 21 bytes free (enough for a minimal entry), enabling O(1) reuse of deleted-entry space.
3. `tail_offset: Option<(u64, u16)>` – `(physical_block_id, next_insert_offset)` for the last block, enabling O(1) appends.

This index is cached in `DirIndex` (see below) and reused for `list_dir`, `create_file`, `delete_file`, and subsequent lookups.

---

## Directory cache (`DirIndex` and `ShardedDirCache`)

### `DirIndex`

```rust
pub(crate) struct DirIndex {
    pub(crate) complete: bool,
    pub(crate) plain_complete: bool,
    pub(crate) cold_scans: u32,
    pub(crate) may_have_holes: bool,
    pub(crate) tail_offset: Option<(u64, u16)>,
    pub(crate) stored: FxHashMap<String, (u64, u64, u64)>, // ciphertext name -> (inode, phys_block, hash)
    pub(crate) plain: FxHashMap<String, (u64, u64)>,        // plaintext name -> (inode, plain_hash)
}
```

- `complete`: full on-disk scan has been performed; `stored` is authoritative.
- `plain_complete`: on encrypted filesystems, every entry in `stored` also has a `plain` entry, so misses are O(1) without re-encryption.
- `cold_scans`: counts targeted negative scans; after `DIR_INDEX_BUILD_AFTER_SCANS = 8` cold scans the directory is promoted to `complete`.
- `may_have_holes` / `tail_offset`: forwarded from `build_dir_index` for O(1) insert slot finding.

### Promotion logic (`dir_lookup`)

1. **Fast path**: Check shard-local `DirIndex`. On hit, return immediately. If `complete && (!encrypted || plain_complete)`, an authoritative miss is also returned.
2. **First touch** (no index yet): Run `build_dir_index` once, populate `DirIndex`, set `complete = true`.
3. **Targeted scan**: If index exists but incomplete (or encrypted without `plain_complete`), scan blocks using `locate_entry_in_dir` (hash-filtered). On miss, increment `cold_scans`.
4. **Promotion**: If `cold_scans >= 8` or a miss just occurred, run `build_dir_index` in background and swap it in atomically.

### `ShardedDirCache`

A 32-shard `RwLock<FxHashMap<u64, DirIndex>>` keyed by directory inode ID. Shard index uses a 64-bit Fibonacci hash (`key.wrapping_mul(0x517cc1b727220a95) & 31`) so concurrent operations on different directories never contend.

---

## Filename encryption

On encrypted filesystems, directory entries store **ciphertext filenames** prefixed with `_e_`. The plaintext name is never written to disk.

### Encryption v2 (default): XChaCha20-Poly1305 SIV

1. **SIV nonce derivation** (`derive_filename_siv_nonce`):
   ```
   nonce = BLAKE2b-512(
       "OIFS_SIV_FILENAME_V2_XCHACHA20" ||
       filename_siv_key ||
       parent_inode (LE) ||
       plaintext_name
   )[0..24]  // 192 bits
   ```
2. **AAD** (`filename_aad_stack`): 20 bytes — `0x01` (AAD_KIND_FILENAME) + `b"OIFS-FILENAME-ENC"` (11 bytes) + `parent_inode` (8 bytes LE).
3. **AEAD**: XChaCha20-Poly1305 encrypts the plaintext name with the 24-byte SIV nonce and AAD, producing `ciphertext || 16-byte Poly1305 tag`.
4. **Encoding**: `[24-byte nonce || ciphertext || tag]` → unpadded Base64URL → prepend `_e_`.

Even inputs literally beginning with `_e_` are encrypted; the prefix is only added *after* encryption.

### Encryption v3 (`ENCRYPTION_SCHEME_AES256_GCM_V3`): AES-256-GCM-SIV (RFC 8452)

1. **Nonce**: 12 bytes — `b"OFN3"` + `parent_inode` (8 bytes LE). Deterministic per directory.
2. **AAD**: Same 20-byte `filename_aad_stack`.
3. **AEAD**: AES-256-GCM-SIV (misuse-resistant) with per-file key `aes_filename_cipher`.
4. **Encoding**: `[ciphertext || 16-byte tag]` → unpadded Base64URL → prepend `_e_`.

### Decryption (`decrypt_filename_authenticated`)

1. Strip `_e_` prefix, Base64URL-decode.
2. If `encryption_version == v3`: AES-256-GCM-SIV decrypt with deterministic nonce + AAD. **No fallback** to legacy schemes.
3. Else (v1/v2): XChaCha20-Poly1305 decrypt with SIV nonce from payload.
   - After decryption, **re-derive the SIV nonce** from the candidate plaintext and compare constant-time (`ct_eq_slice`) to the nonce in the payload. This authenticates the plaintext (SIV property).
   - If `encryption_version < ENCRYPTION_SCHEME_CONTEXT_BOUND` (pre-v2 images), also try legacy v1: 12-byte `ChaCha20Poly1305` with BLAKE2b-512 SIV (`OIFS_SIV_FILENAME_V1` domain). Legacy path is removed for v2+ images.

---

## Directory lookup flow

<!-- openwiki: mermaid parse failed and this diagram was converted to a text fence so it does not break rendering. Fix the diagram source and restore the mermaid fence. Parser error: Parse error on line 3: ...|yes| C{complete && (plain_complete || ! Expecting 'SQE', 'DOUBLECIRCLEEND', 'PE', '-)', 'STADIUMEND', 'SUBROUTINEEND', 'PIPE', 'CYLINDEREND', 'DIAMOND_STOP', 'TAGEND', 'TRAPEND', 'INVTRAPEND', 'UNICODE_TEXT', 'TEXT', 'TAGSTART', got 'PS' -->
```text
flowchart TD
    A[dir_lookup parent, name] --> B{DirIndex in cache?}
    B -->|yes| C{complete && (plain_complete || !encrypted)?}
    C -->|yes| D[Return hit or authoritative miss]
    C -->|no| E[Targeted scan with SipHash filter]
    B -->|no| F[build_dir_index single pass]
    F --> G[Populate DirIndex, complete=true]
    G --> D
    E --> H{found?}
    H -->|yes| I[Update DirIndex plain map, return]
    H -->|no| J{cold_scans >= 8?}
    J -->|yes| F
    J -->|no| K[Increment cold_scans, return miss]
```

---

## Inode format encoding/decoding

### `encode_v2` / `encode_v2_inner`

Deterministically writes all 256 bytes: frozen fields `[0..166)`, `record_version` (3 = CRC32C), `flags`, CRC32C over `[0..171)`, zero tail. Used when `SuperBlock.format_version >= 2`.

### `decode_v2`

Reads 256-byte slot, validates `record_version`. If `record_version == 3`, verifies CRC32C. Returns fully populated `Inode`.

### `encode_for` / `decode_for`

Dispatcher keyed by `format_version`. v1 uses `bincode` (legacy, read-only for migration). v2+ uses the fixed format.

---

## Kani formal verification

The following properties are mechanically proved with Kani (see [`src/inode.rs#L190-L212`](repo://src/inode.rs#L190-L212)):

- `BlockPath::from_logical` / `to_logical` round-trip for **every** `usize`.
- All slot indices produced by `from_logical` are within their block's bounds (`slots_in_bounds`).
- Tier boundaries (`DIRECT_BLOCKS`, `SINGLE_END`, `DOUBLE_END`, `MAX_LOGICAL_BLOCKS`) match the on-disk format exactly.

---

## Extension points

| Area | Mechanism |
|------|-----------|
| Inode flags | New bits in `flags` (u32) at offset 167; `INODE_FLAG_SEEKABLE_64K` already defined. |
| Inode fields | Append into reserved tail `[175..256)`; bump `record_version`. |
| Directory entry | Version byte not yet present; could add `record_version` in name_len MSB or new flag in hash. |
| Filename encryption | `encrypt_filename_for_scheme` / `decrypt_filename_authenticated` dispatch on `encryption_version`. New schemes add branches. |
| Compression filters | `filter_typesize`, `filter_delta`, `filter_shuffle`, `filter_bitshuffle` bits are independent; new filters add bits/bytes in reserved tail. |
