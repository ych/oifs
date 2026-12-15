//! SuperBlock module for OIFS (Our In-memory File System)
//!
//! The SuperBlock contains critical metadata about the file system layout,
//! including the locations of bitmaps, inode tables, and data blocks.

use serde::{Deserialize, Serialize};

/// SuperBlock structure containing file system metadata
///
/// This is the first block (block 0) of the file system and contains
/// all the information needed to locate and manage other file system structures.
///
/// # Layout
/// - Block 0: SuperBlock (this structure)
/// - Block 1: Inode Bitmap (tracks allocated inodes)
/// - Block 2: Data Bitmap (tracks allocated data blocks)
/// - Block 3+: Inode Table (stores inode metadata)
/// - Remaining: Data Blocks (actual file/directory content)
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct SuperBlock {
    /// Magic number for file system identification (0x4F494653 = "OIFS")
    pub magic: u32,
    /// Size of each block in bytes (typically 4096)
    pub block_size: u32,
    /// Total number of blocks in the file system
    pub block_count: u64,
    /// Block ID where the inode bitmap is stored
    pub inode_bitmap_block: u64,
    /// Block ID where the data block bitmap is stored
    pub data_bitmap_block: u64,
    /// Block ID where the inode table starts
    pub inode_table_block: u64,
    /// Maximum number of inodes supported
    pub inode_count: u64,
    /// Block ID where data blocks begin
    pub data_block_start: u64,
    /// Inode ID of the root directory (typically 0)
    pub root_inode: u64,

    // Encryption fields
    /// Is this filesystem encrypted?
    pub encrypted: bool,
    /// Salt for Argon2 key derivation (16 bytes)
    pub encryption_salt: [u8; 16],
    /// Encryption version/algorithm identifier
    pub encryption_version: u8,

    /// On-disk format version.
    ///
    /// **Must stay the last field.** Appending it leaves every existing field at
    /// its historical offset, so a pre-versioning image decodes cleanly: its
    /// `bincode` payload is 82 bytes and the remainder of block 0 is zero padding,
    /// so this field reads back as `0`, which [`Self::is_legacy_inode_format`]
    /// correctly classifies as v1.
    ///
    /// Adding the field in the middle instead would shift every subsequent field
    /// and silently corrupt every existing image.
    pub format_version: u32,

    /// Migration progress cursor: inode ids strictly below this have already been
    /// rewritten in the current format.
    ///
    /// An in-place format migration rewrites one inode at a time, so a crash can
    /// leave an image holding *both* encodings. A single `format_version` cannot
    /// describe that state, and reading a v1 record with the v2 decoder (or worse,
    /// reading it "successfully" with garbage values) would corrupt the mount.
    ///
    /// Recording the cursor makes the mixed state explicit and safe: readers decode
    /// each slot according to its position, so a migration is simply resumable and
    /// idempotent. `0` means "no migration in progress".
    pub migration_cursor: u64,

    /// Keyed BLAKE2b-256 authentication MAC over the SuperBlock header fields `[0..94)`.
    ///
    /// **Must stay the last field.** Zero (`[0u8; 32]`) on unencrypted images and
    /// legacy pre-MAC `v1`/`v2` encrypted images; always non-zero and mandatory on `v3`
    /// (`XAES-256-GCM`) and newly created/updated `v2` encrypted images to prevent
    /// silent version-downgrade and salt/format tampering attacks.
    pub header_mac: [u8; 32],
}

impl SuperBlock {
    /// Magic number identifying the OIFS file system ("OIFS" in ASCII)
    pub const MAGIC: u32 = 0x4F494653; // "OIFS" in hex (O=4F, I=49, F=46, S=53)

    /// Original layout: inodes stored as packed `bincode` records.
    ///
    /// Read-only. A v1 image stays fully usable, but keeps writing v1 records until
    /// it is upgraded, so an image never contains a mix of both encodings.
    pub const FORMAT_VERSION_LEGACY: u32 = 1;

    /// Fixed 256-byte inode records with explicit little-endian fields and zeroed
    /// reserved space (see [`crate::inode_format`]).
    pub const FORMAT_VERSION_FIXED_INODE: u32 = crate::inode_format::INODE_FORMAT_V2;

    /// Returns `true` when inodes are still stored in the legacy `bincode` layout.
    ///
    /// Both `0` (read from zero padding in a pre-versioning image) and `1` mean v1.
    pub fn is_legacy_inode_format(&self) -> bool {
        self.format_version < Self::FORMAT_VERSION_FIXED_INODE
    }

    /// Format version to use for the whole image when encoding or decoding inodes.
    ///
    /// Prefer [`Self::inode_record_version_for`] on the write path: during a
    /// migration the answer legitimately differs per inode.
    pub fn inode_record_version(&self) -> u32 {
        if self.is_legacy_inode_format() {
            Self::FORMAT_VERSION_LEGACY
        } else {
            Self::FORMAT_VERSION_FIXED_INODE
        }
    }

    /// Format version to use for one specific inode slot.
    ///
    /// During a migration the superblock still advertises the legacy version (so an
    /// interrupted migration stays readable), while slots below
    /// [`Self::migration_cursor`] already hold current-format records.
    pub fn inode_record_version_for(&self, inode_id: u64) -> u32 {
        if !self.is_legacy_inode_format() || inode_id < self.migration_cursor {
            Self::FORMAT_VERSION_FIXED_INODE
        } else {
            Self::FORMAT_VERSION_LEGACY
        }
    }

    /// `true` while a format migration is partially applied.
    pub fn is_migration_in_progress(&self) -> bool {
        self.is_legacy_inode_format() && self.migration_cursor > 0
    }

    /// Creates a new SuperBlock for a file system with the given total number of blocks
    ///
    /// # Arguments
    /// * `total_blocks` - Total number of blocks available in the file system
    ///
    /// # Layout Calculation
    /// - Block 0: SuperBlock
    /// - Block 1: Inode Bitmap (1 block = up to 32,768 inodes)
    /// - Block 2: Data Bitmap (1 block = up to 32,768 data blocks)
    /// - Block 3+: Inode Table (dynamically sized based on available space)
    /// - Remaining: Data Blocks
    ///
    /// # Panics
    /// Panics if `total_blocks < 5` (minimum: superblock + 2 bitmaps + 1 inode table + 1 data)
    pub fn new(total_blocks: u64) -> Self {
        Self::new_v3(total_blocks, false)
    }

    /// Creates a new SuperBlock with the v3 layout.
    ///
    /// The metadata regions are laid out as
    ///
    /// ```text
    /// [superblock][inode bitmap: N][data bitmap: M][journal: J][inode table: T][data area]
    /// ```
    ///
    /// `N` and `M` grow with the image, so the data area is no longer capped at
    /// the 32,768 blocks a single bitmap block can track.
    pub fn new_v3(total_blocks: u64, journaled: bool) -> Self {
        let journal_blocks = if journaled {
            crate::journal::JOURNAL_RESERVED_BLOCKS
        } else {
            0
        };

        // The inode table keeps the historical sizing (at most 1024 blocks, or
        // a quarter of the remaining space) but the records are 256 bytes
        // wide, so a block holds 16 inodes.
        let inodes_per_block = Self::INODE_SLOTS_PER_BLOCK;
        // The historical table size (1024 blocks) is kept, so the data area
        // starts where it always did; the table now honestly reports the
        // 16,384 inodes that fit into 1024 blocks of 256-byte records.
        let inode_table_blocks_cap: u64 = 1024;

        // The bitmaps and the table share the space below the metadata. The
        // sizes are derived in a single pass: an iterative fixed point would
        // blow up the symbolic proofs (CBMC explores every branch of every
        // iteration).
        //
        //   * the inode table keeps the historical size (at most 1024 blocks),
        //   * the inode bitmap covers the inodes of that table,
        //   * the data bitmap covers everything that is left.
        let metadata_blocks = 1 + 1 + 1 + journal_blocks;
        let inode_table_blocks = if total_blocks > metadata_blocks + inode_table_blocks_cap {
            inode_table_blocks_cap
        } else {
            (total_blocks
                .saturating_sub(metadata_blocks)
                .saturating_sub(1)
                / 4)
            .max(1)
        };
        let inode_count = inode_table_blocks * inodes_per_block;
        let inode_bitmap_blocks = inode_count.div_ceil(Self::BITMAP_BLOCK_BITS).max(1);
        let data_blocks = total_blocks
            .saturating_sub(1 + inode_bitmap_blocks + 1 + journal_blocks + inode_table_blocks);
        let data_bitmap_blocks = data_blocks.div_ceil(Self::BITMAP_BLOCK_BITS).max(1);

        let inode_count = inode_table_blocks * inodes_per_block;
        let inode_bitmap_block = 1;
        let data_bitmap_block = inode_bitmap_block + inode_bitmap_blocks;
        let inode_table_block = data_bitmap_block + data_bitmap_blocks + journal_blocks;
        let data_block_start = inode_table_block + inode_table_blocks;

        assert!(
            total_blocks > data_block_start,
            "File system too small for the requested metadata layout"
        );

        Self {
            magic: Self::MAGIC,
            block_size: crate::BLOCK_SIZE as u32,
            block_count: total_blocks,
            inode_bitmap_block,
            data_bitmap_block,
            inode_table_block,
            inode_count,
            data_block_start,
            root_inode: 0,
            encrypted: false,
            encryption_salt: [0u8; 16],
            encryption_version: 0,
            format_version: Self::FORMAT_VERSION_V3_LAYOUT,
            migration_cursor: 0,
            header_mac: [0u8; 32],
        }
    }

    /// Creates a new SuperBlock, placing the inode table at `inode_table_block`.
    ///
    /// Journaled images reuse this with a table start past the reserved journal
    /// region, so both layouts share one sizing formula and stay provably
    /// non-overlapping.
    ///
    /// # Panics
    /// Panics if `total_blocks` cannot hold the metadata regions plus one data block.
    pub fn new_with_layout(total_blocks: u64, inode_table_block: u64) -> Self {
        let reserved = inode_table_block;
        assert!(
            total_blocks >= reserved + 2,
            "File system too small for the requested metadata layout"
        );

        let inode_bitmap_block = 1;
        let data_bitmap_block = 2;

        // Blocks available after fixed metadata (superblock + 2 bitmaps + any reserved journal)
        let available = total_blocks - reserved;

        // Maximum inodes the bitmap can track (1 block = 4096 * 8 = 32,768 bits)
        let bitmap_max_inodes: u64 = 4096 * 8;

        // Standard inode capacity sizing (historical 128 bytes ratio yields standard 1024 blocks = 32,768 inodes)
        let inodes_per_block: u64 = 4096 / 128;

        // Maximum inode table blocks to fill the bitmap
        let inode_table_blocks_cap = bitmap_max_inodes / inodes_per_block; // = 1024

        // If the filesystem has room for the standard 1024 inode table blocks (plus at least 1 data block),
        // allocate the standard 1024 blocks (32,768 inodes) for full capacity and backward compatibility.
        // For smaller filesystems, dynamically size the table up to 25% of available space.
        let inode_table_blocks = if total_blocks > inode_table_block + inode_table_blocks_cap {
            inode_table_blocks_cap // = 1024 blocks = 32,768 inodes
        } else {
            (available.saturating_sub(1) / 4).min(inode_table_blocks_cap)
        };

        let inode_count = inode_table_blocks * inodes_per_block;
        let data_block_start = inode_table_block + inode_table_blocks;

        Self {
            magic: Self::MAGIC,
            block_size: crate::BLOCK_SIZE as u32,
            block_count: total_blocks,
            inode_bitmap_block,
            data_bitmap_block,
            inode_table_block,
            inode_count,
            data_block_start,
            root_inode: 0,
            // Encryption fields (default: not encrypted)
            encrypted: false,
            encryption_salt: [0u8; 16],
            encryption_version: 0,
            // New images are always written in the current inode format.
            format_version: Self::FORMAT_VERSION_FIXED_INODE,
            migration_cursor: 0,
            header_mac: [0u8; 32],
        }
    }

    /// Creates a SuperBlock for a journaled image, reserving space for the
    /// metadata WAL ring between the data bitmap and the inode table.
    ///
    /// The returned layout is `inode_table_block == 3 + JOURNAL_RESERVED_BLOCKS`,
    /// which is what [`crate::journal::is_journaled_layout`] detects on mount.
    ///
    /// # Panics
    /// Panics if `total_blocks` is too small to hold the journal plus one data block.
    pub fn new_journaled(total_blocks: u64) -> Self {
        Self::new_v3(total_blocks, true)
    }

    /// Creates a new SuperBlock with the v3 layout and an optional minimum inode table span.
    ///
    /// Returns `Err` instead of panicking if `total_blocks` is too small to accommodate the
    /// requested metadata regions plus at least one data block.
    pub fn new_v3_with_min_inodes(
        total_blocks: u64,
        journaled: bool,
        min_inode_table_blocks: u64,
    ) -> Result<Self, &'static str> {
        let journal_blocks = if journaled {
            crate::journal::JOURNAL_RESERVED_BLOCKS
        } else {
            0
        };
        let inodes_per_block = Self::INODE_SLOTS_PER_BLOCK;
        let max_table_blocks = Self::MAX_TRACKED_INODES / inodes_per_block; // 2048 blocks = 32,768 inodes
        let default_cap: u64 = 1024;
        let metadata_blocks = 1 + 1 + 1 + journal_blocks;

        let default_table = if total_blocks > metadata_blocks + default_cap {
            default_cap
        } else {
            (total_blocks
                .saturating_sub(metadata_blocks)
                .saturating_sub(1)
                / 4)
            .max(1)
        };
        let min_tbl = min_inode_table_blocks.clamp(1, max_table_blocks);
        let inode_table_blocks = default_table.max(min_tbl).min(max_table_blocks);
        let inode_count = inode_table_blocks * inodes_per_block;
        let inode_bitmap_blocks = inode_count.div_ceil(Self::BITMAP_BLOCK_BITS).max(1);
        let data_blocks = total_blocks
            .saturating_sub(1 + inode_bitmap_blocks + 1 + journal_blocks + inode_table_blocks);
        let data_bitmap_blocks = data_blocks.div_ceil(Self::BITMAP_BLOCK_BITS).max(1);

        let inode_bitmap_block = 1;
        let data_bitmap_block = inode_bitmap_block + inode_bitmap_blocks;
        let inode_table_block = data_bitmap_block + data_bitmap_blocks + journal_blocks;
        let data_block_start = inode_table_block + inode_table_blocks;

        if total_blocks <= data_block_start {
            return Err("Image too small for metadata layout and minimum inode table");
        }

        let sb = Self {
            magic: Self::MAGIC,
            block_size: crate::BLOCK_SIZE as u32,
            block_count: total_blocks,
            inode_bitmap_block,
            data_bitmap_block,
            inode_table_block,
            inode_count,
            data_block_start,
            root_inode: 0,
            encrypted: false,
            encryption_salt: [0u8; 16],
            encryption_version: 0,
            format_version: Self::FORMAT_VERSION_V3_LAYOUT,
            migration_cursor: 0,
            header_mac: [0u8; 32],
        };
        let total_bytes = total_blocks
            .checked_mul(crate::BLOCK_SIZE as u64)
            .and_then(|b| usize::try_from(b).ok())
            .ok_or("Total block count overflows platform image size")?;
        sb.validate(total_bytes)?;
        Ok(sb)
    }

    /// Returns the inclusive `(min_blocks, max_blocks)` `block_count` range that preserves the
    /// current metadata region offsets (`inode_bitmap`, `data_bitmap`, `journal`, `inode_table`),
    /// permitting O(1) in-place grow/shrink without relocating metadata or data blocks.
    pub fn in_place_block_count_range(&self) -> (u64, u64) {
        if self.is_v3_layout() {
            let n = self.inode_bitmap_blocks();
            let m = self.data_bitmap_blocks();
            let j = if self.has_journal_layout() {
                crate::journal::JOURNAL_RESERVED_BLOCKS
            } else {
                0
            };
            let t = self.data_block_start.saturating_sub(self.inode_table_block);
            // Match `Self::data_bitmap_blocks()`, which derives `data_blocks` using `+ 1` for
            // the bitmap slot placeholder (`1 + N + 1 + J + T`).
            let base = 1u64
                .saturating_add(n)
                .saturating_add(1)
                .saturating_add(j)
                .saturating_add(t);
            let max_blocks = base.saturating_add(m.saturating_mul(Self::BITMAP_BLOCK_BITS));
            let min_data = self.data_block_start.saturating_add(1);
            let min_blocks = if m <= 1 {
                min_data
            } else {
                base.saturating_add((m - 1).saturating_mul(Self::BITMAP_BLOCK_BITS))
                    .saturating_add(1)
                    .max(min_data)
            };
            (min_blocks, max_blocks)
        } else {
            let min_blocks = self.data_block_start.saturating_add(1);
            let max_blocks = self
                .data_block_start
                .saturating_add(Self::BITMAP_BLOCK_BITS);
            (min_blocks, max_blocks)
        }
    }

    /// Returns `true` when this image reserves a metadata WAL region.
    pub fn has_journal_layout(&self) -> bool {
        if self.is_v3_layout() {
            // The v3 layout places the journal region between the data bitmap
            // and the inode table.
            let without_journal = 1 + self.inode_bitmap_blocks() + self.data_bitmap_blocks();
            self.inode_table_block == without_journal + crate::journal::JOURNAL_RESERVED_BLOCKS
        } else {
            crate::journal::is_journaled_layout(self)
        }
    }

    /// The block holding the journal header (the ring follows it).
    ///
    /// The legacy layouts place it at the fixed
    /// [`crate::journal::JOURNAL_HEADER_BLOCK`]. The v3 layout places it right
    /// after the data bitmap, whose span grows with the image, so the fixed
    /// block would overlap the data bitmap of any image whose data area needs
    /// more than one bitmap block. For a single-block data bitmap both
    /// answers agree (`1 + 1 + 1 == 3`).
    pub fn journal_header_block(&self) -> u64 {
        if self.is_v3_layout() {
            self.data_bitmap_block + self.data_bitmap_blocks()
        } else {
            crate::journal::JOURNAL_HEADER_BLOCK
        }
    }

    /// Number of inode ids the inode bitmap can track (one bitmap block).
    pub const MAX_TRACKED_INODES: u64 = 4096 * 8;

    /// Number of 256-byte inode slots that fit in one inode-table block.
    pub const INODE_SLOTS_PER_BLOCK: u64 =
        crate::BLOCK_SIZE as u64 / crate::inode_format::INODE_SLOT_SIZE as u64;

    /// The number of inode slots that actually fit in the inode table.
    ///
    /// The historical layout sized the table with the old 128-byte `bincode`
    /// records, so `inode_count` can be *twice* the number of 256-byte slots
    /// that fit between `inode_table_block` and `data_block_start`. Ids beyond
    /// the real capacity would address the data area, so they must never be
    /// used.
    pub fn inode_table_capacity(&self) -> u64 {
        let table_blocks = self.data_block_start.saturating_sub(self.inode_table_block);
        table_blocks.saturating_mul(Self::INODE_SLOTS_PER_BLOCK)
    }

    /// The format version of the v3 layout (multi-block bitmaps).
    ///
    /// The v1/v2 layouts always use a single bitmap block, which caps the
    /// data area at 32,768 blocks (128 MiB) and the inode count at 32,768
    ///. The v3 layout sizes the bitmaps with the image.
    pub const FORMAT_VERSION_V3_LAYOUT: u32 = 3;

    /// The number of bits a single bitmap block tracks.
    pub const BITMAP_BLOCK_BITS: u64 = 4096 * 8;

    /// Returns `true` when the image uses the v3 layout.
    pub fn is_v3_layout(&self) -> bool {
        self.format_version >= Self::FORMAT_VERSION_V3_LAYOUT
    }

    /// The number of blocks the inode bitmap spans.
    pub fn inode_bitmap_blocks(&self) -> u64 {
        if self.is_v3_layout() {
            self.inode_count.div_ceil(Self::BITMAP_BLOCK_BITS).max(1)
        } else {
            1
        }
    }

    fn exact_v3_data_bitmap_blocks(&self) -> Option<u64> {
        let inode_bitmap_blocks = self.inode_bitmap_blocks();
        let table_blocks = self.data_block_start.checked_sub(self.inode_table_block)?;
        for journal_blocks in [0u64, crate::journal::JOURNAL_RESERVED_BLOCKS] {
            let fixed = 1u64
                .checked_add(inode_bitmap_blocks)?
                .checked_add(1)?
                .checked_add(journal_blocks)?
                .checked_add(table_blocks)?;
            let data_blocks = self.block_count.saturating_sub(fixed);
            let bitmap_blocks = data_blocks.div_ceil(Self::BITMAP_BLOCK_BITS).max(1);
            let expected_itbl = 1u64
                .checked_add(inode_bitmap_blocks)?
                .checked_add(bitmap_blocks)?
                .checked_add(journal_blocks)?;
            if self.inode_table_block == expected_itbl {
                return Some(bitmap_blocks);
            }
        }
        None
    }

    /// The number of blocks the data bitmap spans.
    ///
    /// The span is derived exactly as [`Self::new_v3`] computed it, so the
    /// layout and the derivation always agree. The journal region sits
    /// between the data bitmap and the inode table, so both possibilities are
    /// tried and the one that matches the recorded inode table offset wins.
    pub fn data_bitmap_blocks(&self) -> u64 {
        if !self.is_v3_layout() {
            return 1;
        }
        self.exact_v3_data_bitmap_blocks().unwrap_or(1)
    }

    /// The number of inode ids that may be used.
    ///
    /// Bounded by the table capacity, by the inode bitmap and by the claimed
    /// `inode_count`, whichever is smallest.
    pub fn usable_inode_count(&self) -> u64 {
        self.inode_count
            .min(self.inode_table_capacity())
            .min(Self::MAX_TRACKED_INODES)
    }

    /// Returns `true` when `header_mac` is populated (non-zero).
    #[inline]
    pub fn has_header_mac(&self) -> bool {
        self.header_mac != [0u8; 32]
    }

    /// Serializes the 94-byte canonical representation of all `SuperBlock` fields
    /// preceding `header_mac` using explicit little-endian encoding.
    #[inline]
    pub fn header_mac_canonical_bytes(&self) -> [u8; 94] {
        let mut out = [0u8; 94];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..8].copy_from_slice(&self.block_size.to_le_bytes());
        out[8..16].copy_from_slice(&self.block_count.to_le_bytes());
        out[16..24].copy_from_slice(&self.inode_bitmap_block.to_le_bytes());
        out[24..32].copy_from_slice(&self.data_bitmap_block.to_le_bytes());
        out[32..40].copy_from_slice(&self.inode_table_block.to_le_bytes());
        out[40..48].copy_from_slice(&self.inode_count.to_le_bytes());
        out[48..56].copy_from_slice(&self.data_block_start.to_le_bytes());
        out[56..64].copy_from_slice(&self.root_inode.to_le_bytes());
        out[64] = u8::from(self.encrypted);
        out[65..81].copy_from_slice(&self.encryption_salt);
        out[81] = self.encryption_version;
        out[82..86].copy_from_slice(&self.format_version.to_le_bytes());
        out[86..94].copy_from_slice(&self.migration_cursor.to_le_bytes());
        out
    }

    /// Validates superblock bounds, layout geometry, and alignment invariants against mapped image size.
    pub fn validate(&self, mmap_len: usize) -> Result<(), &'static str> {
        if self.magic != Self::MAGIC {
            return Err("Invalid filesystem magic number");
        }
        if self.block_size as usize != crate::BLOCK_SIZE {
            return Err("Invalid block size (must be 4096)");
        }
        if self.block_count < 5 {
            return Err("Total block count too small (minimum 5 blocks)");
        }
        let total_bytes = match self.block_count.checked_mul(crate::BLOCK_SIZE as u64) {
            Some(bytes) => bytes,
            None => return Err("Total block count integer overflow"),
        };
        if total_bytes as usize > mmap_len {
            return Err("Filesystem block count exceeds mapped file image size");
        }
        if self.inode_bitmap_block != 1 {
            return Err("Invalid inode bitmap block (must be block 1)");
        }
        if self.data_bitmap_block != 2 {
            return Err("Invalid data bitmap block (must be block 2)");
        }
        if self.inode_table_block <= self.data_bitmap_block {
            return Err("Inode table block overlaps bitmaps or superblock");
        }
        if self.inode_table_block > self.data_block_start {
            return Err("Inode table block start exceeds data block start");
        }
        if self.data_block_start > self.block_count {
            return Err("Data block start exceeds total block count");
        }
        if self.data_block_start == self.block_count {
            return Err("No data blocks available in filesystem");
        }
        if self.inode_count == 0 {
            return Err("Inode count cannot be zero");
        }
        if self.inode_count > Self::MAX_TRACKED_INODES {
            return Err("Inode count exceeds the capacity of the inode bitmap");
        }
        // The usable inode ids must fit in the inode table: an id beyond the
        // table would address the data area.
        let usable = self.usable_inode_count();
        let table_blocks = usable.div_ceil(Self::INODE_SLOTS_PER_BLOCK);
        let table_end = self.inode_table_block.checked_add(table_blocks);
        if table_end != Some(self.data_block_start) && table_end > Some(self.data_block_start) {
            return Err("Inode table does not fit before the data area");
        }
        if self.root_inode >= usable {
            return Err("Root inode ID exceeds the usable inode count");
        }
        if self.format_version > Self::FORMAT_VERSION_V3_LAYOUT {
            return Err("Unsupported filesystem format version");
        }
        if self.migration_cursor > usable {
            return Err("Migration cursor exceeds usable inode count");
        }
        if self.encrypted {
            if self.encryption_version != crate::encryption::ENCRYPTION_SCHEME_LEGACY
                && self.encryption_version != crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND
                && self.encryption_version != crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3
            {
                return Err("Unsupported encryption scheme version");
            }
            if self.encryption_version == crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3
                && !self.has_header_mac()
            {
                return Err("v3 encrypted filesystem requires header authentication MAC");
            }
        } else {
            if self.encryption_version != 0 {
                return Err("Unencrypted filesystem has non-zero encryption version");
            }
            if self.has_header_mac() {
                return Err("Unencrypted filesystem has non-zero header MAC");
            }
        }
        // The v3 layout records the bitmap spans implicitly: the regions must
        // fit exactly into the recorded offsets, and for ALL format versions
        // the data bitmap must cover every block in the data area.
        let data_blocks = self.block_count - self.data_block_start;
        let data_bitmap_blocks = if self.is_v3_layout() {
            let inode_bitmap_end = self.inode_bitmap_block + self.inode_bitmap_blocks();
            if self.data_bitmap_block != inode_bitmap_end {
                return Err("Data bitmap does not follow the inode bitmap");
            }
            let Some(m) = self.exact_v3_data_bitmap_blocks() else {
                return Err("Inode table does not match v3 data bitmap geometry");
            };
            let data_bitmap_end = self.data_bitmap_block + m;
            let journal_blocks = if self.has_journal_layout() {
                crate::journal::JOURNAL_RESERVED_BLOCKS
            } else {
                0
            };
            if self.inode_table_block != data_bitmap_end + journal_blocks {
                return Err("Inode table does not follow the data bitmap");
            }
            m
        } else {
            1
        };
        if data_blocks > data_bitmap_blocks.saturating_mul(Self::BITMAP_BLOCK_BITS) {
            return Err("Data area exceeds data bitmap capacity");
        }
        Ok(())
    }
}

/// Byte offset inside Block 0 for the 64-byte [`FeatureFlagsHeader`] slot (`[128..192)`).
pub const FEATURE_FLAGS_OFFSET: usize = 128;
/// Fixed byte size of [`FeatureFlagsHeader`] on disk.
pub const FEATURE_FLAGS_LEN: usize = 64;
/// ASCII magic bytes identifying an initialized [`FeatureFlagsHeader`] (`"OIFX"`).
pub const FEATURE_FLAGS_MAGIC: [u8; 4] = *b"OIFX";
/// Current [`FeatureFlagsHeader`] wire format version.
pub const FEATURE_FLAGS_VERSION: u16 = 1;
/// Bitmask of `compat_flags` understood by this binary.
pub const SUPPORTED_COMPAT_FLAGS: u64 = 0;
/// Bitmask of `ro_compat_flags` understood by this binary.
pub const SUPPORTED_RO_COMPAT_FLAGS: u64 = 0;
/// `incompat_flags` bit enabling CRC32C trailers (`[4088..4096)`) on indirect pointer blocks
/// (511 pointers + `OIND` trailer) and directory blocks (4088B data + `ODIR` trailer).
pub const FEATURE_INCOMPAT_METADATA_CRC: u64 = 1 << 0;
/// Bitmask of `incompat_flags` understood by this binary.
pub const SUPPORTED_INCOMPAT_FLAGS: u64 = FEATURE_INCOMPAT_METADATA_CRC;

/// Byte offset inside Block 0 for the 64-byte [`MasterFencingSlot`] (`[192..256)`).
pub const MASTER_FENCING_OFFSET: usize = 192;
/// Fixed byte size of [`MasterFencingSlot`] on disk.
pub const MASTER_FENCING_LEN: usize = 64;
/// ASCII magic bytes identifying an initialized [`MasterFencingSlot`] (`"OFEN"`).
pub const MASTER_FENCING_MAGIC: [u8; 4] = *b"OFEN";
/// Current [`MasterFencingSlot`] wire format version.
pub const MASTER_FENCING_VERSION: u16 = 1;

const FEATURE_FLAGS_MAC_DOMAIN: &[u8] = b"OIFS-FEATURE-FLAGS-MAC-V1";
const MASTER_FENCING_MAC_DOMAIN: &[u8] = b"OIFS-MASTER-FENCING-MAC-V1";

/// Mount compatibility outcome evaluated from [`FeatureFlagsHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureCompatDecision {
    /// All declared flags are supported for full read-write mounting.
    ReadWrite,
    /// Unknown `ro_compat_flags` bits present: mount must downgrade to read-only.
    ForceReadOnly { unknown_ro_compat: u64 },
    /// Unknown `incompat_flags` bits present: fail-closed reject mount.
    Incompatible { unknown_incompat: u64 },
}

/// 64-byte Block 0 `[128..192)` extension header encoding ext4/ZFS-style feature flag sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FeatureFlagsHeader {
    pub ext_version: u16,
    pub compat_flags: u64,
    pub ro_compat_flags: u64,
    pub incompat_flags: u64,
}

impl FeatureFlagsHeader {
    /// Creates a v1 [`FeatureFlagsHeader`] with explicit feature bitmasks.
    #[inline]
    pub const fn new(compat_flags: u64, ro_compat_flags: u64, incompat_flags: u64) -> Self {
        Self {
            ext_version: FEATURE_FLAGS_VERSION,
            compat_flags,
            ro_compat_flags,
            incompat_flags,
        }
    }

    /// Returns `true` when `FEATURE_INCOMPAT_METADATA_CRC` is active on this container.
    #[inline]
    pub const fn has_metadata_crc(&self) -> bool {
        (self.incompat_flags & FEATURE_INCOMPAT_METADATA_CRC) != 0
    }

    /// Evaluates mount compatibility (`incompat` > `ro_compat` > `compat`).
    #[inline]
    pub const fn classify_mount_compatibility(&self) -> FeatureCompatDecision {
        let unknown_incompat = self.incompat_flags & !SUPPORTED_INCOMPAT_FLAGS;
        if unknown_incompat != 0 {
            return FeatureCompatDecision::Incompatible { unknown_incompat };
        }
        let unknown_ro_compat = self.ro_compat_flags & !SUPPORTED_RO_COMPAT_FLAGS;
        if unknown_ro_compat != 0 {
            return FeatureCompatDecision::ForceReadOnly { unknown_ro_compat };
        }
        FeatureCompatDecision::ReadWrite
    }

    /// Serializes this header into its fixed 64-byte little-endian on-disk slot.
    pub fn encode_into_slice(
        &self,
        sb: &SuperBlock,
        key: Option<&crate::encryption::EncryptionKey>,
    ) -> [u8; FEATURE_FLAGS_LEN] {
        let mut out = [0u8; FEATURE_FLAGS_LEN];
        out[0..4].copy_from_slice(&FEATURE_FLAGS_MAGIC);
        out[4..6].copy_from_slice(&self.ext_version.to_le_bytes());
        out[6..8].copy_from_slice(&0u16.to_le_bytes());
        out[8..16].copy_from_slice(&self.compat_flags.to_le_bytes());
        out[16..24].copy_from_slice(&self.ro_compat_flags.to_le_bytes());
        out[24..32].copy_from_slice(&self.incompat_flags.to_le_bytes());
        let crc = crate::journal::crc32c(&out[..32]);
        out[32..36].copy_from_slice(&crc.to_le_bytes());
        if sb.encrypted
            && let Some(k) = key
        {
            let payload_36: &[u8; 36] = out[..36].try_into().expect("36-byte header prefix");
            let mac = crate::encryption::compute_block0_ext_mac(
                FEATURE_FLAGS_MAC_DOMAIN,
                k,
                sb,
                payload_36,
            );
            out[36..64].copy_from_slice(&mac);
        }
        out
    }

    /// Decodes a 64-byte [`FeatureFlagsHeader`] slot, returning `Ok(None)` for all-zero legacy slots.
    pub fn decode_from_slice(
        raw: &[u8; FEATURE_FLAGS_LEN],
        encrypted: bool,
    ) -> Result<Option<(Self, [u8; 28])>, &'static str> {
        if raw.iter().all(|&b| b == 0) {
            return Ok(None);
        }
        if raw[0..4] != FEATURE_FLAGS_MAGIC {
            return Err("Invalid feature flags header magic");
        }
        let ext_version = u16::from_le_bytes([raw[4], raw[5]]);
        if ext_version != FEATURE_FLAGS_VERSION {
            return Err("Unsupported feature flags header version");
        }
        if u16::from_le_bytes([raw[6], raw[7]]) != 0 {
            return Err("Non-zero reserved field in feature flags header");
        }
        let stored_crc = u32::from_le_bytes([raw[32], raw[33], raw[34], raw[35]]);
        if crate::journal::crc32c(&raw[..32]) != stored_crc {
            return Err("Feature flags header CRC32C mismatch");
        }
        let mut mac = [0u8; 28];
        mac.copy_from_slice(&raw[36..64]);
        if encrypted {
            if mac == [0u8; 28] {
                return Err("Encrypted feature flags header requires authentication MAC");
            }
        } else if mac != [0u8; 28] {
            return Err("Unencrypted feature flags header has non-zero MAC");
        }
        let header = Self {
            ext_version,
            compat_flags: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            ro_compat_flags: u64::from_le_bytes(raw[16..24].try_into().unwrap()),
            incompat_flags: u64::from_le_bytes(raw[24..32].try_into().unwrap()),
        };
        Ok(Some((header, mac)))
    }

    /// Decodes [`FeatureFlagsHeader`] from a full Block 0 buffer (`>= 4096` bytes).
    pub fn decode_from_block0(
        block0: &[u8],
        encrypted: bool,
    ) -> Result<Option<(Self, [u8; 28])>, &'static str> {
        if block0.len() < FEATURE_FLAGS_OFFSET + FEATURE_FLAGS_LEN {
            return Err("Block 0 buffer too small for feature flags header");
        }
        let raw: &[u8; FEATURE_FLAGS_LEN] = block0
            [FEATURE_FLAGS_OFFSET..FEATURE_FLAGS_OFFSET + FEATURE_FLAGS_LEN]
            .try_into()
            .expect("64-byte slice");
        Self::decode_from_slice(raw, encrypted)
    }

    /// Verifies the 28-byte keyed MAC inside an encoded [`FeatureFlagsHeader`] slot.
    pub fn verify_mac(
        raw: &[u8; FEATURE_FLAGS_LEN],
        sb: &SuperBlock,
        key: &crate::encryption::EncryptionKey,
    ) -> bool {
        let payload_36: &[u8; 36] = raw[..36].try_into().expect("36-byte header prefix");
        let stored_mac: &[u8; 28] = raw[36..64].try_into().expect("28-byte MAC tail");
        crate::encryption::verify_block0_ext_mac(
            FEATURE_FLAGS_MAC_DOMAIN,
            key,
            sb,
            payload_36,
            stored_mac,
        )
    }
}

/// 64-byte Block 0 `[192..256)` slot recording the active monotonic writer fencing token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MasterFencingSlot {
    pub slot_version: u16,
    pub master_epoch: u64,
    pub updated_at_ms: u64,
    pub owner_id: [u8; 8],
}

impl MasterFencingSlot {
    /// Creates a v1 [`MasterFencingSlot`].
    #[inline]
    pub const fn new(master_epoch: u64, updated_at_ms: u64, owner_id: [u8; 8]) -> Self {
        Self {
            slot_version: MASTER_FENCING_VERSION,
            master_epoch,
            updated_at_ms,
            owner_id,
        }
    }

    /// Serializes this fencing slot into its fixed 64-byte little-endian wire encoding.
    pub fn encode_into_slice(
        &self,
        sb: &SuperBlock,
        key: Option<&crate::encryption::EncryptionKey>,
    ) -> [u8; MASTER_FENCING_LEN] {
        let mut out = [0u8; MASTER_FENCING_LEN];
        out[0..4].copy_from_slice(&MASTER_FENCING_MAGIC);
        out[4..6].copy_from_slice(&self.slot_version.to_le_bytes());
        out[6..8].copy_from_slice(&0u16.to_le_bytes());
        out[8..16].copy_from_slice(&self.master_epoch.to_le_bytes());
        out[16..24].copy_from_slice(&self.updated_at_ms.to_le_bytes());
        out[24..32].copy_from_slice(&self.owner_id);
        let crc = crate::journal::crc32c(&out[..32]);
        out[32..36].copy_from_slice(&crc.to_le_bytes());
        if sb.encrypted
            && let Some(k) = key
        {
            let payload_36: &[u8; 36] = out[..36].try_into().expect("36-byte fencing prefix");
            let mac = crate::encryption::compute_block0_ext_mac(
                MASTER_FENCING_MAC_DOMAIN,
                k,
                sb,
                payload_36,
            );
            out[36..64].copy_from_slice(&mac);
        }
        out
    }

    /// Decodes a 64-byte [`MasterFencingSlot`], returning `Ok(None)` for all-zero legacy slots.
    pub fn decode_from_slice(
        raw: &[u8; MASTER_FENCING_LEN],
        encrypted: bool,
    ) -> Result<Option<(Self, [u8; 28])>, &'static str> {
        if raw.iter().all(|&b| b == 0) {
            return Ok(None);
        }
        if raw[0..4] != MASTER_FENCING_MAGIC {
            return Err("Invalid master fencing slot magic");
        }
        let slot_version = u16::from_le_bytes([raw[4], raw[5]]);
        if slot_version != MASTER_FENCING_VERSION {
            return Err("Unsupported master fencing slot version");
        }
        if u16::from_le_bytes([raw[6], raw[7]]) != 0 {
            return Err("Non-zero reserved field in master fencing slot");
        }
        let stored_crc = u32::from_le_bytes([raw[32], raw[33], raw[34], raw[35]]);
        if crate::journal::crc32c(&raw[..32]) != stored_crc {
            return Err("Master fencing slot CRC32C mismatch");
        }
        let mut mac = [0u8; 28];
        mac.copy_from_slice(&raw[36..64]);
        if encrypted {
            if mac == [0u8; 28] {
                return Err("Encrypted master fencing slot requires authentication MAC");
            }
        } else if mac != [0u8; 28] {
            return Err("Unencrypted master fencing slot has non-zero MAC");
        }
        let mut owner_id = [0u8; 8];
        owner_id.copy_from_slice(&raw[24..32]);
        let slot = Self {
            slot_version,
            master_epoch: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            updated_at_ms: u64::from_le_bytes(raw[16..24].try_into().unwrap()),
            owner_id,
        };
        Ok(Some((slot, mac)))
    }

    /// Decodes [`MasterFencingSlot`] from a full Block 0 buffer (`>= 4096` bytes).
    pub fn decode_from_block0(
        block0: &[u8],
        encrypted: bool,
    ) -> Result<Option<(Self, [u8; 28])>, &'static str> {
        if block0.len() < MASTER_FENCING_OFFSET + MASTER_FENCING_LEN {
            return Err("Block 0 buffer too small for master fencing slot");
        }
        let raw: &[u8; MASTER_FENCING_LEN] = block0
            [MASTER_FENCING_OFFSET..MASTER_FENCING_OFFSET + MASTER_FENCING_LEN]
            .try_into()
            .expect("64-byte slice");
        Self::decode_from_slice(raw, encrypted)
    }

    /// Verifies the 28-byte keyed MAC inside an encoded [`MasterFencingSlot`].
    pub fn verify_mac(
        raw: &[u8; MASTER_FENCING_LEN],
        sb: &SuperBlock,
        key: &crate::encryption::EncryptionKey,
    ) -> bool {
        let payload_36: &[u8; 36] = raw[..36].try_into().expect("36-byte fencing prefix");
        let stored_mac: &[u8; 28] = raw[36..64].try_into().expect("28-byte MAC tail");
        crate::encryption::verify_block0_ext_mac(
            MASTER_FENCING_MAC_DOMAIN,
            key,
            sb,
            payload_36,
            stored_mac,
        )
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that SuperBlock::new always produces valid layout ordering.
    #[kani::proof]
    fn proof_superblock_layout_ordering() {
        let total_blocks: u64 = kani::any();
        // Minimum 5 blocks (enforced by assert in new()), cap for CBMC tractability
        kani::assume(total_blocks >= 5 && total_blocks <= 1_000_000);

        let sb = SuperBlock::new(total_blocks);

        // Magic must always be set correctly
        assert_eq!(sb.magic, SuperBlock::MAGIC);

        // Block size must match
        assert_eq!(sb.block_size, crate::BLOCK_SIZE as u32);

        // Layout ordering: superblock(0) < inode_bitmap < data_bitmap <= inode_table <= data_start
        assert!(sb.inode_bitmap_block < sb.data_bitmap_block);
        assert!(sb.data_bitmap_block < sb.inode_table_block);
        assert!(sb.inode_table_block <= sb.data_block_start);

        // Data must start within the total block range (the original bug)
        assert!(sb.data_block_start <= sb.block_count);

        // Must have at least 1 data block
        assert!(sb.block_count - sb.data_block_start >= 1);

        // Root inode is always 0
        assert_eq!(sb.root_inode, 0);
        kani::cover!(total_blocks == 5, "smallest supported image reached");
        kani::cover!(total_blocks > 1028, "large image reached");
    }

    /// Prove that a large file system fills its inode table and reports the
    /// inodes that actually fit into it.
    ///
    /// The records are 256 bytes wide, so 1024 table blocks hold 16,384
    /// inodes; the historical count of 32,768 did not fit.
    #[kani::proof]
    fn proof_superblock_large_fs_full_inodes() {
        let total_blocks: u64 = kani::any();
        // At total_blocks >= 1028: the full table
        kani::assume(total_blocks >= 1028 && total_blocks <= 1_000_000);

        let sb = SuperBlock::new(total_blocks);
        // The regions must follow each other exactly (the bitmap spans grow
        // with the image, so the offsets are relational).
        assert_eq!(
            sb.inode_table_block,
            1 + sb.inode_bitmap_blocks() + sb.data_bitmap_blocks(),
            "the table must start after the bitmaps"
        );
        let table_blocks = sb.data_block_start - sb.inode_table_block;
        assert_eq!(
            sb.inode_count,
            table_blocks * SuperBlock::INODE_SLOTS_PER_BLOCK,
            "the inode count must match the table capacity"
        );
        assert!(
            table_blocks <= 1024,
            "the table must not exceed its historical size"
        );
        // The bitmap must be able to track every inode.
        assert!(
            sb.inode_bitmap_blocks() * SuperBlock::BITMAP_BLOCK_BITS >= sb.inode_count,
            "the inode bitmap must cover the inode count"
        );
        // And the data bitmap must cover the data area.
        assert!(
            sb.data_bitmap_blocks() * SuperBlock::BITMAP_BLOCK_BITS
                >= sb.block_count - sb.data_block_start,
            "the data bitmap must cover the data area"
        );
        kani::cover!(total_blocks >= 1028, "large filesystem reached");
    }

    /// Prove that the usable inode ids always fit in the inode table.
    ///
    /// An inode id beyond the table would address the data area, so
    /// the usable count must never exceed the table capacity (and the inode
    /// bitmap capacity).
    #[kani::proof]
    fn proof_usable_inode_count_fits_the_table() {
        let total_blocks: u64 = kani::any();
        kani::assume(total_blocks >= 5 && total_blocks <= 1_000_000);

        let sb = SuperBlock::new(total_blocks);
        let usable = sb.usable_inode_count();

        // The bitmap can only track a fixed number of inodes.
        assert!(usable <= SuperBlock::MAX_TRACKED_INODES);
        assert!(sb.inode_count <= SuperBlock::MAX_TRACKED_INODES);

        // The usable ids must fit between the table start and the data area.
        let table_blocks = usable.div_ceil(SuperBlock::INODE_SLOTS_PER_BLOCK);
        let table_end = sb.inode_table_block + table_blocks;
        assert!(
            table_end <= sb.data_block_start,
            "the usable inode ids must fit in the inode table"
        );
        assert!(usable <= sb.inode_table_capacity());
    }

    /// Prove that `in_place_block_count_range` yields a valid SuperBlock at every point
    /// in `[min_blocks, max_blocks]` while keeping `data_bitmap_blocks` and `has_journal_layout` invariant.
    #[kani::proof]
    fn proof_in_place_resize_bounds_sound() {
        let initial_blocks: u64 = kani::any();
        let journaled: bool = kani::any();
        kani::assume((100..=120_000).contains(&initial_blocks));
        let mut sb = SuperBlock::new_v3(initial_blocks, journaled);
        let orig_m = sb.data_bitmap_blocks();
        let orig_n = sb.inode_bitmap_blocks();
        let (min_b, max_b) = sb.in_place_block_count_range();
        assert!(min_b <= sb.block_count && sb.block_count <= max_b);

        let target: u64 = kani::any();
        kani::assume(target >= min_b && target <= max_b);
        sb.block_count = target;
        assert_eq!(sb.data_bitmap_blocks(), orig_m);
        assert_eq!(sb.inode_bitmap_blocks(), orig_n);
        assert_eq!(sb.has_journal_layout(), journaled);
        assert!(sb.block_count - sb.data_block_start <= orig_m * SuperBlock::BITMAP_BLOCK_BITS);
        assert!(sb.validate((target as usize) * crate::BLOCK_SIZE).is_ok());
    }

    /// Prove that `new_v3_with_min_inodes` produces valid non-overlapping layouts matching requested capacity.
    #[kani::proof]
    fn proof_new_v3_with_min_inodes_valid() {
        let total_blocks: u64 = kani::any();
        let min_tbl: u64 = kani::any();
        let journaled: bool = kani::any();
        kani::assume((120..=200_000).contains(&total_blocks));
        kani::assume((1..=2048).contains(&min_tbl));

        if let Ok(sb) = SuperBlock::new_v3_with_min_inodes(total_blocks, journaled, min_tbl) {
            assert_eq!(sb.has_journal_layout(), journaled);
            assert!(sb.usable_inode_count() >= min_tbl * SuperBlock::INODE_SLOTS_PER_BLOCK);
            assert!(sb.data_block_start < sb.block_count);
            assert!(
                sb.validate((total_blocks as usize) * crate::BLOCK_SIZE)
                    .is_ok()
            );
        }
    }

    /// Prove that new SuperBlock defaults to unencrypted.
    #[kani::proof]
    fn proof_superblock_default_unencrypted() {
        let sb = SuperBlock::new(1000);
        assert!(!sb.encrypted);
        assert_eq!(sb.encryption_salt, [0u8; 16]);
        assert_eq!(sb.encryption_version, 0);
    }

    /// Prove that `SuperBlock::new` and `SuperBlock::new_with_layout` agree for the
    /// legacy table start, so journaling cannot silently change legacy geometry.
    #[kani::proof]
    fn proof_v3_layout_keeps_the_legacy_geometry() {
        let total_blocks: u64 = kani::any();
        kani::assume(total_blocks >= 5 && total_blocks <= 1_000_000);

        // The v3 layout keeps the legacy geometry: the table still
        // starts right after the bitmaps and the data area still follows the
        // table. Only the reported inode count changes, because the records are
        // 256 bytes wide.
        let v3 = SuperBlock::new(total_blocks);
        assert_eq!(
            v3.inode_table_block,
            1 + v3.inode_bitmap_blocks() + v3.data_bitmap_blocks()
        );
        assert!(!crate::journal::is_journaled_layout(&v3));
        assert_eq!(v3, SuperBlock::new_v3(total_blocks, false));

        // The legacy layout stays available for the images that use it.
        let legacy = SuperBlock::new_with_layout(total_blocks, 3);
        assert_eq!(legacy.inode_table_block, 3);
        assert!(!crate::journal::is_journaled_layout(&legacy));
        kani::cover!(total_blocks == 5, "minimum legacy layout reached");
    }

    /// Prove that a journaled layout never overlaps the journal region and that
    /// the inode table starts strictly after the reserved journal blocks.
    #[kani::proof]
    fn proof_journaled_layout_non_overlapping() {
        use crate::journal::{
            JOURNAL_HEADER_BLOCK, JOURNAL_INODE_TABLE_BLOCK, JOURNAL_RESERVED_BLOCKS,
        };

        let total_blocks: u64 = kani::any();
        kani::assume(total_blocks >= 1_200 && total_blocks <= 1_000_000);

        let sb = SuperBlock::new_journaled(total_blocks);

        // The journal header occupies block 3; the record ring follows it.
        assert_eq!(JOURNAL_HEADER_BLOCK, 3);
        assert_eq!(JOURNAL_INODE_TABLE_BLOCK, 3 + JOURNAL_RESERVED_BLOCKS);
        assert!(sb.inode_table_block >= JOURNAL_INODE_TABLE_BLOCK);

        // Bitmaps sit before the journal, the inode table after it.
        assert!(sb.inode_bitmap_block < sb.data_bitmap_block);
        assert!(sb.data_bitmap_block <= JOURNAL_HEADER_BLOCK);
        assert!(JOURNAL_HEADER_BLOCK < sb.inode_table_block);

        // No region runs past the end of the image.
        assert!(sb.inode_table_block <= sb.data_block_start);
        assert!(sb.data_block_start <= sb.block_count);
        assert!(sb.block_count - sb.data_block_start >= 1);

        assert!(crate::journal::is_journaled_layout(&sb));
        kani::cover!(total_blocks == 1_200, "minimum journaled image reached");
    }

    /// Prove that a journaled image is strictly larger in metadata than the legacy
    /// image of the same size, so `has_journal_layout` never false-positives.
    #[kani::proof]
    fn proof_journaled_shifts_data_start() {
        let total_blocks: u64 = kani::any();
        kani::assume(total_blocks >= 1_200 && total_blocks <= 1_000_000);

        let legacy = SuperBlock::new(total_blocks);
        let journaled = SuperBlock::new_journaled(total_blocks);

        assert!(journaled.data_block_start > legacy.data_block_start);
        // Inode capacity is unchanged; only the placement moves.
        assert_eq!(journaled.inode_count, legacy.inode_count);
        kani::cover!(total_blocks >= 1_200, "journaled layout reached");
    }

    /// Prove that SuperBlock::validate always accepts validly initialized superblocks.
    #[kani::proof]
    fn proof_superblock_validate_soundness() {
        let total_blocks: u64 = kani::any();
        kani::assume(total_blocks >= 1_200 && total_blocks <= 1_000_000);
        let sb = SuperBlock::new(total_blocks);
        let mmap_len = (total_blocks as usize) * crate::BLOCK_SIZE;
        assert!(sb.validate(mmap_len).is_ok());

        let sb_j = SuperBlock::new_journaled(total_blocks);
        assert!(sb_j.validate(mmap_len).is_ok());
        kani::cover!(sb.validate(mmap_len).is_ok(), "valid superblock accepted");
        kani::cover!(
            sb_j.validate(mmap_len).is_ok(),
            "valid journaled superblock accepted"
        );
    }

    /// Prove that `header_mac` validation rejects unencrypted headers carrying a MAC,
    /// rejects `v3` encrypted headers without a MAC, and that canonical MAC input bytes
    /// bind every critical SuperBlock field injectively.
    #[kani::proof]
    fn proof_superblock_header_mac_validation_policy() {
        let mut plain = SuperBlock::new(2560);
        let non_zero_idx: usize = kani::any();
        kani::assume(non_zero_idx < 32);
        let non_zero_val: u8 = kani::any();
        kani::assume(non_zero_val != 0);
        plain.header_mac[non_zero_idx] = non_zero_val;
        assert!(plain.has_header_mac());
        assert!(plain.validate(2560 * crate::BLOCK_SIZE).is_err());

        let mut v3_no_mac = SuperBlock::new(2560);
        v3_no_mac.encrypted = true;
        v3_no_mac.encryption_version = crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3;
        assert!(!v3_no_mac.has_header_mac());
        assert!(v3_no_mac.validate(2560 * crate::BLOCK_SIZE).is_err());

        let base = SuperBlock::new(2560);
        let base_bytes = base.header_mac_canonical_bytes();

        let mut flip_ver = base;
        flip_ver.encryption_version = kani::any();
        kani::assume(flip_ver.encryption_version != base.encryption_version);
        assert_ne!(flip_ver.header_mac_canonical_bytes(), base_bytes);

        let mut flip_fmt = base;
        flip_fmt.format_version = kani::any();
        kani::assume(flip_fmt.format_version != base.format_version);
        assert_ne!(flip_fmt.header_mac_canonical_bytes(), base_bytes);

        let mut flip_enc = base;
        flip_enc.encrypted = !base.encrypted;
        assert_ne!(flip_enc.header_mac_canonical_bytes(), base_bytes);

        let mut flip_cur = base;
        flip_cur.migration_cursor = kani::any();
        kani::assume(flip_cur.migration_cursor != base.migration_cursor);
        assert_ne!(flip_cur.header_mac_canonical_bytes(), base_bytes);

        let mut flip_blk = base;
        flip_blk.block_count = kani::any();
        kani::assume(flip_blk.block_count != base.block_count);
        assert_ne!(flip_blk.header_mac_canonical_bytes(), base_bytes);
    }

    /// Prove that `[128..192)` (`FeatureFlagsHeader`) and `[192..256)` (`MasterFencingSlot`)
    /// stay strictly disjoint from `SuperBlock` (`[0..126)`) and `KeyslotTable` (`[256..4096)`),
    /// lie inside Sector 0 (`<= 512`), roundtrip unencrypted CRC32C headers cleanly, catch
    /// single-bit flips across all `[0..36)` bytes, and obey `incompat > ro_compat > compat` mount precedence.
    #[kani::proof]
    fn proof_block0_extension_regions_non_overlapping_and_roundtrip() {
        // 1. Disjointness & Sector 0 atomicity bound
        let sb_max_end = 126usize;
        let ff_end = FEATURE_FLAGS_OFFSET + FEATURE_FLAGS_LEN;
        let fence_end = MASTER_FENCING_OFFSET + MASTER_FENCING_LEN;
        assert!(sb_max_end <= FEATURE_FLAGS_OFFSET);
        assert!(ff_end <= MASTER_FENCING_OFFSET);
        assert!(fence_end <= crate::keyslot::KEYSLOT_BLOCK_OFFSET);
        assert!(fence_end <= 512);

        // 2. Legacy all-zero slices decode cleanly as `Ok(None)`
        let zero_ff = [0u8; FEATURE_FLAGS_LEN];
        let zero_fence = [0u8; MASTER_FENCING_LEN];
        assert!(matches!(
            FeatureFlagsHeader::decode_from_slice(&zero_ff, false),
            Ok(None)
        ));
        assert!(matches!(
            MasterFencingSlot::decode_from_slice(&zero_fence, false),
            Ok(None)
        ));

        // 3. Full symbolic precedence over `compat` / `ro_compat` / `incompat`
        let compat: u64 = kani::any();
        let ro_compat: u64 = kani::any();
        let incompat: u64 = kani::any();
        let sym_ff = FeatureFlagsHeader::new(compat, ro_compat, incompat);
        let decision = sym_ff.classify_mount_compatibility();
        let expected_unknown_incompat = incompat & !SUPPORTED_INCOMPAT_FLAGS;
        let expected_unknown_ro = ro_compat & !SUPPORTED_RO_COMPAT_FLAGS;
        if expected_unknown_incompat != 0 {
            assert_eq!(
                decision,
                FeatureCompatDecision::Incompatible {
                    unknown_incompat: expected_unknown_incompat
                }
            );
        } else if expected_unknown_ro != 0 {
            assert_eq!(
                decision,
                FeatureCompatDecision::ForceReadOnly {
                    unknown_ro_compat: expected_unknown_ro
                }
            );
        } else {
            assert_eq!(decision, FeatureCompatDecision::ReadWrite);
        }
        assert_eq!(
            FeatureFlagsHeader::new(0, 0, FEATURE_INCOMPAT_METADATA_CRC)
                .classify_mount_compatibility(),
            FeatureCompatDecision::ReadWrite
        );

        // 4. Concrete-base encode/decode roundtrip + symbolic single-bit flip rejection
        //    (matches `src/inode_format.rs` so CBMC constant-folds base CRC32C).
        let sb = SuperBlock::new(2560);
        let ff = FeatureFlagsHeader::new(
            0x0102_0304_0506_0708,
            0x1122_3344_5566_7788,
            0x99AA_BBCC_DDEE_FF01,
        );
        let ff_bytes = ff.encode_into_slice(&sb, None);
        let decoded_ff = FeatureFlagsHeader::decode_from_slice(&ff_bytes, false)
            .expect("valid ff")
            .expect("non-zero ff");
        assert_eq!(decoded_ff.0, ff);

        let ff_flip_idx: usize = kani::any();
        let ff_flip_bit: u8 = kani::any();
        kani::assume(ff_flip_idx < 36 && ff_flip_bit < 8);
        let mut bad_ff = ff_bytes;
        bad_ff[ff_flip_idx] ^= 1u8 << ff_flip_bit;
        assert!(FeatureFlagsHeader::decode_from_slice(&bad_ff, false).is_err());

        let slot = MasterFencingSlot::new(42, 1_700_000_000_000, [1, 2, 3, 4, 5, 6, 7, 8]);
        let slot_bytes = slot.encode_into_slice(&sb, None);
        let decoded_slot = MasterFencingSlot::decode_from_slice(&slot_bytes, false)
            .expect("valid slot")
            .expect("non-zero slot");
        assert_eq!(decoded_slot.0, slot);

        let s_flip_idx: usize = kani::any();
        let s_flip_bit: u8 = kani::any();
        kani::assume(s_flip_idx < 36 && s_flip_bit < 8);
        let mut bad_slot = slot_bytes;
        bad_slot[s_flip_idx] ^= 1u8 << s_flip_bit;
        assert!(MasterFencingSlot::decode_from_slice(&bad_slot, false).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_superblock_new_layout() {
        let total_blocks = 2560; // 10MB / 4KB
        let sb = SuperBlock::new(total_blocks);

        assert_eq!(sb.magic, SuperBlock::MAGIC);
        assert_eq!(sb.block_size, 4096);
        assert_eq!(sb.block_count, 2560);
        assert_eq!(sb.inode_bitmap_block, 1);
        assert_eq!(sb.data_bitmap_block, 2);
        assert_eq!(sb.inode_table_block, 3);
        // The records are 256 bytes wide, so 1024 table blocks hold 16,384
        // inodes (the historical count of 32,768 did not fit).
        assert_eq!(sb.inode_count, 16_384);
        assert_eq!(sb.data_block_start, 3 + 1024); // 1027
        assert_eq!(sb.root_inode, 0);
        assert!(!sb.encrypted);
    }

    #[test]
    fn test_superblock_serialization_roundtrip() {
        let mut sb = SuperBlock::new(5000);
        sb.encrypted = true;
        sb.encryption_salt = [7u8; 16];
        sb.encryption_version = 1;

        let serialized = bincode::serialize(&sb).expect("serialize sb");
        assert!(serialized.len() <= 4096);

        let deserialized: SuperBlock = bincode::deserialize(&serialized).expect("deserialize sb");
        assert_eq!(deserialized, sb);
    }

    // --- Format versioning -------------------------------------------------

    /// Serialize a SuperBlock the way a pre-versioning build would have: the same
    /// struct minus `format_version`, followed by zero padding out to a full block.
    ///
    /// Returns the full block and the exact v1 payload length. The payload length is
    /// measured from the serializer rather than by scanning for trailing zeros, which
    /// would undercount whenever the last field happens to be zero.
    fn legacy_block0(sb: &SuperBlock) -> (Vec<u8>, usize) {
        #[derive(serde::Serialize)]
        struct SuperBlockV1 {
            magic: u32,
            block_size: u32,
            block_count: u64,
            inode_bitmap_block: u64,
            data_bitmap_block: u64,
            inode_table_block: u64,
            inode_count: u64,
            data_block_start: u64,
            root_inode: u64,
            encrypted: bool,
            encryption_salt: [u8; 16],
            encryption_version: u8,
        }
        let v1 = SuperBlockV1 {
            magic: sb.magic,
            block_size: sb.block_size,
            block_count: sb.block_count,
            inode_bitmap_block: sb.inode_bitmap_block,
            data_bitmap_block: sb.data_bitmap_block,
            inode_table_block: sb.inode_table_block,
            inode_count: sb.inode_count,
            data_block_start: sb.data_block_start,
            root_inode: sb.root_inode,
            encrypted: sb.encrypted,
            encryption_salt: sb.encryption_salt,
            encryption_version: sb.encryption_version,
        };
        let payload = bincode::serialize(&v1).expect("serialize v1");
        let payload_len = payload.len();
        let mut block = vec![0u8; crate::BLOCK_SIZE];
        block[..payload_len].copy_from_slice(&payload);
        (block, payload_len)
    }

    #[test]
    fn test_new_images_declare_the_fixed_inode_format() {
        let sb = SuperBlock::new(2560);
        // The format version also marks the layout: >= 3 means the v3 layout
        // with the v2 (256-byte) inode records.
        assert_eq!(sb.format_version, SuperBlock::FORMAT_VERSION_V3_LAYOUT);
        assert!(!sb.is_legacy_inode_format());
        assert_eq!(
            sb.inode_record_version(),
            SuperBlock::FORMAT_VERSION_FIXED_INODE
        );
        assert_eq!(
            sb.inode_record_version_for(0),
            SuperBlock::FORMAT_VERSION_FIXED_INODE
        );
    }

    #[test]
    fn test_journaled_new_images_also_declare_v2() {
        let sb = SuperBlock::new_journaled(2560);
        assert!(!sb.is_legacy_inode_format());
        assert_eq!(
            sb.inode_record_version(),
            SuperBlock::FORMAT_VERSION_FIXED_INODE
        );
    }

    #[test]
    fn test_legacy_image_reads_back_as_v1() {
        // The compatibility guarantee: a block 0 written before format_version
        // existed must still parse, and must be classified as legacy so its inodes
        // are decoded with the bincode reader rather than the fixed one.
        let created = SuperBlock::new(2560);
        let (block, _) = legacy_block0(&created);
        let parsed: SuperBlock = bincode::deserialize(&block).expect("legacy block 0 parses");

        // Every pre-existing field must survive intact.
        assert_eq!(parsed.magic, created.magic);
        assert_eq!(parsed.block_size, created.block_size);
        assert_eq!(parsed.block_count, created.block_count);
        assert_eq!(parsed.inode_bitmap_block, created.inode_bitmap_block);
        assert_eq!(parsed.data_bitmap_block, created.data_bitmap_block);
        assert_eq!(parsed.inode_table_block, created.inode_table_block);
        assert_eq!(parsed.inode_count, created.inode_count);
        assert_eq!(parsed.data_block_start, created.data_block_start);
        assert_eq!(parsed.root_inode, created.root_inode);
        assert_eq!(parsed.has_journal_layout(), created.has_journal_layout());

        // format_version reads as 0 from the zero padding, which means legacy.
        assert_eq!(parsed.format_version, 0);
        assert!(parsed.is_legacy_inode_format());
        assert_eq!(
            parsed.inode_record_version(),
            SuperBlock::FORMAT_VERSION_LEGACY
        );
    }

    #[test]
    fn test_explicit_v1_version_is_also_legacy() {
        let mut sb = SuperBlock::new(2560);
        sb.format_version = SuperBlock::FORMAT_VERSION_LEGACY;
        assert!(sb.is_legacy_inode_format());
        assert_eq!(sb.inode_record_version(), SuperBlock::FORMAT_VERSION_LEGACY);
    }

    #[test]
    fn test_unknown_future_version_is_read_as_current_family() {
        // Forward compatibility: a newer binary must not silently downgrade the
        // decode family of an image written by a newer format.
        let mut sb = SuperBlock::new(2560);
        sb.format_version = 99;
        assert!(!sb.is_legacy_inode_format());
        assert_eq!(
            sb.inode_record_version(),
            SuperBlock::FORMAT_VERSION_FIXED_INODE
        );
    }

    #[test]
    fn test_appending_format_version_did_not_move_existing_offsets() {
        // The reason format_version must be the final field: the v1 payload must be
        // a byte-exact prefix of the v2 payload.
        let sb = SuperBlock::new(2560);
        let v2 = bincode::serialize(&sb).expect("serialize v2");
        let (_, v1_len) = legacy_block0(&sb);

        assert_eq!(
            &v2[..v1_len],
            &bincode::serialize(&SuperBlock {
                format_version: SuperBlock::FORMAT_VERSION_LEGACY,
                ..sb
            })
            .expect("serialize v2 as legacy")[..v1_len],
            "all pre-existing fields must keep their exact byte offsets"
        );
        assert_eq!(
            v2.len(),
            v1_len + 4 + 8 + 32,
            "the only difference must be the appended format_version + migration_cursor + header_mac"
        );
    }

    #[test]
    fn test_validate_rejects_unknown_versions_and_inconsistent_encryption_flags() {
        let total_blocks = 2560u64;
        let mmap_len = (total_blocks as usize) * crate::BLOCK_SIZE;

        // Baseline valid unencrypted v3 superblock passes.
        let base = SuperBlock::new(total_blocks);
        assert!(base.validate(mmap_len).is_ok());

        // Unknown future format_version must be rejected.
        let mut bad_fmt = base;
        bad_fmt.format_version = 999;
        assert!(bad_fmt.validate(mmap_len).is_err());

        // Out-of-bounds migration_cursor must be rejected.
        let mut bad_cursor = base;
        bad_cursor.migration_cursor = base.usable_inode_count() + 1;
        assert!(bad_cursor.validate(mmap_len).is_err());

        // Unencrypted image with non-zero encryption_version must be rejected.
        let mut bad_plain_enc = base;
        bad_plain_enc.encrypted = false;
        bad_plain_enc.encryption_version = crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND;
        assert!(bad_plain_enc.validate(mmap_len).is_err());

        // Unencrypted image with non-zero header_mac must be rejected.
        let mut bad_plain_mac = base;
        bad_plain_mac.header_mac = [0x11u8; 32];
        assert!(bad_plain_mac.validate(mmap_len).is_err());

        // Encrypted v3 image without header_mac must be rejected.
        let mut bad_v3_no_mac = base;
        bad_v3_no_mac.encrypted = true;
        bad_v3_no_mac.encryption_version = crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3;
        bad_v3_no_mac.header_mac = [0u8; 32];
        assert!(bad_v3_no_mac.validate(mmap_len).is_err());

        // Encrypted image with unknown encryption_version (0, 4, or 200) must be rejected.
        for bad_ver in [0u8, 4u8, 200u8] {
            let mut bad_enc = base;
            bad_enc.encrypted = true;
            bad_enc.encryption_version = bad_ver;
            assert!(
                bad_enc.validate(mmap_len).is_err(),
                "encryption_version={bad_ver} must be rejected"
            );
        }

        // Encrypted image with legacy (1), context-bound XChaCha20 (2), or authenticated XAES-256-GCM (3) passes.
        for (good_ver, mac) in [
            (crate::encryption::ENCRYPTION_SCHEME_LEGACY, [0u8; 32]),
            (crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND, [0u8; 32]),
            (crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND, [0xAAu8; 32]),
            (crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3, [0xAAu8; 32]),
        ] {
            let mut good_enc = base;
            good_enc.encrypted = true;
            good_enc.encryption_version = good_ver;
            good_enc.header_mac = mac;
            assert!(
                good_enc.validate(mmap_len).is_ok(),
                "encryption_version={good_ver} must be accepted"
            );
        }
    }

    #[test]
    fn test_in_place_resize_range_and_v3_min_inodes_across_bitmap_boundaries() {
        for journaled in [false, true] {
            let sb1 = SuperBlock::new_v3(2560, journaled);
            assert_eq!(sb1.data_bitmap_blocks(), 1);
            let (min1, max1) = sb1.in_place_block_count_range();
            assert!(min1 <= 2560 && 2560 <= max1);
            for b in [min1, max1] {
                let mut resized = sb1;
                resized.block_count = b;
                assert_eq!(resized.data_bitmap_blocks(), 1);
                assert_eq!(resized.has_journal_layout(), journaled);
                assert!(resized.validate(b as usize * crate::BLOCK_SIZE).is_ok());
            }

            // Cross into M = 2 (e.g. 40,000 blocks) with expanded inode table (2048 blocks = 32,768 inodes)
            let sb2 = SuperBlock::new_v3_with_min_inodes(40_000, journaled, 2048).expect("v3 m=2");
            assert_eq!(sb2.data_bitmap_blocks(), 2);
            assert_eq!(sb2.usable_inode_count(), 32_768);
            assert_eq!(sb2.has_journal_layout(), journaled);
            let (min2, max2) = sb2.in_place_block_count_range();
            assert!(min2 <= 40_000 && 40_000 <= max2);
            for b in [min2, max2] {
                let mut resized = sb2;
                resized.block_count = b;
                assert_eq!(resized.data_bitmap_blocks(), 2);
                assert_eq!(resized.has_journal_layout(), journaled);
                assert!(resized.validate(b as usize * crate::BLOCK_SIZE).is_ok());
            }
        }
    }

    #[test]
    fn test_w1_validate_rejects_data_area_exceeding_data_bitmap_capacity() {
        // 1. Forged v3 superblock with 40,000 blocks but only a 1-block data bitmap
        //    (blocks 32,772..40,000 fall outside data_bitmap and previously bypassed validate()).
        let mut forged_v3 = SuperBlock::new_v3(2560, false);
        forged_v3.block_count = 40_000;
        forged_v3.inode_bitmap_block = 1;
        forged_v3.data_bitmap_block = 2;
        forged_v3.inode_table_block = 3;
        forged_v3.data_block_start = 4;
        forged_v3.inode_count = 16;
        assert!(
            forged_v3
                .validate(40_000 * crate::BLOCK_SIZE)
                .is_err(),
            "forged v3 superblock with uncovered data blocks must be rejected"
        );

        // 2. Forged v2 superblock exceeding 1-block data bitmap capacity (32,768 blocks)
        let mut forged_v2 = SuperBlock::new(2560);
        forged_v2.format_version = SuperBlock::FORMAT_VERSION_FIXED_INODE;
        forged_v2.block_count = 40_000;
        forged_v2.inode_table_block = 3;
        forged_v2.data_block_start = 4;
        forged_v2.inode_count = 16;
        assert!(
            forged_v2
                .validate(40_000 * crate::BLOCK_SIZE)
                .is_err(),
            "forged v2 superblock with > 32768 data blocks must be rejected"
        );

        // 3. Valid 40,000-block v3 superblock passes.
        let valid_v3 = SuperBlock::new_v3(40_000, false);
        assert!(valid_v3.validate(40_000 * crate::BLOCK_SIZE).is_ok());
    }

    #[test]
    fn test_block0_feature_flags_and_fencing_slot_mac_and_legacy() {
        let mut sb = SuperBlock::new(2560);
        sb.encrypted = true;
        sb.encryption_version = crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3;
        let key = crate::encryption::generate_random_key();
        sb.header_mac = crate::encryption::compute_superblock_mac(&key, &sb);

        let ff = FeatureFlagsHeader::new(1 << 2, 1 << 5, 0);
        assert_eq!(
            ff.classify_mount_compatibility(),
            FeatureCompatDecision::ForceReadOnly {
                unknown_ro_compat: 1 << 5
            }
        );
        let ff_incompat = FeatureFlagsHeader::new(1, 1, 1 << 1);
        assert_eq!(
            ff_incompat.classify_mount_compatibility(),
            FeatureCompatDecision::Incompatible {
                unknown_incompat: 1 << 1
            }
        );

        let raw_ff = ff.encode_into_slice(&sb, Some(&key));
        let (dec_ff, _) = FeatureFlagsHeader::decode_from_slice(&raw_ff, true)
            .unwrap()
            .unwrap();
        assert_eq!(dec_ff, ff);
        assert!(FeatureFlagsHeader::verify_mac(&raw_ff, &sb, &key));
        let mut tampered_ff = raw_ff;
        tampered_ff[50] ^= 0x01;
        assert!(!FeatureFlagsHeader::verify_mac(&tampered_ff, &sb, &key));

        let slot = MasterFencingSlot::new(7, 1_700_000_000_000, [1, 2, 3, 4, 5, 6, 7, 8]);
        let raw_slot = slot.encode_into_slice(&sb, Some(&key));
        let (dec_slot, _) = MasterFencingSlot::decode_from_slice(&raw_slot, true)
            .unwrap()
            .unwrap();
        assert_eq!(dec_slot, slot);
        assert!(MasterFencingSlot::verify_mac(&raw_slot, &sb, &key));

        let other_key = crate::encryption::generate_random_key();
        assert!(!MasterFencingSlot::verify_mac(&raw_slot, &sb, &other_key));
        assert!(MasterFencingSlot::decode_from_slice(&[0u8; 64], true).unwrap().is_none());
        assert!(FeatureFlagsHeader::decode_from_slice(&[0u8; 64], false).unwrap().is_none());
    }
}
