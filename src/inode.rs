//! Inode module for OIFS file system
//!
//! Inodes store metadata about files and directories, including size,
//! timestamps, and block pointers for data storage.

use serde::{Deserialize, Serialize};

/// Type of file system entry
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq)]
pub enum FileType {
    /// Regular file
    File,
    /// Directory (container for other files/directories)
    Directory,
}

/// Inode structure storing file/directory metadata
///
/// Each inode represents a file or directory in the file system.
/// The inode contains metadata and pointers to data blocks.
///
/// # Storage Layout
/// - Inodes are stored in a contiguous inode table
/// - Each inode occupies 256 bytes on disk
/// - Maximum file size: ~513GB (10 direct + 512 single + 512^2 double + 512^3 triple indirect blocks)
///
/// # Compression
/// Files ≥ 8KB may be compressed using zstd:
/// - `size`: Logical (uncompressed) size
/// - `compressed_size`: Physical size on disk (0 if not compressed)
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

    /// Extended inode flags (e.g. INODE_FLAG_SEEKABLE_64K)
    pub flags: u32,

    /// Optional 4 KiB extended-attribute metadata block pointer (`0` = no xattrs)
    pub xattr_block: u64,

    /// Persistent optimistic-concurrency generation, advanced on every
    /// content/metadata mutation of this inode (paired with `modified_at`
    /// updates). `0` on legacy records that predate the field. Backs the
    /// CAS APIs (`write_if_unchanged` / `set_xattr_if_unchanged`).
    pub generation: u64,
}

/// Standard chunk size for seekable compressed files (64KB).
pub const CHUNK_SIZE_64K: usize = 64 * 1024;

/// Inode flags bitmask: File uses seekable 64KB chunked compression.
pub const INODE_FLAG_SEEKABLE_64K: u32 = 0x0001;
/// Inode flags bitmask: Directory has been upgraded to indexed mode
/// (more than [`LARGE_DIR_BLOCK_THRESHOLD`] directory blocks). Sticky:
/// set once the directory crosses the threshold so cold lookups after a
/// reopen promote the in-memory index immediately instead of after
/// repeated transitional scans.
pub const INODE_FLAG_LARGE_DIR: u32 = 0x0002;
/// Directory block count above which a directory is considered "large"
/// for adaptive index promotion (small directories keep the compact
/// linear layout with zero extra complexity).
pub const LARGE_DIR_BLOCK_THRESHOLD: usize = 4;
/// Entry count above which a complete in-memory directory index counts
/// as a large directory for promotion purposes.
pub const LARGE_DIR_ENTRY_THRESHOLD: usize = 256;

/// Chunk entry representation inside an inode's block pointer tree.
///
/// When an inode has `INODE_FLAG_SEEKABLE_64K` set, each 64-bit slot in `blocks[0..12]`
/// (and indirect blocks) represents a 64KB logical chunk rather than a single 4KB block.
///
/// Layout (64 bits):
/// - `bits [0..32]`:  `start_block: u32` (physical start block on disk)
/// - `bits [32..40]`: `block_count: u8` (number of contiguous 4KB blocks allocated, 1..16)
/// - `bits [40..48]`: `flags: u8` (chunk state flags: Empty, Compressed, Raw)
/// - `bits [48..64]`: `compressed_len: u16` (exact compressed byte length <= 65535)
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct ChunkEntry(pub u64);

impl ChunkEntry {
    /// Chunk is empty / unallocated (sparse hole).
    pub const FLAG_EMPTY: u8 = 0;
    /// Chunk is compressed with Zstd.
    pub const FLAG_COMPRESSED: u8 = 1;
    /// Chunk is stored uncompressed (anti-inflation fallback).
    pub const FLAG_RAW: u8 = 2;

    /// Empty chunk entry.
    pub const EMPTY: Self = Self(0);

    /// Creates a new `ChunkEntry` encoding the provided fields.
    #[cfg_attr(
        kani,
        kani::ensures(|res: &Self| {
            res.start_block() == start_block
                && res.block_count() == block_count
                && res.flags() == flags
                && res.compressed_len() == compressed_len
                && res.is_empty() == (res.0 == 0 || flags == Self::FLAG_EMPTY)
        })
    )]
    #[inline]
    pub fn new(start_block: u32, block_count: u8, flags: u8, compressed_len: u16) -> Self {
        let val = (start_block as u64)
            | ((block_count as u64) << 32)
            | ((flags as u64) << 40)
            | ((compressed_len as u64) << 48);
        Self(val)
    }

    /// Physical start block on disk.
    #[inline]
    pub fn start_block(&self) -> u32 {
        self.0 as u32
    }

    /// Number of contiguous 4KB blocks allocated on disk (1..16).
    #[inline]
    pub fn block_count(&self) -> u8 {
        ((self.0 >> 32) & 0xFF) as u8
    }

    /// Chunk state flags (`FLAG_EMPTY`, `FLAG_COMPRESSED`, `FLAG_RAW`).
    #[inline]
    pub fn flags(&self) -> u8 {
        ((self.0 >> 40) & 0xFF) as u8
    }

    /// Exact compressed byte length stored on disk (<= 65535).
    #[inline]
    pub fn compressed_len(&self) -> u16 {
        ((self.0 >> 48) & 0xFFFF) as u16
    }

    /// Returns true if this chunk is unallocated or empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0 == 0 || self.flags() == Self::FLAG_EMPTY
    }

    /// Returns true if this chunk is compressed with Zstd.
    #[inline]
    pub fn is_compressed(&self) -> bool {
        self.flags() == Self::FLAG_COMPRESSED
    }

    /// Returns true if this chunk is stored uncompressed as raw blocks.
    #[inline]
    pub fn is_raw(&self) -> bool {
        self.flags() == Self::FLAG_RAW
    }
}

impl Inode {
    /// Creates a new empty inode with the specified type
    ///
    /// # Arguments
    /// * `mode` - Type of inode (File or Directory)
    ///
    /// # Returns
    /// A new inode with:
    /// - Zero size
    /// - No allocated blocks
    /// - Zero timestamps (to be set by DiskManager)
    /// - No filters applied
    /// - Zero triple indirect block pointer
    /// - Zero flags
    pub fn new(mode: FileType) -> Self {
        Self {
            mode,
            size: 0,
            compressed_size: 0,
            created_at: 0,
            modified_at: 0,
            blocks: [0; 12],
            // Encryption fields (default: not encrypted)
            encrypted: false,
            encryption_nonce: [0u8; 24],
            // Filter fields (default: no filters)
            filter_typesize: 0,
            filter_delta: false,
            filter_shuffle: false,
            filter_bitshuffle: false,
            // Triple indirect block
            triple_indirect: 0,
            // Extended flags
            flags: 0,
            // Extended attributes block
            xattr_block: 0,
            generation: 0,
        }
    }

    /// Advances the persistent optimistic-concurrency generation.
    ///
    /// Called alongside every `modified_at` update at mutation sites so
    /// the generation is visible identically in the on-disk record, the
    /// in-memory inode cache, and journal/batch overlays. Wraps
    /// (saturating at `u64::MAX` would freeze CAS; wrapping keeps the
    /// sequence moving and a wrap collision needs 2^64 writes).
    #[inline]
    pub fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// Returns `true` when this directory has been upgraded to indexed
    /// (large-directory) mode; see [`INODE_FLAG_LARGE_DIR`].
    #[inline]
    pub const fn is_large_dir(&self) -> bool {
        matches!(self.mode, FileType::Directory) && (self.flags & INODE_FLAG_LARGE_DIR) != 0
    }

    /// Returns `true` when this regular file stores an uncompressed, non-seekable
    /// whole-blob AEAD payload whose on-disk `size` includes the trailing 16-byte tag.
    #[inline]
    pub const fn has_whole_blob_aead_tag(&self) -> bool {
        matches!(self.mode, FileType::File)
            && self.encrypted
            && (self.flags & INODE_FLAG_SEEKABLE_64K) == 0
            && self.compressed_size == 0
    }

    /// Returns the logical plaintext byte length of this inode.
    ///
    /// Uncompressed, non-seekable encrypted files record `plaintext_len + 16`
    /// in `self.size`; this strips the 16-byte AEAD tag.
    #[inline]
    pub const fn logical_size(&self) -> u64 {
        if self.has_whole_blob_aead_tag() {
            self.size.saturating_sub(16)
        } else {
            self.size
        }
    }
}
/// Number of direct block pointers in an inode (`blocks[0..10]`).
pub const DIRECT_BLOCKS: usize = 10;
/// Number of 8-byte block pointers that fit in one legacy 4KB indirect block.
pub const PTRS_PER_BLOCK: usize = 512;
/// Number of 8-byte block pointers that fit in one checksummed 4KB indirect block
/// (`[0..4088)` pointers + `[4088..4096)` `OIND` + CRC32C trailer).
pub const PTRS_PER_BLOCK_CRC: usize = 511;
/// Byte offset of the 8-byte metadata trailer inside a checksummed indirect block.
pub const INDIRECT_TRAILER_OFFSET: usize = PTRS_PER_BLOCK_CRC * 8;
/// Byte length of the indirect block trailer (`magic[4] + crc32c[4]`).
pub const INDIRECT_TRAILER_LEN: usize = 8;
/// ASCII magic tag identifying a checksummed indirect pointer block (`"OIND"`).
pub const INDIRECT_BLOCK_MAGIC: [u8; 4] = *b"OIND";

const SINGLE_END: usize = DIRECT_BLOCKS + PTRS_PER_BLOCK;
const DOUBLE_END: usize = SINGLE_END + PTRS_PER_BLOCK * PTRS_PER_BLOCK;
/// Total number of logical blocks addressable by one inode (~513GB at 4KB blocks).
pub const MAX_LOGICAL_BLOCKS: usize = DOUBLE_END + PTRS_PER_BLOCK * PTRS_PER_BLOCK * PTRS_PER_BLOCK;

/// Seals an 8-byte `[magic: 4][crc32c: 4]` metadata trailer into the final 8 bytes of `block`.
///
/// The CRC32C covers `&block[..block.len() - 4]`, binding both the payload and `magic`.
#[inline]
pub fn seal_block_trailer(block: &mut [u8], magic: [u8; 4]) {
    let len = block.len();
    debug_assert!(len >= 8);
    if len < 8 {
        return;
    }
    let magic_off = len - 8;
    let crc_off = len - 4;
    block[magic_off..crc_off].copy_from_slice(&magic);
    let crc = crate::journal::crc32c(&block[..crc_off]);
    block[crc_off..len].copy_from_slice(&crc.to_le_bytes());
}

/// Verifies an 8-byte `[magic: 4][crc32c: 4]` metadata trailer in the final 8 bytes of `block`.
#[inline]
pub fn verify_block_trailer(block: &[u8], magic: [u8; 4]) -> bool {
    let len = block.len();
    if len < 8 {
        return false;
    }
    let magic_off = len - 8;
    let crc_off = len - 4;
    if block[magic_off..crc_off] != magic {
        return false;
    }
    let stored = u32::from_le_bytes(block[crc_off..len].try_into().unwrap());
    crate::journal::crc32c(&block[..crc_off]) == stored
}

/// Seals the `OIND` + CRC32C trailer at the end of a 4 KiB indirect pointer block.
#[inline]
pub fn seal_indirect_block(block: &mut [u8]) {
    seal_block_trailer(block, INDIRECT_BLOCK_MAGIC);
}

/// Verifies the `OIND` + CRC32C trailer at the end of a 4 KiB indirect pointer block.
#[inline]
pub fn verify_indirect_block(block: &[u8]) -> bool {
    verify_block_trailer(block, INDIRECT_BLOCK_MAGIC)
}

/// Location of a logical file block inside the inode's pointer tree.
///
/// Every index stored in a variant is the slot index *within* the block at that level,
/// so it is always `< ptrs_per_block` (or `< DIRECT_BLOCKS` for `Direct`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum BlockPath {
    /// `inode.blocks[i]`
    Direct(usize),
    /// `inode.blocks[10]` -> slot `i`
    Single(usize),
    /// `inode.blocks[11]` -> slot `a` -> slot `b`
    Double(usize, usize),
    /// `inode.triple_indirect` -> slot `a` -> slot `b` -> slot `c`
    Triple(usize, usize, usize),
}

impl BlockPath {
    /// Returns the total addressable logical blocks for a given indirect fanout (`512` or `511`).
    #[inline]
    pub const fn max_logical_blocks(ptrs_per_block: usize) -> usize {
        if ptrs_per_block == 0 {
            return DIRECT_BLOCKS;
        }
        let s = DIRECT_BLOCKS.saturating_add(ptrs_per_block);
        let d = s.saturating_add(ptrs_per_block.saturating_mul(ptrs_per_block));
        d.saturating_add(
            ptrs_per_block
                .saturating_mul(ptrs_per_block)
                .saturating_mul(ptrs_per_block),
        )
    }

    /// Decomposes a logical block index using an explicit `ptrs_per_block` fanout (`512` or `511`).
    #[cfg_attr(kani, kani::requires(ptrs_per_block <= PTRS_PER_BLOCK))]
    #[cfg_attr(
        kani,
        kani::ensures(|res: &Option<Self>| match *res {
            Some(path) => {
                idx < Self::max_logical_blocks(ptrs_per_block)
                    && path.slots_in_bounds_with_ptrs(ptrs_per_block)
            }
            None => idx >= Self::max_logical_blocks(ptrs_per_block),
        })
    )]
    #[inline]
    pub fn from_logical_with_ptrs(idx: usize, ptrs_per_block: usize) -> Option<Self> {
        if idx < DIRECT_BLOCKS {
            return Some(BlockPath::Direct(idx));
        }
        if ptrs_per_block == 0 {
            return None;
        }
        let single_end = DIRECT_BLOCKS + ptrs_per_block;
        if idx < single_end {
            return Some(BlockPath::Single(idx - DIRECT_BLOCKS));
        }
        let double_sub = ptrs_per_block.checked_mul(ptrs_per_block)?;
        let double_end = single_end.checked_add(double_sub)?;
        if idx < double_end {
            let rel = idx - single_end;
            return Some(BlockPath::Double(
                rel / ptrs_per_block,
                rel % ptrs_per_block,
            ));
        }
        let triple_sub = double_sub.checked_mul(ptrs_per_block)?;
        let max_blocks = double_end.checked_add(triple_sub)?;
        if idx < max_blocks {
            let rel = idx - double_end;
            let rem = rel % double_sub;
            Some(BlockPath::Triple(
                rel / double_sub,
                rem / ptrs_per_block,
                rem % ptrs_per_block,
            ))
        } else {
            None
        }
    }

    /// Inverse of [`BlockPath::from_logical_with_ptrs`].
    #[cfg_attr(kani, kani::requires(ptrs_per_block <= PTRS_PER_BLOCK))]
    #[cfg_attr(
        kani,
        kani::ensures(|res: &Option<usize>| match *res {
            Some(idx) => {
                self.slots_in_bounds_with_ptrs(ptrs_per_block)
                    && idx < Self::max_logical_blocks(ptrs_per_block)
            }
            None => !self.slots_in_bounds_with_ptrs(ptrs_per_block),
        })
    )]
    #[inline]
    pub fn to_logical_with_ptrs(self, ptrs_per_block: usize) -> Option<usize> {
        match self {
            BlockPath::Direct(i) => (i < DIRECT_BLOCKS).then_some(i),
            BlockPath::Single(i) => (i < ptrs_per_block).then(|| DIRECT_BLOCKS + i),
            BlockPath::Double(a, b) => {
                if a >= ptrs_per_block || b >= ptrs_per_block {
                    return None;
                }
                let single_end = DIRECT_BLOCKS + ptrs_per_block;
                single_end
                    .checked_add(a.checked_mul(ptrs_per_block)?.checked_add(b)?)
            }
            BlockPath::Triple(a, b, c) => {
                if a >= ptrs_per_block || b >= ptrs_per_block || c >= ptrs_per_block {
                    return None;
                }
                let double_sub = ptrs_per_block.checked_mul(ptrs_per_block)?;
                let double_end = DIRECT_BLOCKS
                    .checked_add(ptrs_per_block)?
                    .checked_add(double_sub)?;
                double_end.checked_add(
                    a.checked_mul(double_sub)?
                        .checked_add(b.checked_mul(ptrs_per_block)?)?
                        .checked_add(c)?,
                )
            }
        }
    }

    /// Decomposes a logical block index. Returns `None` past the addressable limit.
    #[inline]
    pub fn from_logical(idx: usize) -> Option<Self> {
        Self::from_logical_with_ptrs(idx, PTRS_PER_BLOCK)
    }

    /// Inverse of [`BlockPath::from_logical`].
    #[inline]
    pub fn to_logical(self) -> usize {
        self.to_logical_with_ptrs(PTRS_PER_BLOCK)
            .unwrap_or(MAX_LOGICAL_BLOCKS)
    }

    /// True if every slot index is within the bounds of the block it indexes.
    #[inline]
    pub fn slots_in_bounds_with_ptrs(self, ptrs_per_block: usize) -> bool {
        match self {
            BlockPath::Direct(i) => i < DIRECT_BLOCKS,
            BlockPath::Single(i) => i < ptrs_per_block,
            BlockPath::Double(a, b) => a < ptrs_per_block && b < ptrs_per_block,
            BlockPath::Triple(a, b, c) => {
                a < ptrs_per_block && b < ptrs_per_block && c < ptrs_per_block
            }
        }
    }

    /// True if every slot index is within the bounds of the block it indexes.
    #[inline]
    pub fn slots_in_bounds(self) -> bool {
        self.slots_in_bounds_with_ptrs(PTRS_PER_BLOCK)
    }
}

/// Shared property checked by both the Kani harness (symbolic `idx`) and unit tests.
#[cfg(any(test, kani))]
fn check_block_path_roundtrip(idx: usize) {
    match BlockPath::from_logical(idx) {
        Some(path) => {
            assert!(idx < MAX_LOGICAL_BLOCKS);
            assert!(path.slots_in_bounds(), "slot index out of bounds");
            assert_eq!(path.to_logical(), idx, "decomposition must be invertible");
        }
        None => {
            assert!(idx >= MAX_LOGICAL_BLOCKS);
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Prove that, for EVERY possible logical block index, the pointer-tree decomposition
    /// never produces an out-of-bounds slot and is exactly invertible (no two logical
    /// blocks map to the same physical pointer slot, and none is skipped).
    #[kani::proof]
    fn proof_block_path_roundtrip_all_indices() {
        let idx: usize = kani::any();
        check_block_path_roundtrip(idx);
    }

    /// Prove that the 511-slot `METADATA_CRC` indirect layout is an exact bijection across
    /// all addressable logical blocks with every slot strictly `< 511`, and that the
    /// `OIND` + CRC32C trailer rejects all-zero blocks and every single-bit flip.
    #[kani::proof]
    #[kani::unwind(29)]
    fn proof_block_path_511_and_indirect_trailer() {
        let idx: usize = kani::any();
        let max_crc = BlockPath::max_logical_blocks(PTRS_PER_BLOCK_CRC);
        match BlockPath::from_logical_with_ptrs(idx, PTRS_PER_BLOCK_CRC) {
            Some(path) => {
                assert!(idx < max_crc);
                assert!(path.slots_in_bounds_with_ptrs(PTRS_PER_BLOCK_CRC));
                assert_eq!(path.to_logical_with_ptrs(PTRS_PER_BLOCK_CRC), Some(idx));
            }
            None => {
                assert!(idx >= max_crc);
            }
        }

        // Exact boundary checks at 511-slot SIB -> DIB and DIB -> TIB transitions
        assert_eq!(
            BlockPath::from_logical_with_ptrs(520, PTRS_PER_BLOCK_CRC),
            Some(BlockPath::Single(510))
        );
        assert_eq!(
            BlockPath::from_logical_with_ptrs(521, PTRS_PER_BLOCK_CRC),
            Some(BlockPath::Double(0, 0))
        );
        assert_eq!(
            BlockPath::from_logical_with_ptrs(261_641, PTRS_PER_BLOCK_CRC),
            Some(BlockPath::Double(510, 510))
        );
        assert_eq!(
            BlockPath::from_logical_with_ptrs(261_642, PTRS_PER_BLOCK_CRC),
            Some(BlockPath::Triple(0, 0, 0))
        );

        // Uninitialized zero block must always fail indirect trailer verification.
        let zeros = [0u8; 32];
        assert!(!verify_indirect_block(&zeros));

        // Concrete-base indirect block + symbolic 1-bit flip across all 32 bytes.
        let mut blk = [0u8; 32];
        blk[0..8].copy_from_slice(&123u64.to_le_bytes());
        blk[8..16].copy_from_slice(&456u64.to_le_bytes());
        seal_indirect_block(&mut blk);
        assert!(verify_indirect_block(&blk));
        assert!(!verify_block_trailer(&blk, *b"ODIR"));

        let flip_byte: usize = kani::any();
        let flip_bit: u8 = kani::any();
        kani::assume(flip_byte < 32 && flip_bit < 8);
        let mut bad = blk;
        bad[flip_byte] ^= 1u8 << flip_bit;
        assert!(!verify_indirect_block(&bad));
    }

    /// Prove that tier boundaries are exactly where the on-disk format expects them.
    #[kani::proof]
    fn proof_block_path_tier_boundaries() {
        assert_eq!(BlockPath::from_logical(9), Some(BlockPath::Direct(9)));
        assert_eq!(BlockPath::from_logical(10), Some(BlockPath::Single(0)));
        assert_eq!(BlockPath::from_logical(521), Some(BlockPath::Single(511)));
        assert_eq!(BlockPath::from_logical(522), Some(BlockPath::Double(0, 0)));
        assert_eq!(
            BlockPath::from_logical(262_665),
            Some(BlockPath::Double(511, 511))
        );
        assert_eq!(
            BlockPath::from_logical(262_666),
            Some(BlockPath::Triple(0, 0, 0))
        );
        assert_eq!(
            BlockPath::from_logical(MAX_LOGICAL_BLOCKS - 1),
            Some(BlockPath::Triple(511, 511, 511))
        );
        assert_eq!(BlockPath::from_logical(MAX_LOGICAL_BLOCKS), None);
    }

    /// Prove the tier boundaries for *every* logical block index.
    ///
    /// The concrete-constant proof above pins the boundaries; this one shows
    /// that the classification holds for any index in range, so a boundary
    /// cannot drift unnoticed.
    #[kani::proof]
    fn proof_block_path_tier_boundaries_symbolic() {
        let idx: usize = kani::any();
        kani::assume(idx < MAX_LOGICAL_BLOCKS);

        let path = BlockPath::from_logical(idx).expect("in-range index must resolve");

        match path {
            BlockPath::Direct(i) => {
                assert!(i < 10, "the direct tier holds at most 10 blocks");
                assert_eq!(idx, i, "the direct tier maps the index one to one");
            }
            BlockPath::Single(i) => {
                assert!(i < 512, "the single indirect tier holds at most 512 blocks");
                assert_eq!(
                    idx,
                    10 + i,
                    "the single tier starts after the direct blocks"
                );
            }
            BlockPath::Double(a, b) => {
                assert!(a < 512 && b < 512, "the double tier holds 512x512 blocks");
                assert_eq!(
                    idx,
                    10 + 512 + a * 512 + b,
                    "the double tier starts after the single tier"
                );
            }
            BlockPath::Triple(a, b, c) => {
                assert!(
                    a < 512 && b < 512 && c < 512,
                    "the triple tier holds 512x512x512 blocks"
                );
                assert_eq!(
                    idx,
                    10 + 512 + 512 * 512 + (a * 512 + b) * 512 + c,
                    "the triple tier starts after the double tier"
                );
            }
        }

        kani::cover!(matches!(path, BlockPath::Direct(..)), "direct tier reached");
        kani::cover!(matches!(path, BlockPath::Single(..)), "single tier reached");
        kani::cover!(matches!(path, BlockPath::Double(..)), "double tier reached");
        kani::cover!(matches!(path, BlockPath::Triple(..)), "triple tier reached");
    }

    /// Prove that Inode::new produces a zero-initialized inode with correct mode.
    #[kani::proof]
    fn proof_inode_new_file() {
        let inode = Inode::new(FileType::File);
        assert!(matches!(inode.mode, FileType::File));
        assert_eq!(inode.size, 0);
        assert_eq!(inode.compressed_size, 0);
        assert_eq!(inode.blocks, [0u64; 12]);
        assert!(!inode.encrypted);
        assert_eq!(inode.encryption_nonce, [0u8; 24]);
        // Filter fields must default to disabled
        assert_eq!(inode.filter_typesize, 0);
        assert!(!inode.filter_delta);
        assert!(!inode.filter_shuffle);
        assert!(!inode.filter_bitshuffle);
        assert_eq!(inode.triple_indirect, 0);
        assert_eq!(inode.flags, 0);
    }

    /// Prove that Inode::new(Directory) produces a valid directory inode.
    #[kani::proof]
    fn proof_inode_new_directory() {
        let inode = Inode::new(FileType::Directory);
        assert!(matches!(inode.mode, FileType::Directory));
        assert_eq!(inode.size, 0);
        assert_eq!(inode.compressed_size, 0);
        assert_eq!(inode.blocks, [0u64; 12]);
        assert!(!inode.encrypted);
        assert_eq!(inode.triple_indirect, 0);
        assert_eq!(inode.flags, 0);
    }

    /// Prove that no block pointer in a new inode is ever non-zero.
    #[kani::proof]
    fn proof_inode_no_dangling_blocks() {
        let mode_flag: bool = kani::any();
        let mode = if mode_flag {
            FileType::File
        } else {
            FileType::Directory
        };
        let inode = Inode::new(mode);

        for i in 0..12 {
            assert_eq!(
                inode.blocks[i], 0,
                "All block pointers must be zero in a new inode"
            );
        }
        assert_eq!(
            inode.triple_indirect, 0,
            "Triple indirect block pointer must be zero in a new inode"
        );
        assert_eq!(inode.flags, 0);
    }

    /// Prove that ChunkEntry correctly roundtrips any arbitrary combination of
    /// start_block (u32), block_count (u8), flags (u8), and compressed_len (u16).
    #[kani::proof]
    fn proof_chunk_entry_roundtrip_all() {
        let start_block: u32 = kani::any();
        let block_count: u8 = kani::any();
        let flags: u8 = kani::any();
        let compressed_len: u16 = kani::any();

        let entry = ChunkEntry::new(start_block, block_count, flags, compressed_len);
        assert_eq!(entry.start_block(), start_block);
        assert_eq!(entry.block_count(), block_count);
        assert_eq!(entry.flags(), flags);
        assert_eq!(entry.compressed_len(), compressed_len);
    }

    /// Prove that the chunk state predicates are mutually exclusive, that
    /// `is_empty` agrees with the all-zero / `FLAG_EMPTY` definition, and that
    /// an all-zero word decodes to an empty chunk.
    #[kani::proof]
    fn proof_chunk_entry_state_predicates() {
        let raw: u64 = kani::any();
        let e = ChunkEntry(raw);

        let n = u8::from(e.is_empty()) + u8::from(e.is_compressed()) + u8::from(e.is_raw());
        assert!(n <= 1, "at most one state predicate holds");
        assert_eq!(
            e.is_empty(),
            raw == 0 || e.flags() == ChunkEntry::FLAG_EMPTY
        );
        if e.flags() > ChunkEntry::FLAG_RAW {
            assert_eq!(n, 0, "unknown flag values match no state");
        }
        assert!(ChunkEntry(0).is_empty());
        assert!(ChunkEntry::EMPTY.is_empty());
    }

    /// Prove the fields are bit-isolated: changing one field leaves the
    /// other three untouched.
    #[kani::proof]
    fn proof_chunk_entry_field_isolation() {
        let (sb, bc, fl, cl): (u32, u8, u8, u16) =
            (kani::any(), kani::any(), kani::any(), kani::any());
        let new_fl: u8 = kani::any();
        let a = ChunkEntry::new(sb, bc, fl, cl);
        let b = ChunkEntry::new(sb, bc, new_fl, cl);
        assert_eq!(a.start_block(), b.start_block());
        assert_eq!(a.block_count(), b.block_count());
        assert_eq!(a.compressed_len(), b.compressed_len());
        assert_eq!(a == b, fl == new_fl);
    }

    #[kani::proof_for_contract(ChunkEntry::new)]
    fn contract_chunk_entry_new() {
        let start_block: u32 = kani::any();
        let block_count: u8 = kani::any();
        let flags: u8 = kani::any();
        let compressed_len: u16 = kani::any();
        let entry = ChunkEntry::new(start_block, block_count, flags, compressed_len);
        kani::cover!(!entry.is_empty(), "non-empty ChunkEntry reachable");
        kani::cover!(entry.is_empty(), "empty ChunkEntry reachable");
    }

    #[kani::proof_for_contract(BlockPath::from_logical_with_ptrs)]
    fn contract_block_path_from_logical_with_ptrs() {
        let idx: usize = kani::any();
        let ptrs_per_block: usize = if kani::any() {
            PTRS_PER_BLOCK
        } else {
            PTRS_PER_BLOCK_CRC
        };
        let res = BlockPath::from_logical_with_ptrs(idx, ptrs_per_block);
        kani::cover!(res.is_some(), "Some(BlockPath) branch reachable");
        kani::cover!(res.is_none(), "None out-of-range branch reachable");
    }

    #[kani::proof_for_contract(BlockPath::to_logical_with_ptrs)]
    fn contract_block_path_to_logical_with_ptrs() {
        let tag: u8 = kani::any();
        let path = match tag % 4 {
            0 => BlockPath::Direct(kani::any()),
            1 => BlockPath::Single(kani::any()),
            2 => BlockPath::Double(kani::any(), kani::any()),
            _ => BlockPath::Triple(kani::any(), kani::any(), kani::any()),
        };
        let ptrs_per_block: usize = if kani::any() {
            PTRS_PER_BLOCK
        } else {
            PTRS_PER_BLOCK_CRC
        };
        let res = path.to_logical_with_ptrs(ptrs_per_block);
        kani::cover!(res.is_some(), "valid path branch reachable");
        kani::cover!(res.is_none(), "out-of-bounds slot branch reachable");
    }

    #[kani::proof]
    #[kani::stub_verified(BlockPath::from_logical_with_ptrs)]
    #[kani::stub_verified(BlockPath::to_logical_with_ptrs)]
    fn proof_compositional_block_path_caller_bounds() {
        let idx: usize = kani::any();
        let ptrs = if kani::any() {
            PTRS_PER_BLOCK
        } else {
            PTRS_PER_BLOCK_CRC
        };
        if let Some(path) = BlockPath::from_logical_with_ptrs(idx, ptrs) {
            assert!(path.slots_in_bounds_with_ptrs(ptrs));
            assert!(idx < BlockPath::max_logical_blocks(ptrs));
            let mapped = path
                .to_logical_with_ptrs(ptrs)
                .expect("in-bounds path must map back under verified contract");
            assert!(mapped < BlockPath::max_logical_blocks(ptrs));
            kani::cover!(matches!(path, BlockPath::Triple(..)), "triple path resolved via contract stub");
        } else {
            assert!(idx >= BlockPath::max_logical_blocks(ptrs));
            kani::cover!(true, "out-of-range index rejected via contract stub");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chunk_entry_roundtrip() {
        let entry = ChunkEntry::new(1048575, 16, ChunkEntry::FLAG_COMPRESSED, 45056);
        assert_eq!(entry.start_block(), 1048575);
        assert_eq!(entry.block_count(), 16);
        assert_eq!(entry.flags(), ChunkEntry::FLAG_COMPRESSED);
        assert_eq!(entry.compressed_len(), 45056);
        assert!(!entry.is_empty());
        assert!(entry.is_compressed());
        assert!(!entry.is_raw());

        let raw_entry = ChunkEntry::new(200, 8, ChunkEntry::FLAG_RAW, 32768);
        assert_eq!(raw_entry.start_block(), 200);
        assert_eq!(raw_entry.block_count(), 8);
        assert!(raw_entry.is_raw());
        assert!(!raw_entry.is_compressed());

        let empty = ChunkEntry::EMPTY;
        assert!(empty.is_empty());
        assert_eq!(empty.start_block(), 0);
        assert_eq!(empty.block_count(), 0);
        assert_eq!(empty.compressed_len(), 0);
    }

    #[test]
    fn test_inode_creation() {
        let file_inode = Inode::new(FileType::File);
        assert_eq!(file_inode.mode, FileType::File);
        assert_eq!(file_inode.size, 0);
        assert_eq!(file_inode.compressed_size, 0);
        assert_eq!(file_inode.blocks, [0; 12]);
        assert_eq!(file_inode.triple_indirect, 0);
        assert!(!file_inode.encrypted);
        assert_eq!(file_inode.flags, 0);

        let dir_inode = Inode::new(FileType::Directory);
        assert_eq!(dir_inode.mode, FileType::Directory);
        assert_eq!(dir_inode.triple_indirect, 0);
        assert_eq!(dir_inode.flags, 0);
    }

    #[test]
    fn test_inode_serialization_size_limit() {
        let mut inode = Inode::new(FileType::File);
        inode.size = 1048576;
        inode.compressed_size = 524288;
        inode.created_at = 1600000000;
        inode.modified_at = 1600000100;
        inode.blocks[0] = 100;
        inode.blocks[10] = 200; // single indirect
        inode.blocks[11] = 300; // double indirect
        inode.triple_indirect = 400; // triple indirect
        inode.encrypted = true;
        inode.encryption_nonce = [9u8; 24];
        inode.flags = INODE_FLAG_SEEKABLE_64K;

        let bytes = bincode::serialize(&inode).expect("serialize inode");
        // An inode table entry slot is 256 bytes; serialized inode must fit
        assert!(bytes.len() <= 256);

        let deserialized: Inode = bincode::deserialize(&bytes).expect("deserialize inode");
        assert_eq!(deserialized.mode, FileType::File);
        assert_eq!(deserialized.size, 1048576);
        assert_eq!(deserialized.blocks[10], 200);
        assert_eq!(deserialized.blocks[11], 300);
        assert_eq!(deserialized.triple_indirect, 400);
        assert_eq!(deserialized.encryption_nonce, [9u8; 24]);
        assert_eq!(deserialized.flags, INODE_FLAG_SEEKABLE_64K);
    }

    #[test]
    fn test_block_path_roundtrip_boundaries_and_sweep() {
        let boundaries = [0, DIRECT_BLOCKS, SINGLE_END, DOUBLE_END, MAX_LOGICAL_BLOCKS];
        for &b in &boundaries {
            for idx in b.saturating_sub(2)..=b + 2 {
                check_block_path_roundtrip(idx);
            }
        }
        // Dense sweep through direct/single/double tiers and the start of triple.
        for idx in 0..DOUBLE_END + 3 * PTRS_PER_BLOCK * PTRS_PER_BLOCK {
            check_block_path_roundtrip(idx);
        }
        check_block_path_roundtrip(usize::MAX);
    }
}
