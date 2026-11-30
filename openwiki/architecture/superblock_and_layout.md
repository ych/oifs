---
type: "Reference"
title: "Superblock & On-Disk Layout"
description: "Comprehensive documentation of the OIFS superblock structure, format versioning (v1/v2/v3), block layout geometry, journal region placement, encryption fields, and migration cursor mechanics for in-place format upgrades."
tags: ["superblock", "on-disk-format", "layout", "journal", "encryption", "migration", "fsck"]
verified:
  - by: openwiki/0.9.0
    at: 2026-11-28T16:26:56.661Z
sources:
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-11-28T16:26:56.661Z" }
---

## Responsibility and ownership

The superblock subsystem ([`src/superblock.rs`](../../src/superblock.rs)) defines the foundational on-disk geometry and physical layout of an OIFS image.

The [`SuperBlock`](../../src/superblock.rs#L21-L72) resides at **Block 0** (byte offset `0..4096`) of the container image. It acts as the root configuration header, storing filesystem identification, block metrics, physical offsets to metadata regions (bitmaps and inode tables), encryption parameters, root directory references, and format versioning state.

## The SuperBlock structure

The [`SuperBlock`](../../src/superblock.rs#L21-L72) struct is marked `#[repr(C)]` for fixed binary alignment:

```rust
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct SuperBlock {
    pub magic: u32,
    pub block_size: u32,
    pub block_count: u64,
    pub inode_bitmap_block: u64,
    pub data_bitmap_block: u64,
    pub inode_table_block: u64,
    pub inode_count: u64,
    pub data_block_start: u64,
    pub root_inode: u64,
    pub encrypted: bool,
    pub encryption_salt: [u8; 16],
    pub encryption_version: u8,
    pub format_version: u32,
    pub migration_cursor: u64,
    pub header_mac: [u8; 32],
}
```

### Magic identification

The filesystem is identified by a 4-byte magic number ([`SuperBlock::MAGIC = 0x4F494653`](../../src/superblock.rs#L77)), which corresponds to ASCII `"OIFS"` (`0x4F` = `'O'`, `0x49` = `'I'`, `0x46` = `'F'`, `0x53` = `'S'`). During `DiskManager::open`, any file lacking this exact magic returns `DiskManagerError::InvalidMagic`, rejecting non-OIFS binary files before attempting to interpret metadata.

### Field descriptions

| Field | Description |
|-------|-------------|
| `magic` | Fixed value `0x4F494653` (`"OIFS"` in ASCII) used to validate the filesystem type. |
| `block_size` | Uniform filesystem block size in bytes (set to [`BLOCK_SIZE = 4096`](../../src/lib.rs#L17)). |
| `block_count` | Total physical block capacity of the container image (`file_size / 4096`). |
| `inode_bitmap_block` | Block ID where the inode bitmap starts (legacy: fixed Block `1`; v3: variable). |
| `data_bitmap_block` | Block ID where the data bitmap starts (legacy: fixed Block `2`; v3: variable). |
| `inode_table_block` | Block ID where the inode table starts (legacy/journaled: fixed; v3: calculated). |
| `inode_count` | Total number of allocated inode slots in the inode table. |
| `data_block_start` | First block number assigned for file and directory data payloads. |
| `root_inode` | Index of the root directory inode (always `0`). |
| `encrypted` | Boolean flag indicating if cryptographic AEAD encryption is active. |
| `encryption_salt` | 16-byte random salt used by Argon2id to derive the master key. |
| `encryption_version` | Cryptographic suite version (`1` = legacy XChaCha20-Poly1305 without AAD, `2` = context-bound with associated data, `3` = C2SP XAES-256-GCM + AES-256-GCM-SIV for filenames). |
| `format_version` | On-disk format version. Determines the inode encoding layout and bitmap sizing strategy. Must remain the last field before `migration_cursor` to preserve backward compatibility. |
| `migration_cursor` | During format migration, indicates which inode IDs have been converted to the new format. Zero means no migration in progress. |
| `header_mac` | BLAKE2b-256 keyed authentication MAC over the canonical 94-byte header (fields preceding `header_mac`). Zero on unencrypted images and legacy pre-MAC encrypted images; always non-zero and mandatory on v3 (`ENCRYPTION_SCHEME_AES256_GCM_V3`) and newly created/updated v2 encrypted images to prevent silent version-downgrade and salt/format tampering attacks. |

### Format versions

| Version | Constant | Meaning |
|---------|----------|---------|
| 0 (from zero padding) | — | Pre-versioning image; treated as legacy |
| 1 | `FORMAT_VERSION_LEGACY` | Legacy `bincode` inode encoding, single-block bitmaps |
| 2 | `FORMAT_VERSION_FIXED_INODE` | Fixed 256-byte inode records, single-block bitmaps |
| 3 | `FORMAT_VERSION_V3_LAYOUT` | **v3 layout** — multi-block bitmaps sized to image, 256-byte inode records, optional journal region |

The `format_version` field is **appended before `migration_cursor`** so that pre-versioning images (which lack this field entirely) decode with `format_version == 0` from zero padding, which correctly classifies them as legacy. Adding the field in the middle would shift every subsequent field and silently corrupt every existing image.

### Inode format dispatch

During a migration the superblock still advertises the legacy version so an interrupted migration stays readable, while slots below `migration_cursor` already hold current-format records:

```rust
pub fn inode_record_version_for(&self, inode_id: u64) -> u32 {
    if !self.is_legacy_inode_format() || inode_id < self.migration_cursor {
        Self::FORMAT_VERSION_FIXED_INODE
    } else {
        Self::FORMAT_VERSION_LEGACY
    }
}
```

This per-inode dispatch means a mixed-format image is **safe and resumable**, not corrupt.

## On-disk block layout

### Legacy layout (format_version = 1 or 2)

```
Block 0:          SuperBlock (4096 bytes)
Block 1:          Inode Bitmap (1 block = 32,768 bits → max 32,768 inodes)
Block 2:          Data Bitmap (1 block = 32,768 bits → max 32,768 data blocks = 128 MiB)
Block 3+:         Inode Table (variable, capped at 1024 blocks = 32,768 inodes)
Remaining:        Data Blocks
```

Journaled legacy images insert a 33-block journal region (1 header + 32 ring blocks) at Block 3, pushing the inode table to Block 36 (`JOURNAL_INODE_TABLE_BLOCK`).

### v3 layout (format_version = 3)

The v3 layout introduces **multi-block bitmaps** that grow with the image capacity, removing the hard 128 MiB / 32K inode caps:

```
[superblock][inode bitmap: N blocks][data bitmap: M blocks][journal: J blocks][inode table: T blocks][data area]
```

Where:
- **Inode bitmap** spans `N = ceil(inode_count / 32768)` blocks
- **Data bitmap** spans `M = ceil(data_blocks / 32768)` blocks
- **Journal region** occupies `J = 33` blocks (1 header + 32 ring) when `has_journal_layout()` is true; otherwise `J = 0`
- **Inode table** spans `T` blocks (historically capped at 1024 blocks = 16,384 inodes with 256-byte records)

The bitmap spans are **implicit** in the recorded block offsets and are validated by `SuperBlock::validate()`:
- `data_bitmap_block == inode_bitmap_block + inode_bitmap_blocks()`
- `inode_table_block == data_bitmap_block + data_bitmap_blocks() + journal_blocks`

### v3 layout constants

| Constant | Value | Meaning |
|----------|-------|---------|
| `BITMAP_BLOCK_BITS` | 32,768 (4096 × 8) | Bits tracked per bitmap block |
| `INODE_SLOTS_PER_BLOCK` | 16 (4096 / 256) | 256-byte inode slots per block |
| `JOURNAL_RESERVED_BLOCKS` | 33 (1 + 32) | Journal header + ring buffer blocks |
| `MAX_TRACKED_INODES` | 32,768 | Capacity of a single inode bitmap block (legacy cap) |

### Journal region placement

The journal region sits between the data bitmap and the inode table in **both** legacy and v3 layouts:

- **Legacy**: Fixed at blocks 3–35 (`JOURNAL_HEADER_BLOCK = 3`, `JOURNAL_RESERVED_BLOCKS = 33`)
- **v3**: Variable at `data_bitmap_block + data_bitmap_blocks()` through `+ 32` ring blocks

`SuperBlock::journal_header_block()` returns the correct header block for either layout.

## Migration cursor mechanics

The `migration_cursor` field enables **resumable, crash-safe in-place format upgrades** from v1 (legacy `bincode`) to v2 (fixed 256-byte records):

1. **Pre-migration**: `format_version = 1`, `migration_cursor = 0`
2. **During migration**: 
   - `format_version` remains `1` (legacy) so existing readers continue to work
   - `migration_cursor` advances one inode at a time after each slot is rewritten and flushed
   - `inode_record_version_for(inode_id)` returns v2 for IDs `< migration_cursor`, v1 otherwise
3. **Post-migration**: `format_version = 2`, `migration_cursor = 0`

The migration process ([`DiskManager::migrate`](../../src/disk/maintenance.rs#L36-L107)):
- Checkpoints the journal first (prevents stale WAL ops from corrupting rewritten slots)
- Snapshots the inode bitmap
- Rewrites one allocated inode at a time, flushes the slot, then advances and persists `migration_cursor`
- On completion, clears cursor and updates `format_version`

This design makes a partially-migrated image **readable by both old and new code**, and the migration is idempotent and resumable after a crash.

## Encryption schemes

Three encryption scheme versions are defined ([`src/encryption.rs`](../../src/encryption.rs#L751-L767)):

| Version | Constant | Cipher | AAD | Use case |
|---------|----------|--------|-----|----------|
| 1 | `ENCRYPTION_SCHEME_LEGACY` | XChaCha20-Poly1305 | None | Legacy images |
| 2 | `ENCRYPTION_SCHEME_CONTEXT_BOUND` | XChaCha20-Poly1305 | Domain-separated (`OIFS-AAD-v1`, kind byte, inode ID, chunk index, flags) | v2 images, payloads + filenames |
| 3 | `ENCRYPTION_SCHEME_AES256_GCM_V3` | C2SP XAES-256-GCM (payloads), AES-256-GCM-SIV (filenames) | Domain-separated + C2SP | v3 default, hardware-accelerated |

### Encryption validation rules

From [`SuperBlock::validate`](../../src/superblock.rs#L539-L609):

- **Encrypted** (`encrypted = true`): `encryption_version` must be `1`, `2`, or `3`
  - Version 3 additionally requires `header_mac != 0` (authenticated superblock)
- **Unencrypted** (`encrypted = false`): `encryption_version` must be `0` and `header_mac` must be `0`

### Associated data construction (v2 and v3)

The domain separator is `OIFS-AAD-v1` (constant [`AAD_DOMAIN`](../../src/encryption.rs#L779)).

| Context kind | Constant | AAD layout |
|-------------|----------|------------|
| Whole file | `AAD_KIND_FILE = 0x01` | `[kind][domain(11)][inode_id(8)]` = 20 bytes |
| Seekable chunk | `AAD_KIND_CHUNK = 0x02` | `[kind][domain(11)][inode_id(8)][chunk_idx(8)][flags(1)]` = 29 bytes |
| Filename entry | `AAD_KIND_FILENAME = 0x03` | `[kind][domain(11)][parent_inode(8)][name_len(1)][name...]` |

Stack-allocated helpers: [`file_aad_stack`](../../src/encryption.rs#L789), [`chunk_aad_stack`](../../src/encryption.rs#L796).

## SuperBlock validation

[`SuperBlock::validate`](../../src/superblock.rs#L539-L609) performs exhaustive checks against the mapped image size:

| Check | Error message |
|-------|---------------|
| Magic | "Invalid filesystem magic number" |
| Block size = 4096 | "Invalid block size (must be 4096)" |
| Block count ≥ 5 | "Total block count too small (minimum 5 blocks)" |
| Block count × 4096 ≤ mmap_len | "Filesystem block count exceeds mapped file image size" |
| Inode bitmap at block 1 | "Invalid inode bitmap block (must be block 1)" |
| Data bitmap at block 2 | "Invalid data bitmap block (must be block 2)" |
| Inode table after bitmaps | "Inode table block overlaps bitmaps or superblock" |
| Inode table ≤ data start | "Inode table block start exceeds data block start" |
| Data start ≤ block count | "Data block start exceeds total block count" |
| At least 1 data block | "No data blocks available in filesystem" |
| Inode count > 0 | "Inode count cannot be zero" |
| Inode count ≤ bitmap capacity | "Inode count exceeds the capacity of the inode bitmap" |
| Usable inodes fit in table | "Inode table does not fit before the data area" |
| Root inode < usable | "Root inode ID exceeds the usable inode count" |
| Format version ≤ 3 | "Unsupported filesystem format version" |
| Migration cursor ≤ usable | "Migration cursor exceeds usable inode count" |
| Encryption version valid | "Unsupported encryption scheme version" |
| v3 encrypted → header_mac ≠ 0 | "v3 encrypted filesystem requires header authentication MAC" |
| Unencrypted → version = 0 | "Unencrypted filesystem has non-zero encryption version" |
| Unencrypted → header_mac = 0 | "Unencrypted filesystem has non-zero header MAC" |
| **v3 layout**: bitmap spans match recorded offsets | "Data bitmap does not follow the inode bitmap" / "Inode table does not follow the data bitmap" |

## Format version dispatch

The [`inode_record_version_for`](../../src/superblock.rs#L122-L128) method provides per-inode format dispatch during migration:

```rust
pub fn inode_record_version_for(&self, inode_id: u64) -> u32 {
    if !self.is_legacy_inode_format() || inode_id < self.migration_cursor {
        Self::FORMAT_VERSION_FIXED_INODE  // 2
    } else {
        Self::FORMAT_VERSION_LEGACY       // 1
    }
}
```

This allows a single image to contain **mixed-format inodes** safely: slots below the cursor are readable with the v2 decoder, slots at or above use the v1 decoder. The superblock itself continues to advertise the legacy version (`is_legacy_inode_format() == true`) until the migration completes, so pre-migration readers never misinterpret the image.

## Key relationships

```mermaid
graph TD
    SB[SuperBlock at Block 0] --> IB[Inode Bitmap at inode_bitmap_block]
    SB --> DB[Data Bitmap at data_bitmap_block]
    SB --> IT[Inode Table at inode_table_block]
    SB --> DA[Data Area from data_block_start]
    
    IB -.->|v3: N blocks| SB
    DB -.->|v3: M blocks| SB
    
    SB --> JR[Journal Region]
    JR --> JH[Journal Header]
    JR --> JRNG[Ring Buffer: 32 blocks]
    
    IT --> INODES[Inode Records: 256 bytes each]
    DA --> FILES[File Data]
    DA --> DIRS[Directory Entries]
    
    SB -.->|encrypted| EK[EncryptionKey from salt + passphrase]
    EK --> SUBKEYS[Domain-separated subkeys]
    SUBKEYS --> PAYLOAD[File/Chunk payloads]
    SUBKEYS --> FILENAME[Filename encryption]
    SUBKEYS --> MAC[SuperBlock header_mac]
```

## Summary of v3 layout changes

| Aspect | Legacy (v1/v2) | v3 Layout |
|--------|---------------|-----------|
| Inode bitmap | 1 block (fixed) | `ceil(inode_count / 32768)` blocks |
| Data bitmap | 1 block (fixed) | `ceil(data_blocks / 32768)` blocks |
| Max data area | 128 MiB (32K blocks) | Unbounded (grows with image) |
| Max inodes | 32,768 | 32,768 (bitmap limit) but table capped at 16,384 (1024 blocks × 16) |
| Journal position | Fixed blocks 3–35 | After data bitmap (variable) |
| Inode table block | Fixed (3 or 36) | Calculated from bitmap spans + journal |
| `inode_table_block` | Constant | Variable, validated by `validate()` |
| Bitmap span validation | None (assumed 1) | Implicit in offsets, checked by `validate()` |
