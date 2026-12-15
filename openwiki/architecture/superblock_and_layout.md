---
type: "Reference"
title: "Superblock & On-Disk Layout"
description: "Comprehensive documentation of the OIFS superblock structure, format versioning (v1/v2/v3), block layout geometry, journal region placement, encryption fields, and migration cursor mechanics for in-place format upgrades."
tags: ["superblock", "on-disk-format", "layout", "journal", "encryption", "migration", "fsck"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-15T15:14:14.331Z
sources:
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-15T15:14:14.331Z" }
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

## On-Disk Layout Diagram

```mermaid
flowchart TB
    subgraph Layout_v3["v3 Layout (FORMAT_VERSION_V3_LAYOUT = 3)"]
        SB["Block 0: SuperBlock (4 KB)"]
        IB["Inode Bitmap\nN blocks (N = ceil(inode_count / 32768))"]
        DB["Data Bitmap\nM blocks (M = ceil(data_blocks / 32768))"]
        JR["Journal Region (optional)\n33 blocks: 1 header + 32 ring"]
        IT["Inode Table\nT blocks (≤ 2048, 16 inodes/block)"]
        DA["Data Area\nRemaining blocks"]
    end

    subgraph Layout_Legacy["Legacy Layout (format_version ≤ 2)"]
        SB_L["Block 0: SuperBlock"]
        IB_L["Block 1: Inode Bitmap (1 block = 32,768 inodes max)"]
        DB_L["Block 2: Data Bitmap (1 block = 32,768 data blocks max)"]
        IT_L["Block 3+: Inode Table (128-byte records = 32/block)"]
        DA_L["Data Area"]
    end

    SB --> IB --> DB --> JR -.-> IT --> DA
    SB_L --> IB_L --> DB_L --> IT_L --> DA_L

    style Layout_v3 fill:#e8f5e9,stroke:#2e7d32
    style Layout_Legacy fill:#fff3e0,stroke:#ef6c00
```

### Layout constants (v3)

| Constant | Value | Meaning |
|----------|-------|---------|
| `BITMAP_BLOCK_BITS` | 32,768 | Bits tracked per bitmap block (4096 bytes × 8) |
| `INODE_SLOTS_PER_BLOCK` | 16 | 256-byte inode records per 4096-byte block |
| `MAX_TRACKED_INODES` | 32,768 | Maximum inodes the bitmap can address (1 block × 32,768 bits) |
| `MAX_TABLE_BLOCKS` | 2,048 | Maximum inode table blocks (32,768 inodes / 16) |
| `JOURNAL_RESERVED_BLOCKS` | 33 | 1 header block + 32 ring blocks for WAL |

## v3 Layout Changes

### Multi-block bitmaps

The v3 layout (`format_version = 3`) introduces **multi-block bitmaps** sized to image capacity, removing the hard 128 MiB / 32K inode caps imposed by single-block bitmaps in v1/v2:

- **Inode bitmap span**: `ceil(inode_count / 32,768)` blocks (minimum 1)
- **Data bitmap span**: `ceil(data_blocks / 32,768)` blocks (minimum 1)

Bitmap spans are **implicit** in the recorded block offsets and validated by `SuperBlock::validate()` rather than stored as explicit fields. This allows the layout to scale to arbitrarily large images while keeping the superblock structure fixed.

### Layout geometry computation

`SuperBlock::new_v3(total_blocks, journaled)` computes the layout in a single deterministic pass:

```text
[superblock][inode bitmap: N][data bitmap: M][journal: J][inode table: T][data area]
```

1. `N = ceil(inode_count / BITMAP_BLOCK_BITS)` where `inode_count = T × 16`
2. `T = min(1024, available_space / 4)` capped at 2048 blocks (historical 1024 default)
3. `M = ceil((total - 1 - N - 1 - J - T) / BITMAP_BLOCK_BITS)`
4. All offsets derived from these spans; journal region sits between data bitmap and inode table when `journaled=true`

### In-place resize bounds

`SuperBlock::in_place_block_count_range()` returns `(min_blocks, max_blocks)` within which `block_count` can be modified **without relocating any metadata region**:

- `min_blocks`: smallest image that keeps all current metadata offsets and at least 1 data block
- `max_blocks`: largest image whose data area still fits in the current data bitmap span (`M × 32,768`)

Changing `block_count` inside this range updates only the superblock; no data movement required. This enables O(1) online grow/shrink for v3 images.

## SuperBlock Validation

`SuperBlock::validate(mmap_len)` performs exhaustive bounds, geometry, and alignment checks against the mapped image size. It verifies:

1. **Magic & basics**: `magic == 0x4F494653`, `block_size == 4096`, `block_count ≥ 5`
2. **Image bounds**: `block_count × 4096 ≤ mmap_len`
3. **Region anchoring**: For legacy formats, `inode_bitmap_block == 1` and `data_bitmap_block == 2`. For v3, the data bitmap must immediately follow the inode bitmap (`data_bitmap_block == inode_bitmap_block + inode_bitmap_blocks()`).
4. **Region ordering**: `inode_table_block > data_bitmap_block`, `inode_table_block ≤ data_block_start ≤ block_count`, at least 1 data block
5. **Inode limits**: `inode_count > 0`, `inode_count ≤ MAX_TRACKED_INODES (32,768)`
6. **Table fit**: usable inode IDs (bounded by bitmap, table capacity, and `inode_count`) must fit before `data_block_start`
7. **Root inode**: `root_inode < usable_inode_count`
8. **Format version**: `format_version ≤ FORMAT_VERSION_V3_LAYOUT (3)`
9. **Migration cursor**: `migration_cursor ≤ usable_inode_count`
10. **Encryption consistency**:
    - Unencrypted: `encryption_version == 0`, `header_mac == 0`
    - Encrypted: version ∈ {1, 2, 3}; v3 **requires** non-zero `header_mac`
11. **v3 geometry derivation** (when `format_version ≥ 3`):
    - Data bitmap immediately follows inode bitmap
    - Inode table follows data bitmap + journal (if present) exactly
    - Data area ≤ `data_bitmap_blocks × BITMAP_BLOCK_BITS`

```rust
// Key validation logic excerpt (src/superblock.rs#L589-L681)
if self.is_v3_layout() {
    let inode_bitmap_end = self.inode_bitmap_block + self.inode_bitmap_blocks();
    if self.data_bitmap_block != inode_bitmap_end {
        return Err("Data bitmap does not follow the inode bitmap");
    }
    let Some(m) = self.exact_v3_data_bitmap_blocks() else {
        return Err("Inode table does not match v3 data bitmap geometry");
    };
    let data_bitmap_end = self.data_bitmap_block + m;
    let journal_blocks = if self.has_journal_layout() { JOURNAL_RESERVED_BLOCKS } else { 0 };
    if self.inode_table_block != data_bitmap_end + journal_blocks {
        return Err("Inode table does not follow the data bitmap");
    }
    // ...
}
if data_blocks > data_bitmap_blocks.saturating_mul(Self::BITMAP_BLOCK_BITS) {
    return Err("Data area exceeds data bitmap capacity");
}
```

## Journal Region Placement

Journaling is **geometry-detected**, not superblock-flagged. A journaled image reserves 33 blocks (1 header + 32 ring) between the data bitmap and inode table.

| Layout | Journal Header Block | Inode Table Block |
|--------|---------------------|-------------------|
| Legacy non-journaled | N/A | 3 |
| Legacy journaled | 3 | 3 + 33 = 36 |
| v3 non-journaled | N/A | `1 + N + M` |
| v3 journaled | `1 + N + M` | `1 + N + M + 33` |

Detection:
```rust
pub fn has_journal_layout(&self) -> bool {
    if self.is_v3_layout() {
        let without_journal = 1 + self.inode_bitmap_blocks() + self.data_bitmap_blocks();
        self.inode_table_block == without_journal + JOURNAL_RESERVED_BLOCKS
    } else {
        crate::journal::is_journaled_layout(self)
    }
}
```

Where `is_journaled_layout` checks `sb.inode_table_block >= JOURNAL_INODE_TABLE_BLOCK` (i.e., `>= 36`).

The journal header block is located via `journal_header_block()`:
- Legacy: fixed at Block 3 (`JOURNAL_HEADER_BLOCK`)
- v3: `data_bitmap_block + data_bitmap_blocks()` (right after the data bitmap)

## Encryption Feature Flag Matrix

| Field | Legacy (v1) | Context-Bound (v2) | C2SP XAES-256-GCM (v3) |
|-------|-------------|---------------------|------------------------|
| `encryption_version` | 1 | 2 | 3 |
| `EncryptionCipher` variant | `XChaCha20Poly1305` | `XChaCha20Poly1305` | `Aes256Gcm` |
| Payload AEAD | XChaCha20-Poly1305 (no AAD) | XChaCha20-Poly1305 (with AAD) | C2SP XAES-256-GCM (AAD) |
| Filename encryption | Same as payload | Same as payload | RFC 8452 AES-256-GCM-SIV |
| AAD binding | None | File/chunk context | File/chunk context + deterministic filenames |
| `header_mac` required | No | Optional | **Yes** (mandatory) |
| `has_header_mac()` | false | false/true | true |
| Default for new images | — | — | **Yes** |

### Header MAC scope

The 94-byte canonical header (all fields up to but excluding `header_mac`) is authenticated via BLAKE2b-256 keyed with the master key. This binds:
- `format_version`, `migration_cursor`, `encryption_version`
- All geometry offsets (`inode_bitmap_block`, `data_bitmap_block`, `inode_table_block`, `data_block_start`)
- `block_count`, `inode_count`, `root_inode`
- `encryption_salt`

Any tampering with these fields on an encrypted v3 image is detected on mount.

## Migration Cursor Mechanics

The `migration_cursor` enables **in-place, resumable, crash-safe format upgrades**:

- **0**: No migration in progress (image fully in one format)
- **>0**: Migration in progress; inodes with `id < migration_cursor` are in v2 format, `id ≥ migration_cursor` remain in v1 (`bincode`) format
- **Per-inode decode**: `inode_record_version_for(inode_id)` selects decoder based on cursor position
- **Superblock stays legacy**: During migration `format_version` remains 1 so interrupted migrations stay readable
- **Completion**: When `migration_cursor == usable_inode_count`, superblock flips to `format_version = 2` (or 3) and `migration_cursor = 0`

```rust
pub fn is_migration_in_progress(&self) -> bool {
    self.is_legacy_inode_format() && self.migration_cursor > 0
}
```

The migration process (in `DiskManager::migrate`) is idempotent and crash-safe:
1. Checkpoint the journal to prevent stale WAL ops from overwriting rewritten slots
2. Rewrite inodes one at a time, advancing `migration_cursor` only after the slot is flushed
3. On completion, clear the cursor and bump `format_version`

## Inode Table Capacity vs. Bitmap Capacity

A critical invariant: **usable inode IDs must fit within the inode table** (i.e., not overlap the data area).

```rust
pub fn inode_table_capacity(&self) -> u64 {
    let table_blocks = self.data_block_start.saturating_sub(self.inode_table_block);
    table_blocks.saturating_mul(Self::INODE_SLOTS_PER_BLOCK)  // 16 per block
}

pub fn usable_inode_count(&self) -> u64 {
    self.inode_count
        .min(self.inode_table_capacity())
        .min(Self::MAX_TRACKED_INODES)  // 32,768
}
```

This three-way minimum bounds the actual allocatable inode IDs by:
1. What the superblock claims (`inode_count`)
2. What the table physically holds (256-byte records)
3. What the bitmap can address (32,768 max)

## Compatibility Guarantees

| Source Image | Reads as | Writes as | Migration |
|--------------|----------|-----------|-----------|
| Pre-versioning (v1, no `format_version`) | v1 (`format_version=0`) | v1 | Manual upgrade |
| `format_version = 1` | v1 | v1 | Manual upgrade |
| `format_version = 2` | v2 | v2 | — |
| `format_version = 3` | v3 | v3 | — |
| `format_version ≥ 4` (future) | v2 (forward-compat) | v2 | — |

**Key invariant**: The `format_version` field is **append-only**. New versions are added at the end so old binaries read zero (legacy) and new binaries treat unknown versions as current family (`≥ 2`).

## CBMC/Kani Verification

The layout logic is formally verified via CBMC proofs in [`superblock.rs`](../../src/superblock.rs#L1200-L1724):

- `proof_superblock_layout_ordering`: `new()` always produces valid region ordering
- `proof_superblock_large_fs_full_inodes`: Large FS fills table correctly (16,384 inodes in 1024 blocks)
- `proof_usable_inode_count_fits_the_table`: Usable IDs never exceed table capacity
- `proof_in_place_resize_bounds_sound`: `in_place_block_count_range` yields valid layouts throughout
- `proof_new_v3_with_min_inodes_valid`: `new_v3_with_min_inodes` produces non-overlapping layouts
- `proof_journaled_layout_non_overlapping`: Journal region never overlaps bitmaps/table
- `proof_superblock_validate_soundness`: Valid superblocks always pass validation
- `proof_superblock_header_mac_validation_policy`: MAC validation rejects downgrades/tampering

## Related Pages

- [Block Allocation](./block_allocation.md) — Bitmap management and allocation algorithms
- [Inode & Directory](./inode_and_directory.md) — Inode record format and directory structure
- [Storage Engines](./storage_engines.md) — Storage backends and durability modes
- [Overview](../architecture/overview.md) — System architecture summary
