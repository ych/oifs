---
type: "Reference"
title: "Superblock & On-Disk Layout"
description: "Comprehensive documentation of the OIFS superblock structure, format versioning (v1/v2/v3), block layout geometry, journal region placement, encryption fields, feature flags, migration cursor mechanics for in-place format upgrades, and master writer fencing."
tags: ["superblock", "on-disk-format", "layout", "journal", "encryption", "migration", "fsck", "feature-flags", "master-epoch"]
verified:
  - by: openwiki/0.9.0
    at: 2026-12-22T15:22:16.334Z
sources:
  - id: openwiki-source-115024023ade9f243c6b4ec3
    resource: repo://src/disk/maintenance.rs
  - id: openwiki-source-88657ea41344918d5e874716
    resource: repo://src/encryption.rs
  - id: openwiki-source-813113339610c0170804687f
    resource: repo://src/journal.rs
  - id: openwiki-source-ff3c4fb65b984fb93a3255ec
    resource: repo://src/superblock.rs
generated: { by: "openwiki/0.9.0", at: "2026-12-22T15:22:16.334Z" }
---

## Responsibility and ownership

The superblock subsystem ([`src/superblock.rs`](../../src/superblock.rs)) defines the foundational on-disk geometry and physical layout of an OIFS image.

The [`SuperBlock`](../../src/superblock.rs#L21-L72) resides at **Block 0** (byte offset `0..4096`) of the container image. It acts as the root configuration header, storing filesystem identification, block metrics, physical offsets to metadata regions (bitmaps and inode tables), encryption parameters, root directory references, format versioning state, feature flags, and a master writer fencing token.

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
| `inode_bitmap_block` | Block ID where the inode bitmap starts (legacy v1/v2: fixed Block `1`; v3: variable, computed). |
| `data_bitmap_block` | Block ID where the data bitmap starts (legacy v1/v2: fixed Block `2`; v3: variable, follows inode bitmap). |
| `inode_table_block` | Block ID where the inode table starts (legacy: fixed; journaled: after journal; v3: computed after data bitmap + optional journal). |
| `inode_count` | Total number of allocated inode slots in the inode table. |
| `data_block_start` | First block number assigned for file and directory data payloads. |
| `root_inode` | Index of the root directory inode (always `0`). |
| `encrypted` | Boolean flag indicating if cryptographic AEAD encryption is active. |
| `encryption_salt` | 16-byte random salt used by Argon2id to derive the master key. |
| `encryption_version` | Cryptographic suite version: `1` = legacy XChaCha20-Poly1305 without AAD (`ENCRYPTION_SCHEME_LEGACY`), `2` = context-bound with associated data (`ENCRYPTION_SCHEME_CONTEXT_BOUND`), `3` = C2SP XAES-256-GCM + AES-256-GCM-SIV for filenames (`ENCRYPTION_SCHEME_AES256_GCM_V3`). |
| `format_version` | On-disk format version. Determines the inode encoding layout and bitmap sizing strategy. Must remain the last field before `migration_cursor` to preserve backward compatibility (see below). |
| `migration_cursor` | During format migration, indicates which inode IDs have been converted to the new format. Zero means no migration in progress. |
| `header_mac` | BLAKE2b-256 keyed authentication MAC over the canonical 94-byte header (fields preceding `header_mac`, i.e., bytes `[0..94)` of the `SuperBlock`). Zero on unencrypted images and legacy pre-MAC encrypted images; always non-zero and mandatory on v3 (`ENCRYPTION_SCHEME_AES256_GCM_V3`) and newly created/updated v2 encrypted images to prevent silent version-downgrade and salt/format tampering attacks. |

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

**Key distinction**: `SuperBlock.format_version` selects the *decoder family* (v1 bincode vs v2+ fixed 256-byte records), while [`Inode::record_version`](../../src/inode_format.rs#L43) (a byte inside each inode slot) selects the *record revision* within the fixed family (enabling additive future fields at offsets ≥ 166 without moving existing fields).

## Block 0 layout and extension slots

Block 0 (4096 bytes) is partitioned as follows:

| Range | Size | Content |
|-------|------|---------|
| `[0..126)` | 126 bytes | `SuperBlock` struct (94 bytes payload + 32 bytes `header_mac` = 126 bytes) |
| `[126..128)` | 2 bytes | Reserved / padding (zero) |
| `[128..192)` | 64 bytes | [`FeatureFlagsHeader`](../../src/superblock.rs#L714) slot (`OIFX` magic) |
| `[192..256)` | 64 bytes | [`MasterFencingSlot`](../../src/superblock.rs#L850) slot (`OFEN` magic) |
| `[256..4096)` | 3840 bytes | [`KeyslotTable`](../../src/keyslot.rs) (encrypted key slots for multi-passphrase / hardware-backed unlock) |

Both extension slots are CRC32C-protected and, on encrypted images, carry a 28-byte keyed MAC (BLAKE2b-256 truncated) keyed by the volume master key to prevent tampering.

### FeatureFlagsHeader

```rust
pub struct FeatureFlagsHeader {
    pub ext_version: u16,      // = 1 (FEATURE_FLAGS_VERSION)
    pub compat_flags: u64,     // Unknown bits → mount read-write (ignored)
    pub ro_compat_flags: u64,  // Unknown bits → force read-only mount
    pub incompat_flags: u64,   // Unknown bits → reject mount (fail-closed)
}
```

The three flag sets follow the ext4/ZFS compatibility model evaluated in strict priority order:
1. **`incompat_flags`** — Unknown bits → **reject mount** (writer would produce metadata the reader cannot verify).
2. **`ro_compat_flags`** — Unknown bits → **force read-only** mount (reader can understand metadata but not safely modify it).
3. **`compat_flags`** — Unknown bits → **mount read-write** (purely informational, safe to ignore).

**Currently defined flags:**
- `FEATURE_INCOMPAT_METADATA_CRC` (`1 << 0`) — Enables CRC32C trailers on indirect pointer blocks (`[4088..4096)`, 511×u64 + `OIND` magic) and directory blocks (4088 bytes data + `ODIR` magic). Enables end-to-end metadata integrity verification.

`SUPPORTED_COMPAT_FLAGS = 0`, `SUPPORTED_RO_COMPAT_FLAGS = 0`, `SUPPORTED_INCOMPAT_FLAGS = FEATURE_INCOMPAT_METADATA_CRC`.

### MasterFencingSlot

```rust
pub struct MasterFencingSlot {
    pub slot_version: u16,       // = 1 (MASTER_FENCING_VERSION)
    pub master_epoch: u64,       // Monotonic writer fencing token
    pub updated_at_ms: u64,      // Unix milliseconds when epoch was last advanced
    pub owner_id: [u8; 8],       // Opaque writer identifier (e.g., hostname hash + PID)
}
```

The active writer (FUSE/NFS server) atomically increments `master_epoch` on startup and writes the slot. A concurrent opener seeing a newer epoch treats the image as **stale** and refuses to become master, returning `DiskManagerError::StaleMasterEpoch`, preventing dual-writer corruption without an external lock manager.

The `master_epoch` is also embedded in journal transaction headers (`TX_MAGIC_V2`) so that a crashed writer's partial transactions can be distinguished from a new writer's replay.

## Layout geometry

### Legacy v1/v2 layout (single-block bitmaps)

```
Block 0:          SuperBlock
Block 1:          Inode Bitmap (1 block, 32,768 bits → max 32,768 inodes)
Block 2:          Data Bitmap (1 block, 32,768 bits → max 32,768 data blocks = 128 MiB)
Block 3..3+T-1:   Inode Table (T blocks, 256-byte records → 16 inodes/block)
Block 3+T..N-1:   Data Region
```

Constraints:
- `T ≤ 1024` blocks (historical cap)
- `inode_count ≤ 16,384` (256-byte records) or `32,768` (legacy 128-byte bincode)
- Data area capped at 128 MiB by single data bitmap block

### Journaled v1/v2 layout

Same as legacy, but `JOURNAL_RESERVED_BLOCKS = 33` blocks (1 header + 32 ring blocks) inserted after data bitmap:
```
Block 0:          SuperBlock
Block 1:          Inode Bitmap
Block 2:          Data Bitmap
Block 3..35:      Journal Region (header + ring)
Block 36..36+T-1: Inode Table
Block 36+T..N-1:  Data Region
```

### v3 layout (multi-block bitmaps, variable geometry)

```
[superblock][inode bitmap: N blocks][data bitmap: M blocks][journal: J blocks][inode table: T blocks][data area]
```

Where:
- `N = ceil(inode_count / 32,768)` — inode bitmap blocks (≥1)
- `M = ceil(data_blocks / 32,768)` — data bitmap blocks (≥1)
- `J = 33` if journaled, else `0`
- `T = data_block_start - inode_table_block` — inode table blocks (≤ 1024)
- `inode_count = T * 16` (256-byte records, 16/block)
- `data_blocks = block_count - data_block_start`

The v3 layout removes the 128 MiB data area cap by allowing the data bitmap to span multiple blocks. The geometry is **derived** from the superblock offsets rather than assumed fixed, enabling in-place grow/shrink within a computed range without relocating metadata.

### v3 layout computation

[`SuperBlock::new_v3`](../../src/superblock.rs#L226-L293) computes the layout in a single pass (no iterative fixed-point, which would blow up formal verification):

```text
metadata_blocks = 1 (superblock) + 1 (inode bitmap placeholder) + 1 (data bitmap placeholder) + J
inode_table_blocks = min(1024, max(1, (total_blocks - metadata_blocks - 1) / 4))
inode_count = inode_table_blocks * 16
inode_bitmap_blocks = max(1, ceil(inode_count / 32768))
data_blocks = total_blocks - (1 + inode_bitmap_blocks + 1 + J + inode_table_blocks)
data_bitmap_blocks = max(1, ceil(data_blocks / 32768))
inode_bitmap_block = 1
data_bitmap_block = 1 + inode_bitmap_blocks
inode_table_block = data_bitmap_block + data_bitmap_blocks + J
data_block_start = inode_table_block + inode_table_blocks
```

### Journal region placement

- **Legacy/journaled v1/v2**: Fixed at Block 3 (`JOURNAL_HEADER_BLOCK`), 33 blocks reserved.
- **v3**: Immediately after the data bitmap (`data_bitmap_block + data_bitmap_blocks()`), 33 blocks if `has_journal_layout()` returns true.

[`SuperBlock::journal_header_block()`](../../src/superblock.rs#L432-L444) returns the correct header block for either layout.

## Feature flags (incompat/ro_compat/compat)

The `FeatureFlagsHeader` at Block 0 `[128..192)` provides an extensible mechanism to advertise optional on-disk features. The three flag sets enforce a clear compatibility contract:

| Flag set | Current bits | Semantics on unknown bit |
|----------|--------------|--------------------------|
| `incompat_flags` | `FEATURE_INCOMPAT_METADATA_CRC` (bit 0) | **Reject mount** — writer would produce metadata the reader cannot verify |
| `ro_compat_flags` | (none) | **Force read-only** — reader can understand metadata but not safely modify it |
| `compat_flags` | (none) | **Mount read-write** — purely informational, safe to ignore |

### Defined incompat features

| Bit | Constant | Description |
|-----|----------|-------------|
| 0 | `FEATURE_INCOMPAT_METADATA_CRC` | CRC32C trailers on indirect pointer blocks (`[4088..4096)`, 511×u64 + `OIND` magic) and directory blocks (4088 bytes data + `ODIR` magic). Enables end-to-end metadata integrity verification. |

### Interaction with other features

| Feature | Requires incompat flag? | Notes |
|---------|-------------------------|-------|
| Encryption (v1/v2/v3) | No | Signaled by `SuperBlock.encrypted` + `encryption_version` |
| Journaling | No | Signaled by layout geometry (`has_journal_layout()`) |
| Chunked compression (seekable 64KB) | No | Signaled by `INODE_FLAG_SEEKABLE_64K` in inode flags |
| Large directories (indexed) | No | Signaled by `INODE_FLAG_LARGE_DIR` in inode flags |
| Extended attributes | No | Signaled by `Inode.xattr_block ≠ 0` + `INODE_V2_RECORD_VERSION_XATTR` |

Future features that change on-disk metadata encoding in a way that a legacy reader could silently corrupt should set an `incompat` bit. Features that only add optional data readable by legacy code should use `ro_compat` or `compat`.

## Encryption integration

The superblock carries encryption parameters directly:

| Field | Purpose |
|-------|---------|
| `encrypted` | Master enable flag; when `true`, all metadata and file data are encrypted |
| `encryption_salt` | 16-byte Argon2id salt for password-based key derivation |
| `encryption_version` | Selects cryptographic suite: `1`=legacy, `2`=context-bound (AAD), `3`=C2SP XAES-256-GCM + AES-256-GCM-SIV |
| `header_mac` | BLAKE2b-256 keyed MAC over the 94-byte canonical header (prevents downgrade/tampering) |

### Encryption scheme versions

| Version | Constant | Cipher suite | AAD / context binding | Filename encryption |
|---------|----------|--------------|----------------------|---------------------|
| 0 | — | Unencrypted | N/A | N/A |
| 1 | `ENCRYPTION_SCHEME_LEGACY` | XChaCha20-Poly1305 | None | XChaCha20-Poly1305 (deterministic nonce) |
| 2 | `ENCRYPTION_SCHEME_CONTEXT_BOUND` | XChaCha20-Poly1305 | Yes (domain `OIFS-AAD-v1`, kind, inode, chunk, flags) | XChaCha20-Poly1305 (deterministic nonce) |
| 3 | `ENCRYPTION_SCHEME_AES256_GCM_V3` | AES-256-GCM (payloads), AES-256-GCM-SIV (filenames) | Yes (same domain) | AES-256-GCM-SIV (RFC 8452) |

### Validation rules (enforced by `SuperBlock::validate`)

- `encrypted == false` ⇒ `encryption_version == 0` and `header_mac == [0; 32]`
- `encrypted == true` ⇒ `encryption_version ∈ {1, 2, 3}`
- `encryption_version == 3` ⇒ `header_mac != [0; 32]` (mandatory MAC)
- Legacy v1/v2 encrypted images may have zero `header_mac` (backward compatibility), but any mutation upgrades it to non-zero.

The `FeatureFlagsHeader` and `MasterFencingSlot` slots also carry their own 28-byte keyed MACs when the filesystem is encrypted, bound to the superblock via `compute_block0_ext_mac`.

## Migration path (v1 → v2 → v3)

### Inode format migration (v1 → v2)

The `migrate` command ([`DiskManager::migrate`](../../src/disk/maintenance.rs#L86-L205)) rewrites inodes from the legacy `bincode` encoding (v1) to the fixed 256-byte layout (v2) **in place**, one inode at a time:

1. **Checkpoint journal** first — prevents a pending `WriteInode` in the old format from replaying over a rewritten slot.
2. **Snapshot inode bitmap** — determines which slots are allocated.
3. **Iterate cursor** from `migration_cursor` to `inode_count`:
   - Decode slot using **outgoing format** (v1 for slots ≥ cursor).
   - Encode to v2 format (256-byte explicit layout).
   - Write slot, flush range.
   - Advance `migration_cursor` and persist superblock.
4. **Finalize**: set `format_version = FORMAT_VERSION_FIXED_INODE`, clear `migration_cursor`, flush superblock.

**Crash safety**: An interrupted migration leaves a readable image — the superblock still reports `format_version = 1` (legacy), but `migration_cursor` marks how far v2 records extend. Readers decode per-slot using [`inode_record_version_for`](../../src/superblock.rs#L110-L116). The migration is idempotent and resumable.

CLI: `oifs -i <image> migrate`

### Layout migration (v1/v2 → v3)

The v3 layout is a **new image creation** option (`new_v3` / `new_journaled`), not an in-place conversion of an existing v1/v2 image. An existing image can be migrated by:
1. Creating a new v3 image of the same or larger size.
2. Copying files via mount/rsync.
3. Swapping the image file.

The v3 layout is **not** backward compatible — a v1/v2 reader cannot mount a v3 image because the bitmap positions and spans differ. The `format_version = 3` gate enforces this.

### Encryption version upgrade

Upgrading `encryption_version` (e.g., v1 → v2 → v3) requires re-encrypting all data with the new scheme. This is performed by the `keyslot` subsystem when adding a new keyslot with a newer `EncryptionCipher`; the DEK is re-wrapped but the data encryption version is a property of the cipher used. See [`src/keyslot.rs`](../../src/keyslot.rs) and [`src/encryption.rs`](../../src/encryption.rs).

## SuperBlock validation

[`SuperBlock::validate`](../../src/superblock.rs#L589-L680) performs exhaustive bounds, geometry, and alignment checks against the mapped image size. It verifies:

| Check | Error condition |
|-------|-----------------|
| Magic | `magic != 0x4F494653` |
| Block size | `block_size != 4096` |
| Minimum blocks | `block_count < 5` |
| Mapped size | `block_count * 4096 > mmap_len` |
| Legacy bitmap positions (v1/v2) | `inode_bitmap_block != 1` or `data_bitmap_block != 2` |
| Region ordering | Overlaps or wrong order (superblock < inode bitmap < data bitmap ≤ inode table ≤ data start) |
| Data block availability | `data_block_start >= block_count` or `data_block_start == block_count` |
| Inode count | `inode_count == 0` or `inode_count > MAX_TRACKED_INODES (32,768)` |
| Table capacity vs data area | Inode table would overlap data region (`usable_inode_count()` check) |
| Root inode bounds | `root_inode >= usable_inode_count()` |
| Format version | `format_version > 3` |
| Migration cursor | `migration_cursor > usable_inode_count()` |
| Encryption version consistency | Unknown `encryption_version` or v3 without `header_mac` |
| Unencrypted sanity | `encrypted == false` but `encryption_version != 0` or `header_mac != 0` |
| v3 bitmap geometry | Data bitmap must follow inode bitmap; inode table must follow data bitmap + journal; data bitmap capacity must cover data area |

The v3 geometry checks derive `data_bitmap_blocks` by solving the layout equations (trying both `journal_blocks = 0` and `JOURNAL_RESERVED_BLOCKS`) and verifying the computed `inode_table_block` matches the stored value. This ensures the on-disk offsets and the derived spans are always consistent.

## In-place grow/shrink bounds

[`SuperBlock::in_place_block_count_range`](../../src/superblock.rs#L377-L410) returns the `(min_blocks, max_blocks)` range that preserves current metadata region offsets, allowing O(1) online resize without relocating bitmaps, inode table, or data blocks:

- **v3**: Range derived from current `N, M, J, T` spans. `max_blocks = base + M * 32,768` (data bitmap at current span covers max data area). `min_blocks` ensures data bitmap doesn't shrink below what current data blocks need.
- **Legacy**: `min = data_block_start + 1`, `max = data_block_start + 32,768` (single data bitmap block).

[`SuperBlock::new_v3_with_min_inodes`](../../src/superblock.rs#L295-L350) allows creating a v3 image with a minimum inode table size, useful when pre-allocating for a known workload.

## Constants reference

| Constant | Value | Location |
|----------|-------|----------|
| `MAGIC` | `0x4F494653` | `superblock.rs:77` |
| `BLOCK_SIZE` | `4096` | `lib.rs:17` |
| `FORMAT_VERSION_LEGACY` | `1` | `superblock.rs:83` |
| `FORMAT_VERSION_FIXED_INODE` | `2` | `superblock.rs:88` / `inode_format.rs:INODE_FORMAT_V2` |
| `FORMAT_VERSION_V3_LAYOUT` | `3` | `superblock.rs:345` |
| `MAX_TRACKED_INODES` | `32,768` (4096×8) | `superblock.rs:334` |
| `INODE_SLOTS_PER_BLOCK` | `16` (4096/256) | `superblock.rs:337` |
| `BITMAP_BLOCK_BITS` | `32,768` | `superblock.rs:348` |
| `JOURNAL_RESERVED_BLOCKS` | `33` | `journal.rs` |
| `FEATURE_FLAGS_OFFSET` | `128` | `superblock.rs:672` |
| `FEATURE_FLAGS_LEN` | `64` | `superblock.rs:674` |
| `FEATURE_FLAGS_MAGIC` | `OIFX` (`0x5846494F`) | `superblock.rs:676` |
| `FEATURE_FLAGS_VERSION` | `1` | `superblock.rs:678` |
| `FEATURE_INCOMPAT_METADATA_CRC` | `1 << 0` | `superblock.rs:680` |
| `MASTER_FENCING_OFFSET` | `192` | `superblock.rs:682` |
| `MASTER_FENCING_LEN` | `64` | `superblock.rs:684` |
| `MASTER_FENCING_MAGIC` | `OFEN` (`0x4E45464F`) | `superblock.rs:686` |
| `MASTER_FENCING_VERSION` | `1` | `superblock.rs:688` |
| `ENCRYPTION_SCHEME_LEGACY` | `1` | `encryption.rs:836` |
| `ENCRYPTION_SCHEME_CONTEXT_BOUND` | `2` | `encryption.rs:843` |
| `ENCRYPTION_SCHEME_AES256_GCM_V3` | `3` | `encryption.rs:848` |

## Related pages

- [Block Allocation](block_allocation.md) — bitmap management, allocator internals
- [Inode & Directory](inode_and_directory.md) — inode record encoding, directory layouts
- [Journal](journal.md) — WAL design, recovery, journal region geometry
- [Encryption](encryption.md) — schemes, key hierarchy, AEAD constructions
<!-- openwiki: broken internal link [workflows/basic_operations.md] file "workflows/basic_operations.md" does not exist. Fix the href or restore the target, then delete this comment. -->
- [Basic Operations](workflows/basic_operations.md) — create, mount, migrate, fsck workflows
