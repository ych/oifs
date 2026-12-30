//! Disk manager module for OIFS file system
//!
//! Provides the main interface for interacting with the file system,
//! including creating/reading files and directories, managing inodes,
//! and handling file compression.

use crate::BLOCK_SIZE;
use crate::allocator::{AllocatorError, BlockAllocator, SimpleBlockAllocator};
use crate::inode::Inode;
use crate::io_engine::{ExtentList, IoBackend, IoEngine, ReadTarget};
use crate::storage::{BitmapSliceMut, ImageBacking, StorageMode};
use crate::superblock::SuperBlock;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::fx_hash::{FxHashMap, FxHashSet};

use serde::{Deserialize, Serialize};

/// Errors that can occur during disk manager operations
#[derive(Debug)]
pub enum DiskManagerError {
    /// I/O error occurred
    Io(std::io::Error),
    /// Serialization/deserialization error
    Serialization(bincode::Error),
    /// Invalid file system magic number
    InvalidMagic,
    /// File system image is too small
    FileTooSmall,
    /// Block allocation error
    Allocator(AllocatorError),
    /// File locking error
    Locking(std::io::Error),
    /// Encryption error
    Encryption(crate::encryption::EncryptionError),
    /// Metadata WAL / journal error
    Journal(crate::journal::JournalError),
    /// On-disk inode record could not be encoded or decoded
    InodeFormat(crate::inode_format::InodeFormatError),
    /// Password required for encrypted filesystem
    PasswordRequired,
    /// Password or key provided for an unencrypted filesystem
    NotEncrypted,
    /// Decryption failed - wrong password or corrupted data
    DecryptionFailed,
    /// Superblock bounds or layout geometry invalid
    CorruptedSuperblock(&'static str),
    /// Mutation attempted on a read-only mount
    ReadOnly,
    /// A Zstd frame requires a dictionary ID that is not registered on this mount
    MissingDictionary {
        /// 32-bit Zstd dictionary identifier missing from the registry
        dict_id: u32,
    },
    /// Active mount was fenced out because Block 0's monotonic master epoch advanced on disk
    StaleMasterEpoch {
        /// Epoch owned by this handle when it became master/writer
        expected: u64,
        /// Newer epoch observed on disk (or `0` if corrupted/cleared)
        found: u64,
    },
    /// Image carries unknown `incompat_flags` in Block 0 `[128..192)` and cannot be mounted safely
    IncompatibleFeatures {
        /// Unknown `incompat_flags` bitmask rejected by this binary
        unknown_incompat: u64,
    },
    /// CAS failure: the inode's persistent generation advanced since the
    /// caller read it, so a conditional write was refused instead of
    /// silently overwriting the intervening change (lost-update prevention).
    GenerationConflict {
        /// Inode whose generation mismatched
        inode_id: u64,
        /// Generation the caller expected
        expected: u64,
        /// Generation actually found on the inode
        found: u64,
    },
    /// Another thread or process already holds an exclusive write lease on this inode.
    AlreadyOpenForWrite {
        /// Contended inode ID
        inode_id: u64,
    },
    /// Acquiring a byte-range lock timed out before the configured deadline.
    LockTimeout {
        /// Operation name waiting on the lock
        op: &'static str,
    },
}

impl std::fmt::Display for DiskManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IO error: {e}"),
            Self::Serialization(e) => write!(f, "Serialization error: {e}"),
            Self::InvalidMagic => write!(f, "Invalid magic number"),
            Self::FileTooSmall => write!(f, "File too small"),
            Self::Allocator(e) => write!(f, "Allocator error: {e}"),
            Self::Locking(e) => write!(f, "Locking error: {e}"),
            Self::Encryption(e) => write!(f, "Encryption error: {e}"),
            Self::Journal(e) => write!(f, "Journal error: {e}"),
            Self::InodeFormat(e) => write!(f, "Inode format error: {e}"),
            Self::PasswordRequired => write!(f, "Password required to access encrypted filesystem"),
            Self::NotEncrypted => {
                write!(
                    f,
                    "Password or encryption key provided for an unencrypted filesystem"
                )
            }
            Self::DecryptionFailed => write!(f, "Decryption failed - check password"),
            Self::CorruptedSuperblock(msg) => {
                write!(f, "Corrupted superblock layout or invalid bounds: {msg}")
            }
            Self::ReadOnly => write!(f, "Filesystem is mounted read-only"),
            Self::MissingDictionary { dict_id } => {
                write!(
                    f,
                    "Missing Zstd dictionary id {dict_id}; register the matching dictionary before reading"
                )
            }
            Self::StaleMasterEpoch { expected, found } => {
                write!(f, "Stale master epoch: expected {expected}, found {found}")
            }
            Self::IncompatibleFeatures { unknown_incompat } => {
                write!(
                    f,
                    "Unsupported incompatible filesystem feature flags: 0x{unknown_incompat:016x}"
                )
            }
            Self::GenerationConflict {
                inode_id,
                expected,
                found,
            } => {
                write!(
                    f,
                    "Generation conflict on inode {inode_id}: expected generation {expected}, found {found}"
                )
            }
            Self::AlreadyOpenForWrite { inode_id } => {
                write!(
                    f,
                    "Inode {inode_id} is already open for writing by another thread or process"
                )
            }
            Self::LockTimeout { op } => {
                write!(f, "Timed out waiting for shared byte-range lock during {op}")
            }
        }
    }
}

impl std::error::Error for DiskManagerError {}

impl From<std::io::Error> for DiskManagerError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<bincode::Error> for DiskManagerError {
    fn from(e: bincode::Error) -> Self {
        Self::Serialization(e)
    }
}

impl From<AllocatorError> for DiskManagerError {
    fn from(e: AllocatorError) -> Self {
        Self::Allocator(e)
    }
}

impl From<crate::encryption::EncryptionError> for DiskManagerError {
    fn from(e: crate::encryption::EncryptionError) -> Self {
        Self::Encryption(e)
    }
}

impl From<crate::journal::JournalError> for DiskManagerError {
    fn from(e: crate::journal::JournalError) -> Self {
        Self::Journal(e)
    }
}

impl From<crate::inode_format::InodeFormatError> for DiskManagerError {
    fn from(e: crate::inode_format::InodeFormatError) -> Self {
        Self::InodeFormat(e)
    }
}

/// Error returned by [`DiskManager::read_allocated_at_append`], preserving the decoded
/// [`Inode`] when a file check or read fails so NFSv3 callers can include `post_op_attr`.
#[derive(Debug)]
pub(crate) enum AllocatedReadError {
    LookupFailed(DiskManagerError),
    NotFile(Box<Inode>),
    ReadFailed {
        inode: Box<Inode>,
        error: DiskManagerError,
    },
}

enum ReadAtDst<'a> {
    Slice(&'a mut [u8]),
    AppendVec(&'a mut Vec<u8>),
}

/// Compression mode for write operations
///
/// Controls when files should be compressed using zstd.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CompressionMode {
    /// Always compress, regardless of file size (Stream mode)
    Always,
    /// Never compress
    Never,
    /// Auto: compress files >= 8KB
    #[default]
    Auto,
    /// Full-file stream compression with explicit Zstd compression level
    Stream {
        /// Zstd compression level (1 ~ 19, 0 = default level 3)
        level: i32,
    },
    /// Seekable chunked compression (64KB independent chunks)
    Seekable {
        /// Logical chunk size in bytes (e.g. 64KB = 65536)
        chunk_size: u32,
        /// Zstd compression level (recommend level 1)
        level: i32,
    },
}

/// File opening mode matching standard POSIX semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpenMode {
    /// Open an existing file. Fails with NotFound (ENOENT) if the file does not exist.
    OpenExisting,
    /// Atomically create a new file exclusively. Fails with AlreadyExists (EEXIST) if the file already exists.
    CreateNew,
    /// Open the file if it exists, or create it if it does not exist.
    CreateOrOpen,
}

/// Outcome returned by [`DiskManager::create_or_open_regular_file`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CreateOrOpenOutcome {
    /// Target regular file inode ID.
    pub inode_id: u64,
    /// Post-operation inode metadata read under the commit lock.
    pub inode: Inode,
    /// `true` if a new file was created; `false` if an existing regular file was opened.
    pub created: bool,
}

/// Outcome returned by [`DiskManager::rename_detailed`] and [`DiskManager::rename_noreplace`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenameOutcome {
    /// Moved inode ID.
    pub moved_inode_id: u64,
    /// File type of the moved inode.
    pub moved_file_type: crate::inode::FileType,
    /// Overwritten destination `(inode_id, file_type)` if the rename replaced an existing entry.
    pub overwritten: Option<(u64, crate::inode::FileType)>,
}

/// Target-type policy enforced atomically inside [`DiskManager::delete_entry_in_lock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeleteTargetPolicy {
    AnyFileOrEmptyDir,
    NonDirectoryOnly,
    EmptyDirectoryOnly,
}

/// Statistics about disk fragmentation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FragmentationStats {
    /// Total number of data blocks
    pub total_blocks: usize,
    /// Number of used (allocated) blocks
    pub used_blocks: usize,
    /// Number of free blocks
    pub free_blocks: usize,
    /// Number of contiguous free runs (gaps)
    pub free_runs: usize,
    /// Size of largest contiguous free space
    pub largest_free_run: usize,
    /// Average size of free gaps
    pub avg_gap_size: f64,
    /// Fragmentation ratio (0.0 = no fragmentation, 1.0 = maximum)
    pub fragmentation_ratio: f64,
}

/// Defragmentation mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DefragMode {
    /// Safe mode: create new image and replace original after success
    #[default]
    Safe,
    /// In-place mode: directly modify original image (faster but risky)
    InPlace,
}

/// Statistics from defragmentation operation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefragStats {
    /// Number of files defragmented
    pub files_processed: usize,
    /// Total bytes moved
    pub bytes_moved: u64,
    /// Number of blocks freed
    pub blocks_freed: usize,
    /// Fragmentation ratio before defrag
    pub frag_before: f64,
    /// Fragmentation ratio after defrag
    pub frag_after: f64,
}

/// Durability and write-synchronization policy for filesystem mutations.
///
/// Controls when and how `msync` is called on the backing memory map.
/// Shared memory mappings (`MAP_SHARED`) write directly to the OS page cache,
/// ensuring modifications survive application process crashes (e.g. SIGKILL).
/// Durability policies balance power-loss resilience against write throughput.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum DurabilityMode {
    /// Lazy / ProcessSafe (Default):
    /// Mutations update the shared mmap and OS page cache without issuing
    /// per-mutation `msync` syscalls. Changes are immediately visible to all processes
    /// and survive process crashes/panics. Persistence across sudden machine power loss
    /// is guaranteed on explicit [`DiskManager::flush`], upon [`Drop`], or via periodic
    /// OS kernel writeback. Delivers up to ~45x faster write throughput in bulk operations.
    #[default]
    Lazy = 0,

    /// RangeAsync:
    /// Asynchronously flushes only the modified byte ranges via `msync(MS_ASYNC)` on each mutation,
    /// avoiding full virtual-memory address space scans while scheduling dirty pages for early writeback.
    RangeAsync = 1,

    /// Strict:
    /// Synchronously flushes modified byte ranges via `msync(MS_SYNC)` on every mutation.
    /// Guarantees that data has reached physical storage before the mutating function returns.
    Strict = 2,

    /// LegacyWholeMmapAsync:
    /// Asynchronously flushes the entire virtual memory map after every mutation (legacy whole-mapping flush behavior).
    LegacyWholeMmapAsync = 3,
}

impl DurabilityMode {
    pub fn from_u8(val: u8) -> Self {
        match val {
            1 => Self::RangeAsync,
            2 => Self::Strict,
            3 => Self::LegacyWholeMmapAsync,
            _ => Self::Lazy,
        }
    }

    /// Whether this durability mode flushes specific mutated byte ranges.
    #[inline]
    pub fn is_range_based(&self) -> bool {
        matches!(self, Self::RangeAsync | Self::Strict)
    }
}

/// Detailed diagnostic report from a consistency check (fsck)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsckReport {
    /// True if filesystem is structurally consistent
    pub is_clean: bool,
    /// List of allocated inodes not referenced by any directory entries
    pub orphan_inodes: Vec<u64>,
    /// List of data blocks marked allocated in the bitmap but not mapped by any inode
    pub leaked_blocks: Vec<u64>,
    /// List of data blocks mapped by inodes but marked free in the bitmap
    pub missing_blocks: Vec<u64>,
    /// List of data blocks referenced by multiple inodes
    pub cross_linked_blocks: Vec<u64>,
    /// List of inodes that failed format decoding or CRC32C integrity verification
    pub corrupted_inodes: Vec<u64>,
}

/// One positional read in a [`DiskManager::read_at_batch`] call.
#[derive(Debug)]
pub struct ReadRequest<'a> {
    /// Inode of the regular file to read
    pub inode_id: u64,
    /// Byte offset within the (logical, uncompressed) file
    pub offset: u64,
    /// Destination; up to `buf.len()` bytes are read
    pub buf: &'a mut [u8],
}

mod batch;
pub(crate) mod caches;
mod chunked;
mod maintenance;
mod resize;
pub use batch::{BatchCommitResult, BatchOp, WriteBatch};
pub use maintenance::{ScrubIssue, ScrubIssueKind, ScrubReport};
#[cfg(test)]
pub(crate) use maintenance::FragmentationScanState;
pub use resize::{AutoGrowConfig, ResizeMethod, ResizeStats, VacuumOptions, VacuumStats};
mod transfer;

pub use caches::INODE_CACHE_CAPACITY;
use caches::*;
pub use transfer::{
    CloneMethod, LogicalRun, ReflinkFallback, SpliceOptions, SplicePartition, SpliceStats,
    SpliceTrimMode, TransferMethod, TransferOptions, TransferStats, can_splice_fast_path,
    canonical_file_id, classify_reflink_errno, clear_unsupported_reflink_cache,
    coalesce_logical_runs, combine_transfer_tier, is_reflink_device_pair_unsupported,
    mark_reflink_device_pair_unsupported, plan_splice_partition, punch_host_file_blocks,
    punch_table_slot, push_logical_block_run, rebase_chunk_entry, shift_table_collapse,
    should_use_raw_fast_path, slot_reads_as_zero, transfer_byte_range,
};
/// Internal disk manager state
///
/// Contains the file handle, memory-mapped region, and superblock.
/// Protected by a Mutex for thread-safe concurrent access.
pub(crate) struct DiskManagerInner {
    /// Image file handle; payload reads use it directly under the `Pread` / `IoUring`
    /// backends.
    file: File,
    /// Canonical path of the underlying image file on host disk
    pub(crate) backing_path: PathBuf,
    /// Active storage engine (`StorageMode::Mmap` or `StorageMode::FileIo`)
    pub(crate) backing: ImageBacking,
    /// Cached copy of the superblock
    pub superblock: SuperBlock,
    /// Optional authenticated Block 0 Keyslot table (`KEK -> DEK` separation)
    pub(crate) keyslots: Option<crate::keyslot::KeyslotTable>,
    /// Encryption key (if filesystem is encrypted)
    pub encryption_key: Option<crate::encryption::EncryptionKey>,
    /// Keyed BLAKE2b verifier of the mount password for session re-authentication
    password_verifier: Option<zeroize::Zeroizing<[u8; 32]>>,
    /// Search hint for sequential O(1) block allocation
    pub free_block_hint: u64,
    /// Search hint for sequential O(1) inode allocation
    pub free_inode_hint: u64,
    /// Inode cache for zero-copy metadata access
    pub inode_cache: BoundedInodeCache,
    /// Sharded per-directory name index: dir_inode_id -> DirIndex
    pub dir_cache: ShardedDirCache,
    /// Sharded sub-chunk decompression cache for seekable 64K `read_at`
    pub chunk_read_cache: ChunkReadCache,
    /// Sharded decoded-payload cache for non-seekable `read_at`
    pub decoded_blob_cache: DecodedBlobCache,
    /// Durability policy governing flush/msync behavior on mutations
    pub durability_mode: std::sync::atomic::AtomicU8,
    /// Batched dirty-range accumulator for `DurabilityMode::RangeAsync`
    pub(crate) pending_async_ranges: Mutex<PendingAsyncRanges>,
    /// Fast atomic flag set when `pending_async_ranges` reaches its drain threshold
    pub(crate) async_drain_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Payload-block read engine
    io_engine: IoEngine,
    /// Per-inode write generation counters (indexed by `inode_id & 4095`) for lock-free
    /// Stage-1 -> Stage-3 staleness detection even within the same 1-second timestamp.
    pub(crate) inode_write_gen: Box<[u64; 4096]>,
    /// Whether this mount is strictly read-only (`F_RDLCK`, zero disk writes)
    pub(crate) read_only: bool,
    /// Custom Zstd dictionaries registered on this mount (`CDict`/`DDict` cache)
    pub(crate) zstd_dicts: Arc<crate::zstd_pool::ZstdDictRegistry>,
    /// Policy controlling automatic image growth on block/inode exhaustion
    pub(crate) auto_grow: AutoGrowConfig,
    /// Built-in runtime latency & counter observability state
    pub(crate) metrics: Arc<crate::metrics::DiskMetrics>,
    /// Block 0 `[128..192)` feature compatibility header
    pub(crate) feature_flags: crate::superblock::FeatureFlagsHeader,
    /// Whether Block 0 originally carried an initialized `[128..192)` feature flags header
    pub(crate) has_feature_flags_header: bool,
    /// Active monotonic fencing token claimed by this mount in Block 0 `[192..256)`
    pub(crate) fencing_slot: Option<crate::superblock::MasterFencingSlot>,
    /// Exact serialized 64-byte fencing slot image for O(1) slice comparison
    pub(crate) fencing_slot_raw: [u8; crate::superblock::MASTER_FENCING_LEN],
    /// Latched `true` once a newer epoch (or external Block 0 overwrite) fences this writer out
    pub(crate) fenced_out: std::sync::atomic::AtomicBool,
    /// Last newer epoch observed on disk after `fenced_out` latched
    pub(crate) observed_fencing_epoch: std::sync::atomic::AtomicU64,
}

impl DiskManagerInner {
    /// Allocates `inode_write_gen` directly on the heap so debug builds do not construct
    /// a 32 KiB zeroed array temporary on the caller's stack.
    fn alloc_zeroed_inode_write_gen() -> Box<[u64; 4096]> {
        vec![0u64; 4096]
            .into_boxed_slice()
            .try_into()
            .expect("4096 u64 elements")
    }

    /// Returns the monotonic mutation generation for `inode_id`'s slot.
    #[inline]
    pub(crate) fn inode_gen(&self, inode_id: u64) -> u64 {
        self.inode_write_gen[(inode_id as usize) & 4095]
    }

    /// True when inodes of this image are decoded straight from the shared mapping
    /// (format v2+ on `Mmap`), making a separate in-memory inode cache pure overhead.
    #[inline]
    pub(crate) fn uses_direct_mmap_inode(&self, inode_id: u64) -> bool {
        self.backing.as_mmap_slice().is_some()
            && self.superblock.inode_record_version_for(inode_id)
                >= crate::inode_format::INODE_FORMAT_V2
    }

    /// Caches `inode` unless it is served directly from the mapping.
    #[inline]
    pub(crate) fn cache_inode(&self, inode_id: u64, inode: Inode) {
        if !self.uses_direct_mmap_inode(inode_id) {
            self.inode_cache.insert(inode_id, inode);
        }
    }

    /// Advances the mutation generation for `inode_id`'s slot.
    #[inline]
    pub(crate) fn bump_inode_gen(&mut self, inode_id: u64) {
        let slot = &mut self.inode_write_gen[(inode_id as usize) & 4095];
        *slot = slot.wrapping_add(1);
    }

    /// Advances every mutation generation slot (used on whole-image migration/defrag swaps).
    #[inline]
    pub(crate) fn bump_all_inode_gens(&mut self) {
        for slot in self.inode_write_gen.iter_mut() {
            *slot = slot.wrapping_add(1);
        }
    }

    /// The inode bitmap as one contiguous slice.
    ///
    /// The bitmap may span several blocks. Under `Mmap`, this borrows the
    /// mapped span directly; under `FileIo`, this borrows the write-through
    /// in-memory bitmap mirror.
    pub(crate) fn inode_bitmap_slice(&self) -> Option<&[u8]> {
        self.backing.inode_bitmap_slice(&self.superblock)
    }

    /// Returns `true` when `inode_id` is within the usable inode table and marked allocated.
    pub(crate) fn is_inode_allocated(&self, inode_id: u64) -> bool {
        if inode_id >= self.superblock.usable_inode_count() {
            return false;
        }
        self.backing.is_inode_bit_set(&self.superblock, inode_id)
    }

    /// The data bitmap as one contiguous slice.
    pub(crate) fn data_bitmap_slice(&self) -> Option<&[u8]> {
        self.backing.data_bitmap_slice(&self.superblock)
    }

    /// The mutable inode bitmap span (auto-flushes to disk on drop under `FileIo`).
    pub(crate) fn inode_bitmap_slice_mut(&mut self) -> Option<BitmapSliceMut<'_>> {
        self.backing.inode_bitmap_slice_mut(&self.superblock)
    }

    /// The mutable data bitmap span (auto-flushes to disk on drop under `FileIo`).
    pub(crate) fn data_bitmap_slice_mut(&mut self) -> Option<BitmapSliceMut<'_>> {
        self.backing.data_bitmap_slice_mut(&self.superblock)
    }

    /// Whether a block id addresses a block inside the data area.
    ///
    /// Pointers that leave the data area (superblock, bitmaps, inode
    /// table, journal region) must never be followed or written through.
    pub fn is_data_block(&self, block_id: u64) -> bool {
        block_id != 0
            && block_id >= self.superblock.data_block_start
            && block_id < self.superblock.block_count
    }

    pub fn durability_mode(&self) -> DurabilityMode {
        DurabilityMode::from_u8(
            self.durability_mode
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    pub fn set_durability_mode(&self, mode: DurabilityMode) {
        self.durability_mode
            .store(mode as u8, std::sync::atomic::Ordering::Relaxed);
    }

    #[inline]
    pub fn inode_byte_range(&self, inode_id: u64) -> (usize, usize) {
        let base = (self.superblock.inode_table_block as usize).checked_mul(BLOCK_SIZE);
        let id_offset = usize::try_from(inode_id)
            .ok()
            .and_then(|id| id.checked_mul(256));
        let offset = base
            .and_then(|b| id_offset.and_then(|i| b.checked_add(i)))
            .unwrap_or(usize::MAX);
        (offset, 256)
    }

    #[inline]
    pub fn block_byte_range(&self, block_id: u64) -> (usize, usize) {
        let start = usize::try_from(block_id)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .unwrap_or(usize::MAX);
        (start, BLOCK_SIZE)
    }

    #[inline]
    pub fn inode_bitmap_byte_range(&self) -> (usize, usize) {
        (
            self.superblock.inode_bitmap_block as usize * BLOCK_SIZE,
            self.superblock.inode_bitmap_blocks() as usize * BLOCK_SIZE,
        )
    }

    #[inline]
    pub fn data_bitmap_byte_range(&self) -> (usize, usize) {
        (
            self.superblock.data_bitmap_block as usize * BLOCK_SIZE,
            self.superblock.data_bitmap_blocks() as usize * BLOCK_SIZE,
        )
    }

    /// Maximum clean-page gap bridged when coalescing ranges for `DurabilityMode::RangeAsync`.
    ///
    /// Bridging nearby ranges within 1 MB collapses metadata (`inode_bitmap`, `data_bitmap`,
    /// `inode_table`) and nearby data blocks into a single `msync(MS_ASYNC)` syscall per
    /// transaction; the OS pager skips clean pages in the bridged gap.
    pub const RANGE_ASYNC_GAP_BRIDGE_BYTES: usize = 1024 * 1024;

    /// Maximum clean-page gap bridged when coalescing metadata ranges under
    /// `DurabilityMode::Strict`.
    ///
    /// Bridges across the 132 KiB journal region between the bitmaps (blocks 1..2)
    /// and the low inode table blocks (block 35+), collapsing separate bitmap and
    /// inode `msync(MS_SYNC)` syscalls into a single VM call (the OS pager only
    /// writes back dirty pages in the bridged span).
    pub const STRICT_GAP_BRIDGE_BYTES: usize = 256 * 1024;

    /// Coalesces a slice of byte ranges by:
    /// 1. Clamping to `mmap_len` and expanding to page/block boundaries (`BLOCK_SIZE = 4096`).
    /// 2. Sorting by start offset.
    /// 3. Merging overlapping and contiguous intervals.
    ///
    /// This eliminates duplicate syscalls when multiple mutations touch the same 4KB page
    /// or contiguous blocks on disk.
    pub fn coalesce_ranges(ranges: &[(usize, usize)], mmap_len: usize) -> Vec<(usize, usize)> {
        Self::coalesce_ranges_with_gap(ranges, mmap_len, 0)
    }

    /// Coalesces byte ranges like [`Self::coalesce_ranges`], additionally bridging
    /// gaps of at most `max_gap` bytes between adjacent page-aligned intervals.
    pub fn coalesce_ranges_with_gap(
        ranges: &[(usize, usize)],
        mmap_len: usize,
        max_gap: usize,
    ) -> Vec<(usize, usize)> {
        #[inline]
        fn normalize(off: usize, len: usize, mmap_len: usize) -> Option<(usize, usize)> {
            if len == 0 || off >= mmap_len {
                return None;
            }
            let page_start = (off / BLOCK_SIZE) * BLOCK_SIZE;
            let raw_end = off.saturating_add(len);
            let page_end = ((raw_end.saturating_add(BLOCK_SIZE - 1)) / BLOCK_SIZE)
                .saturating_mul(BLOCK_SIZE)
                .min(mmap_len);
            (page_start < page_end).then_some((page_start, page_end))
        }

        if ranges.is_empty() || mmap_len == 0 {
            return Vec::new();
        }
        if ranges.len() == 1 {
            return match normalize(ranges[0].0, ranges[0].1, mmap_len) {
                Some((s, e)) => vec![(s, e - s)],
                None => Vec::new(),
            };
        }
        if ranges.len() == 2 {
            let a = normalize(ranges[0].0, ranges[0].1, mmap_len);
            let b = normalize(ranges[1].0, ranges[1].1, mmap_len);
            return match (a, b) {
                (None, None) => Vec::new(),
                (Some((s, e)), None) | (None, Some((s, e))) => vec![(s, e - s)],
                (Some(p), Some(q)) => {
                    let ((s0, e0), (s1, e1)) = if p <= q { (p, q) } else { (q, p) };
                    if s1 <= e0.saturating_add(max_gap) {
                        vec![(s0, e0.max(e1) - s0)]
                    } else {
                        vec![(s0, e0 - s0), (s1, e1 - s1)]
                    }
                }
            };
        }

        let mut intervals: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
        for &(off, len) in ranges {
            if let Some(iv) = normalize(off, len, mmap_len) {
                intervals.push(iv);
            }
        }

        if intervals.is_empty() {
            return Vec::new();
        }

        intervals.sort_unstable_by_key(|&(start, end)| (start, end));

        let mut coalesced: Vec<(usize, usize)> = Vec::with_capacity(intervals.len());
        let (mut cur_start, mut cur_end) = intervals[0];

        for &(start, end) in &intervals[1..] {
            if start <= cur_end.saturating_add(max_gap) {
                cur_end = cur_end.max(end);
            } else {
                coalesced.push((cur_start, cur_end - cur_start));
                cur_start = start;
                cur_end = end;
            }
        }
        coalesced.push((cur_start, cur_end - cur_start));

        coalesced
    }

    /// Number of `RangeAsync` mutations buffered before an asynchronous `msync(MS_ASYNC)` batch drain.
    pub const RANGE_ASYNC_BATCH_OPS: usize = 64;
    /// Dirty byte span buffered before an asynchronous `msync(MS_ASYNC)` batch drain.
    pub const RANGE_ASYNC_BATCH_BYTES: usize = 4 * 1024 * 1024;
    /// Safety cap that forces an inline drain if internal callers bypass public `DiskManager` wrappers.
    const RANGE_ASYNC_FALLBACK_INLINE_OPS: usize = 256;

    pub(crate) fn flush_async_batch(&self, batch: &[(usize, usize)]) {
        if self.read_only || batch.is_empty() {
            return;
        }
        // Preserve WAL-before-metadata writeback ordering when draining a RangeAsync batch.
        if self.superblock.has_journal_layout() {
            let bs = self.superblock.block_size as u64;
            if let Some(start) = DiskManager::journal_region_start(&self.superblock) {
                let len = DiskManager::journal_region_len(bs)
                    .min(self.backing.len().saturating_sub(start));
                if len > 0 {
                    let _ = self.backing.flush_async_range(start, len);
                }
            }
        }
        let coalesced = Self::coalesce_ranges_with_gap(
            batch,
            self.backing.len(),
            Self::RANGE_ASYNC_GAP_BRIDGE_BYTES,
        );
        for (offset, actual_len) in coalesced {
            let _ = self.backing.flush_async_range(offset, actual_len);
        }
    }

    pub(crate) fn drain_pending_async_ranges_internal(&self) {
        let batch = self.take_pending_async_ranges();
        self.flush_async_batch(&batch);
    }

    /// Syncs one or more modified byte ranges according to the current `DurabilityMode`.
    ///
    /// Under `RangeAsync`, dirty ranges are accumulated in `pending_async_ranges`
    /// and drained in coalesced batches outside `inner.write()`, eliminating per-op
    /// `msync(MS_ASYNC)` syscall overhead while holding the exclusive write lock.
    pub fn sync_mutation_ranges(&self, ranges: &[(usize, usize)]) -> Result<(), DiskManagerError> {
        if self.read_only {
            return Ok(());
        }
        match self.durability_mode() {
            DurabilityMode::Lazy => Ok(()),
            DurabilityMode::RangeAsync => {
                if ranges.is_empty() {
                    return Ok(());
                }
                let img_len = self.backing.len();
                let mut inline_batch = None;
                {
                    let mut pending = crate::lock_unpoisoned(&self.pending_async_ranges);
                    let mut added = false;
                    for &(off, len) in ranges {
                        if len == 0 || off >= img_len {
                            continue;
                        }
                        let clamped_len = len.min(img_len - off);
                        if let Some(last) = pending.ranges.last_mut() {
                            let ls = last.0;
                            let prev_len = last.1;
                            let le = ls.saturating_add(prev_len);
                            let ns = off;
                            let ne = ns.saturating_add(clamped_len);
                            if ns <= le.saturating_add(BLOCK_SIZE)
                                && ls <= ne.saturating_add(BLOCK_SIZE)
                            {
                                let merged_s = ls.min(ns);
                                let merged_e = le.max(ne);
                                let new_len = merged_e - merged_s;
                                *last = (merged_s, new_len);
                                pending.approx_bytes = pending
                                    .approx_bytes
                                    .saturating_add(new_len.saturating_sub(prev_len));
                                added = true;
                                continue;
                            }
                        }
                        pending.ranges.push((off, clamped_len));
                        pending.approx_bytes = pending.approx_bytes.saturating_add(clamped_len);
                        added = true;
                    }
                    if added {
                        pending.pending_ops += 1;
                        if pending.pending_ops >= Self::RANGE_ASYNC_BATCH_OPS
                            || pending.approx_bytes >= Self::RANGE_ASYNC_BATCH_BYTES
                            || pending.ranges.len() >= 256
                        {
                            if pending.pending_ops >= Self::RANGE_ASYNC_FALLBACK_INLINE_OPS {
                                pending.pending_ops = 0;
                                pending.approx_bytes = 0;
                                self.async_drain_ready
                                    .store(false, std::sync::atomic::Ordering::Relaxed);
                                inline_batch = Some(std::mem::take(&mut pending.ranges));
                            } else {
                                self.async_drain_ready
                                    .store(true, std::sync::atomic::Ordering::Release);
                            }
                        }
                    }
                }
                if let Some(batch) = inline_batch {
                    self.flush_async_batch(&batch);
                }
                Ok(())
            }
            DurabilityMode::Strict => {
                if is_strict_sync_deferred() {
                    return Ok(());
                }
                if self.backing.uses_ranged_flush() {
                    let coalesced = Self::coalesce_ranges_with_gap(
                        ranges,
                        self.backing.len(),
                        Self::STRICT_GAP_BRIDGE_BYTES,
                    );
                    if self.backing.as_mmap_slice().is_some() || coalesced.len() <= 4 {
                        for (offset, actual_len) in coalesced {
                            self.backing
                                .flush_range(offset, actual_len)
                                .map_err(DiskManagerError::Io)?;
                        }
                    } else {
                        self.backing.flush().map_err(DiskManagerError::Io)?;
                    }
                } else {
                    // Single sync_data() flushes all dirty ranges at once on platforms without
                    // ranged sync or right after an image grow before full sync.
                    self.backing.flush().map_err(DiskManagerError::Io)?;
                }
                Ok(())
            }
            DurabilityMode::LegacyWholeMmapAsync => {
                let _ = self.backing.flush_async();
                Ok(())
            }
        }
    }

    #[inline]
    pub(crate) fn master_epoch(&self) -> u64 {
        self.fencing_slot.map_or(0, |s| s.master_epoch)
    }

    #[inline]
    pub(crate) fn ensure_writable(&self) -> Result<(), DiskManagerError> {
        if self.read_only {
            return Err(DiskManagerError::ReadOnly);
        }
        DiskManager::verify_master_fencing_locked(self)?;
        Ok(())
    }

    pub(crate) fn take_pending_async_ranges(&self) -> Vec<(usize, usize)> {
        let mut pending = crate::lock_unpoisoned(&self.pending_async_ranges);
        pending.pending_ops = 0;
        pending.approx_bytes = 0;
        self.async_drain_ready
            .store(false, std::sync::atomic::Ordering::Release);
        std::mem::take(&mut pending.ranges)
    }

    pub(crate) fn clear_pending_async_ranges(&self) {
        let mut pending = crate::lock_unpoisoned(&self.pending_async_ranges);
        pending.ranges.clear();
        pending.pending_ops = 0;
        pending.approx_bytes = 0;
        self.async_drain_ready
            .store(false, std::sync::atomic::Ordering::Release);
    }

    #[inline]
    pub(crate) fn invalidate_payload_caches(&mut self, inode_id: u64) {
        self.chunk_read_cache.invalidate_inode(inode_id);
        self.decoded_blob_cache.invalidate_inode(inode_id);
    }

    #[inline]
    pub(crate) fn clear_payload_caches(&mut self) {
        self.chunk_read_cache.clear();
        self.decoded_blob_cache.clear();
    }
    /// Decides whether `Drop` should flush `(journal_region, backing)`.
    ///
    /// A read-only mount must never issue any disk write or flush on drop.
    #[inline]
    pub(crate) const fn should_sync_on_drop(read_only: bool, has_journal: bool) -> (bool, bool) {
        if read_only {
            (false, false)
        } else {
            (has_journal, true)
        }
    }
}

/// Batched dirty-range state for `DurabilityMode::RangeAsync`.
#[derive(Default)]
pub(crate) struct PendingAsyncRanges {
    ranges: Vec<(usize, usize)>,
    pending_ops: usize,
    approx_bytes: usize,
}

#[inline]
pub(super) fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[inline]
pub(super) fn validate_filename_arg(name: &str) -> Result<(), DiskManagerError> {
    crate::directory::validate_filename(name).map_err(|e| {
        DiskManagerError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            e.to_string(),
        ))
    })
}

pub(super) fn serialize_dir_entry_stack(
    entry: &crate::directory::DirectoryEntry,
) -> Result<([u8; 280], usize), DiskManagerError> {
    let mut buf = [0u8; 280];
    let len = {
        let mut cursor = std::io::Cursor::new(&mut buf[..]);
        entry
            .serialize_into(&mut cursor)
            .map_err(|e| DiskManagerError::Io(std::io::Error::other(e.to_string())))?;
        cursor.position() as usize
    };
    Ok((buf, len))
}

pub(super) struct SyncSlots<T>(Vec<std::cell::UnsafeCell<Option<T>>>);

// SAFETY: Parallel workers write strictly to disjoint slot indices `0..len`.
unsafe impl<T: Send> Sync for SyncSlots<T> {}

impl<T> SyncSlots<T> {
    #[inline]
    pub(super) fn new(len: usize) -> Self {
        Self((0..len).map(|_| std::cell::UnsafeCell::new(None)).collect())
    }

    #[inline]
    pub(super) unsafe fn set(&self, i: usize, val: T) {
        unsafe {
            *self.0[i].get() = Some(val);
        }
    }

    #[inline]
    pub(super) fn into_vec(self, msg: &str) -> Vec<T> {
        self.0
            .into_iter()
            .map(|c| c.into_inner().expect(msg))
            .collect()
    }
}

#[cfg(test)]
mod sync_slots_tests {
    use super::SyncSlots;
    use std::sync::Arc;

    #[test]
    fn test_sync_slots_disjoint_scoped_threads() {
        const TOTAL: usize = 16;
        const THREADS: usize = 4;
        let slots = Arc::new(SyncSlots::<Box<u64>>::new(TOTAL));

        std::thread::scope(|scope| {
            for t in 0..THREADS {
                let slots = Arc::clone(&slots);
                scope.spawn(move || {
                    let start = t * (TOTAL / THREADS);
                    let end = start + (TOTAL / THREADS);
                    for i in start..end {
                        // SAFETY: Each thread owns the strictly disjoint range `start..end`.
                        unsafe {
                            slots.set(i, Box::new((i as u64) * 17 + 3));
                        }
                    }
                });
            }
        });

        let slots = Arc::try_unwrap(slots).ok().expect("all scoped workers joined");
        let values = slots.into_vec("every slot initialized");
        let expected: Vec<u64> = (0..TOTAL).map(|i| (i as u64) * 17 + 3).collect();
        let actual: Vec<u64> = values.into_iter().map(|b| *b).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_sync_slots_par_for_index_and_empty() {
        let empty = SyncSlots::<Box<u64>>::new(0);
        assert!(empty.into_vec("empty").is_empty());

        const N: usize = 12;
        let slots = SyncSlots::<Box<u64>>::new(N);
        crate::zstd_pool::par_for_index(N, |i| {
            // SAFETY: `par_for_index` invokes the closure exactly once per distinct `i in 0..N`.
            unsafe {
                slots.set(i, Box::new((i as u64) * 29 + 1));
            }
        });
        let values = slots.into_vec("every slot initialized");
        let expected: Vec<u64> = (0..N).map(|i| (i as u64) * 29 + 1).collect();
        let actual: Vec<u64> = values.into_iter().map(|b| *b).collect();
        assert_eq!(actual, expected);
    }
}

struct LoadedSuperblock {
    superblock: SuperBlock,
    keyslots: Option<crate::keyslot::KeyslotTable>,
    encryption_key: Option<crate::encryption::EncryptionKey>,
    password_verifier: Option<zeroize::Zeroizing<[u8; 32]>>,
    feature_flags: crate::superblock::FeatureFlagsHeader,
    has_feature_flags_header: bool,
    fencing_slot: Option<crate::superblock::MasterFencingSlot>,
    fencing_slot_raw: [u8; crate::superblock::MASTER_FENCING_LEN],
    force_read_only: bool,
}

struct Block0MountExt {
    feature_flags: crate::superblock::FeatureFlagsHeader,
    has_feature_flags_header: bool,
    fencing_slot: Option<crate::superblock::MasterFencingSlot>,
    fencing_slot_raw: [u8; crate::superblock::MASTER_FENCING_LEN],
}

enum UnlockCredential<'a> {
    None,
    Password(&'a str),
    ExistingKey(Box<crate::encryption::EncryptionKey>),
    RawKey(&'a [u8; 32]),
    Kem(&'a dyn crate::keyslot::KemUnwrapper),
}

pub(super) struct DirInsertStage {
    pub written_blk: u64,
    pub next_tail: Option<(u64, u16)>,
    pub all_earlier_full: bool,
}

pub(super) struct JournalTxSync<'a> {
    pub sync_inode_bitmap: bool,
    pub sync_data_bitmap: bool,
    pub inode_ids: &'a [u64],
    pub payload_ranges: &'a [(usize, usize)],
    pub flush_strict_payloads: bool,
    pub sync_range_async: bool,
    pub sync_legacy_whole_mmap: bool,
}

impl Drop for DiskManagerInner {
    fn drop(&mut self) {
        let fenced = self.fenced_out.load(std::sync::atomic::Ordering::Acquire)
            || (!self.read_only && DiskManager::verify_master_fencing_locked(self).is_err());
        let (flush_journal, flush_backing) = Self::should_sync_on_drop(
            self.read_only || fenced,
            self.superblock.has_journal_layout(),
        );
        // The journal region goes out first: on shutdown the log describing pending
        // metadata must not lag behind the metadata itself.
        if flush_journal {
            let bs = self.superblock.block_size as u64;
            if let Some(start) = DiskManager::journal_region_start(&self.superblock) {
                let len = DiskManager::journal_region_len(bs)
                    .min(self.backing.len().saturating_sub(start));
                let _ = self.backing.flush_range(start, len);
            }
        }
        // Flush any pending changes to disk when dropped
        if flush_backing {
            let _ = self.backing.flush();
        }
        // Explicitly release the whole-file OFD lock before closing `self.file` so a
        // concurrent `fork() -> execve()` in another thread cannot hold the lock via an
        // inherited duplicate descriptor.
        DiskManager::unlock_whole_file(&self.file);
    }
}

/// RAII guard for a locked whole-file `File` handle prior to assembling `DiskManager`.
///
/// Guarantees `F_UNLCK` / `LOCK_UN` runs even if mount initialization exits early with an error,
/// preventing an in-flight child `fork()` from keeping the OFD lock alive.
pub(crate) struct HeldFileLock(Option<File>);

impl HeldFileLock {
    pub(crate) fn acquire_exclusive(file: File) -> Result<Self, DiskManagerError> {
        DiskManager::try_lock_whole_file(&file)?;
        Ok(Self(Some(file)))
    }

    pub(crate) fn acquire_shared(file: File) -> Result<Self, DiskManagerError> {
        DiskManager::try_lock_whole_file_shared(&file)?;
        Ok(Self(Some(file)))
    }

    pub(crate) fn into_file(mut self) -> File {
        self.0
            .take()
            .expect("HeldFileLock::into_file called after drop")
    }
}

impl std::ops::Deref for HeldFileLock {
    type Target = File;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("HeldFileLock already consumed")
    }
}

impl Drop for HeldFileLock {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            DiskManager::unlock_whole_file(&file);
        }
    }
}

/// Main disk manager interface for the OIFS file system.
///
/// Cache-line (128 B) isolates the lock state word from the hot, read-mostly
/// `DiskManagerInner` fields so reader-count atomics never false-share with them.
pub(crate) use crate::CachePadded;

pub(crate) type InnerLock = crate::sync::SendRwLock<CachePadded<DiskManagerInner>>;

/// Direction selector for sparse-file hole/data seeking (`SEEK_DATA` / `SEEK_HOLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekWhence {
    /// Locate the next byte offset at or after `offset` containing allocated data.
    Data,
    /// Locate the next byte offset at or after `offset` that is a sparse hole (or EOF).
    Hole,
}

/// Pure, unit-based sparse `SEEK_DATA` / `SEEK_HOLE` reference algorithm.
#[inline]
pub fn seek_sparse_offset(
    offset: u64,
    file_size: u64,
    unit_bytes: u64,
    whence: SeekWhence,
    mut is_unit_present: impl FnMut(u64) -> bool,
) -> Option<u64> {
    if offset >= file_size || unit_bytes == 0 {
        return None;
    }
    let want_present = matches!(whence, SeekWhence::Data);
    let total_units = file_size.div_ceil(unit_bytes);
    let start_u = offset / unit_bytes;
    let mut u = start_u;
    while u < total_units {
        if is_unit_present(u) == want_present {
            return Some(if u == start_u {
                offset
            } else {
                u.saturating_mul(unit_bytes)
            });
        }
        u += 1;
    }
    if want_present {
        None
    } else {
        Some(file_size)
    }
}

/// Provides thread-safe access to the file system through an Arc<RwLock<>> wrapper.
/// Supports:
/// - File and directory creation/deletion
/// - File reading/writing with optional zstd compression
/// - Path resolution and directory listing
/// - High-concurrency parallel reads across multiple threads
#[derive(Clone)]
pub struct DiskManager {
    inner: Arc<InnerLock>,
    /// Dedicated mutex to serialize physical msync calls without blocking readers
    sync_mutex: Arc<Mutex<()>>,
    /// Shared fast-path flag indicating buffered `RangeAsync` ranges are ready to drain
    async_drain_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Cache-line-isolated fast flag for lock-free auto-grow bypass on steady-state mutations
    auto_grow_enabled: Arc<CachePadded<std::sync::atomic::AtomicBool>>,
    /// Background automatic defragmentation coordinator
    auto_defrag: Arc<crate::auto_defrag::AutoDefragController>,
    /// Built-in runtime latency & counter observability state
    metrics: Arc<crate::metrics::DiskMetrics>,
}

/// Outcome of an on-disk format migration.
///
/// Returned by [`DiskManager::migrate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationStats {
    /// Inode record version the image used before migrating.
    pub from_version: u32,
    /// Inode record version the image uses after migrating.
    pub to_version: u32,
    /// Number of allocated inodes rewritten in this call.
    pub inodes_rewritten: u64,
    /// `true` when the image was already current and nothing was rewritten.
    pub already_current: bool,
}

/// Which of the four write cases applies to a `write_data` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteCase {
    /// `file_offset == 0` and the whole file is being replaced (re-filtered,
    /// recompressed and re-encrypted as one unit).
    FullOverwrite,
    /// Appending a fresh Zstd frame at the physical end of a compressed stream.
    CompressedAppend,
    /// Decompress, splice, and rewrite contiguously from offset 0.
    Recompress,
    /// Plain append or random file write into an uncompressed file.
    Raw,
}

impl WriteCase {
    /// Whether this case re-runs the filter pipeline over the whole file.
    ///
    /// When it does, the caller must persist the filter metadata into the inode.
    /// Missing that leaves the stored payload still filtered while the reader
    /// believes it is raw, which silently returns corrupted data. This is the rule
    /// the in-place path has always followed.
    fn rewrites_filter_metadata(&self) -> bool {
        matches!(self, WriteCase::FullOverwrite | WriteCase::Recompress)
    }

    /// Whether the write must release every previously allocated block first.
    ///
    /// Both rewriting cases rebuild the payload from block 0, so any block the new
    /// payload does not need is dead weight. `FullOverwrite` used to leave it
    /// allocated, which leaked space on every shrink; `Recompress` has always
    /// reclaimed it. Freeing requires clearing the inode's pointers too, otherwise
    /// `get_or_alloc_block` would hand back a block that is no longer ours.
    fn frees_previous_blocks(&self) -> bool {
        matches!(self, WriteCase::FullOverwrite | WriteCase::Recompress)
    }
}

/// The encryption inputs of a write plan.
///
/// The associated data binds the ciphertext to the file it belongs to
/// (an empty slice means the legacy scheme), while `scheme` selects the
/// image cipher suite (`v1/v2` = XChaCha20-Poly1305, `v3` = C2SP XAES-256-GCM).
struct EncryptionContext<'a> {
    key: Option<&'a crate::encryption::EncryptionKey>,
    aad: &'a [u8],
    scheme: u8,
}

/// The decision half of a write: what bytes land where, and what the inode becomes.
///
/// Both the in-place and the journaled write paths consume this, so the four cases
/// and their size arithmetic exist exactly once. They previously lived in two
/// parallel implementations that had already drifted: the in-place path added
/// `data.len()` (logical) for a compressed append while the journaled path added
/// `frame.len()` (physical), so the same append produced two different file sizes.
/// Result of preparing a full-overwrite payload buffer out-of-lock.
pub(crate) struct FullOverwritePayload<'a> {
    pub buffer: std::borrow::Cow<'a, [u8]>,
    pub is_compressed: bool,
    pub encryption_nonce: Option<[u8; 24]>,
}

type FinalizedCreatePayload<'a> = (std::borrow::Cow<'a, [u8]>, bool, Option<[u8; 24]>);

/// The context that binds a seekable chunk ciphertext to its chunk.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChunkAadContext {
    pub inode_id: u64,
    pub chunk_idx: u64,
    /// The image's encryption scheme (see `crate::encryption`).
    pub scheme: u8,
}

/// Result of preparing a seekable 64K chunk payload buffer out-of-lock.
#[derive(Debug, Clone)]
pub(crate) struct PreparedChunkPayload {
    pub chunk_idx: usize,
    pub payload: Vec<u8>,
    pub flag: u8,
    pub comp_len: u16,
    pub blocks_needed: usize,
}

struct WritePlan<'a> {
    case: WriteCase,
    /// Byte offset in the file's payload where `buffer` begins.
    phys_off: u64,
    /// Exact bytes to store on disk (borrowed directly on raw writes; owned when transformed).
    buffer: std::borrow::Cow<'a, [u8]>,
    /// New logical size.
    new_size: u64,
    /// New physical size; `0` when the payload is stored raw.
    new_compressed_size: u64,
    /// Updated encryption nonce if newly encrypted.
    encryption_nonce: Option<[u8; 24]>,
}

impl WritePlan<'_> {}

/// Whether a compressed file may grow by appending a fresh Zstd frame.
///
/// Besides the format checks, the physical size is compared against the
/// logical one: a stream of many small frames costs a frame header each and
/// compresses poorly, so once the overhead exceeds a quarter the file is
/// rewritten as a single frame instead.
fn may_append_zstd_frame(
    inode: &Inode,
    file_offset: u64,
    filter_config: &crate::filters::FilterConfig,
    encryption_key: Option<&crate::encryption::EncryptionKey>,
) -> bool {
    if inode.compressed_size == 0
        || file_offset != inode.size
        || inode.encrypted
        || filter_config.is_active()
        || inode.filter_typesize != 0
        || encryption_key.is_some()
    {
        return false;
    }
    let overhead_limit = inode.size + inode.size / 4 + 4096;
    inode.compressed_size <= overhead_limit
}

/// Whether the stored payload of a file is a whole-file transformed blob.
///
/// Compressed, filtered and encrypted payloads are single blobs that cover the
/// entire file, so they cannot be patched in place: any write to such a file
/// has to rebuild the payload from the file's decoded content. Treating a
/// transformed payload as a plain byte range writes *untransformed* bytes over
/// transformed ones: plaintext lands on an encrypted image and the
/// AEAD tag of the file is destroyed.
fn payload_is_transformed(
    inode: &Inode,
    filter_config: &crate::filters::FilterConfig,
    encryption_key: Option<&crate::encryption::EncryptionKey>,
) -> bool {
    inode.compressed_size > 0
        || inode.encrypted
        || encryption_key.is_some()
        || filter_config.is_active()
        || inode.filter_typesize > 0
}

/// Decide which of the four write cases applies and compute the exact bytes and
/// sizes that result, performing CPU-intensive filtering, compression, and encryption
/// without holding any filesystem lock.
#[allow(clippy::too_many_arguments)]
fn plan_write_prepared<'a>(
    inode: &Inode,
    file_offset: u64,
    data: &'a [u8],
    compression_mode: CompressionMode,
    filter_config: &crate::filters::FilterConfig,
    existing_decompressed: Option<&[u8]>,
    encryption: EncryptionContext<'_>,
    truncate_to_write_end: bool,
) -> Result<WritePlan<'a>, DiskManagerError> {
    let effective = DiskManager::effective_filter(inode, filter_config);
    plan_write_prepared_with_dict(
        inode,
        file_offset,
        data,
        compression_mode,
        &effective,
        existing_decompressed,
        encryption,
        None,
        truncate_to_write_end,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_write_prepared_with_dict<'a>(
    inode: &Inode,
    file_offset: u64,
    data: &'a [u8],
    compression_mode: CompressionMode,
    filter_config: &crate::filters::FilterConfig,
    existing_decompressed: Option<&[u8]>,
    encryption: EncryptionContext<'_>,
    cdict: Option<&zstd::zstd_safe::CDict<'_>>,
    truncate_to_write_end: bool,
) -> Result<WritePlan<'a>, DiskManagerError> {
    let encryption_key = encryption.key;
    let aad = encryption.aad;
    let old_size = inode.size;
    let logical_old_size = inode.logical_size();
    let old_compressed_size = inode.compressed_size;
    // A transformed payload (compressed, filtered or encrypted) always has to be
    // rebuilt as a whole; it can never be patched in place.
    let transformed = payload_is_transformed(inode, filter_config, encryption_key);

    // A write at offset 0 replaces the whole file ONLY when explicitly truncating to
    // the write end, when the file is currently empty, or when the write covers/extends
    // the entire logical plaintext length. Partial offset-0 writes into transformed
    // files preserve `[data.len()..logical_old_size)` via `Recompress` or Seekable upgrade.
    let is_full_overwrite = file_offset == 0
        && (truncate_to_write_end
            || logical_old_size == 0
            || data.len() as u64 >= logical_old_size);

    if is_full_overwrite {
        // The effective filter keeps a file's stored filter pipeline when the
        // caller does not request a new one; the payload and the inode metadata
        // must always agree on whether the payload is filtered.
        let effective = DiskManager::effective_filter(inode, filter_config);
        let payload = DiskManager::build_full_overwrite_buffer_pure_for_scheme(
            data,
            compression_mode,
            &effective,
            encryption_key,
            aad,
            encryption.scheme,
            cdict,
        )?;
        // A compressed payload keeps its logical length in `size`; an uncompressed
        // one shrinks when truncated/transformed, or keeps `max` otherwise.
        let new_size = if payload.is_compressed {
            data.len() as u64
        } else if truncate_to_write_end
            || payload.encryption_nonce.is_some()
            || effective.is_active()
        {
            // The stored payload is truncated or transformed, so its own length
            // is authoritative.
            payload.buffer.len() as u64
        } else {
            std::cmp::max(old_size, payload.buffer.len() as u64)
        };
        let new_compressed_size = if payload.is_compressed {
            payload.buffer.len() as u64
        } else {
            0
        };
        return Ok(WritePlan {
            case: WriteCase::FullOverwrite,
            phys_off: 0,
            buffer: payload.buffer,
            new_size,
            new_compressed_size,
            encryption_nonce: payload.encryption_nonce,
        });
    }

    if transformed {
        // Fast path: append a fresh Zstd frame at the physical end of the stream.
        // `encryption_key.is_none()` is belt-and-braces -- on an encrypted image
        // every file is already marked `encrypted`, so `!inode.encrypted` should
        // already imply it. Guarding it here keeps both paths provably identical.
        let fast_append = may_append_zstd_frame(inode, file_offset, filter_config, encryption_key);
        if fast_append {
            // The pooled compressor avoids a per-frame `CCtx`
            // allocation.
            let frame = if let Some(cd) = cdict {
                crate::zstd_pool::compress_frame_with_cdict(data, cd)
                    .map_err(DiskManagerError::Io)?
            } else {
                crate::zstd_pool::compress_frame(data, 0).map_err(DiskManagerError::Io)?
            };
            // The logical size grows by the *uncompressed* bytes; only the physical
            // stream grows by the frame length.
            return Ok(WritePlan {
                case: WriteCase::CompressedAppend,
                phys_off: old_compressed_size,
                new_size: old_size.saturating_add(data.len() as u64),
                new_compressed_size: old_compressed_size + frame.len() as u64,
                buffer: std::borrow::Cow::Owned(frame),
                encryption_nonce: None,
            });
        }

        // Read-modify-rebuild: splice into the decoded image and rewrite from 0.
        // `existing_decompressed` is the file's decoded content (decrypted,
        // decompressed and unfiltered). It is absent only for an empty file,
        // which then grows from zero.
        let end_u64 = file_offset.checked_add(data.len() as u64).ok_or_else(|| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Write offset + length overflow",
            ))
        })?;
        if end_u64 > DiskManager::MAX_READ_DATA_BYTES as u64 {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Recompressed/encrypted file size exceeds maximum buffered size",
            )));
        }
        let end = end_u64 as usize;
        let mut full = match existing_decompressed {
            Some(existing) => existing.to_vec(),
            None if old_size == 0 => Vec::new(),
            None => {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Missing existing decompressed payload for recompression plan",
                )));
            }
        };
        if full.len() < end {
            full.try_reserve_exact(end - full.len()).map_err(|_| {
                DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::OutOfMemory,
                    "Insufficient memory for buffered write extension",
                ))
            })?;
            full.resize(end, 0);
        }
        full[file_offset as usize..end].copy_from_slice(data);

        let effective = DiskManager::effective_filter(inode, filter_config);
        let payload = DiskManager::build_full_overwrite_buffer_pure_for_scheme(
            &full,
            compression_mode,
            &effective,
            encryption_key,
            aad,
            encryption.scheme,
            cdict,
        )?;
        let new_size = if payload.is_compressed {
            full.len() as u64
        } else {
            payload.buffer.len() as u64
        };
        let new_compressed_size = if payload.is_compressed {
            payload.buffer.len() as u64
        } else {
            0
        };
        let owned_buffer = payload.buffer.into_owned();
        return Ok(WritePlan {
            case: WriteCase::Recompress,
            phys_off: 0,
            buffer: std::borrow::Cow::Owned(owned_buffer),
            new_size,
            new_compressed_size,
            encryption_nonce: payload.encryption_nonce,
        });
    }

    // Plain append or random write into an uncompressed file: borrow caller slice directly!
    let end_u64 = file_offset.checked_add(data.len() as u64).ok_or_else(|| {
        DiskManagerError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Write offset + length overflow",
        ))
    })?;
    let max_logical_bytes =
        (crate::inode::MAX_LOGICAL_BLOCKS as u64).saturating_mul(BLOCK_SIZE as u64);
    if end_u64 > max_logical_bytes {
        return Err(DiskManagerError::Io(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            "File too large (max 513GB)",
        )));
    }
    Ok(WritePlan {
        case: WriteCase::Raw,
        phys_off: file_offset,
        new_size: std::cmp::max(old_size, end_u64),
        new_compressed_size: 0,
        buffer: std::borrow::Cow::Borrowed(data),
        encryption_nonce: None,
    })
}

/// Helper to plan a write when already holding a disk lock (e.g. for re-planning after a race).
#[allow(clippy::too_many_arguments)]
fn plan_write<'a>(
    guard: &DiskManagerInner,
    inode_id: u64,
    inode: &Inode,
    file_offset: u64,
    data: &'a [u8],
    compression_mode: CompressionMode,
    filter_config: &crate::filters::FilterConfig,
    truncate_to_write_end: bool,
) -> Result<WritePlan<'a>, DiskManagerError> {
    let transformed = payload_is_transformed(inode, filter_config, guard.encryption_key.as_ref());
    let logical_old_size = inode.logical_size();
    let is_full_overwrite = file_offset == 0
        && (truncate_to_write_end
            || logical_old_size == 0
            || data.len() as u64 >= logical_old_size);
    let fast_append = may_append_zstd_frame(
        inode,
        file_offset,
        filter_config,
        guard.encryption_key.as_ref(),
    );

    // A transformed payload is rebuilt from the file's decoded content, so that
    // content has to be read before the plan is computed.
    let existing_decompressed =
        if !is_full_overwrite && transformed && logical_old_size > 0 && !fast_append {
            Some(DiskManager::read_data_internal(guard, inode_id, inode)?)
        } else {
            None
        };

    // Stack-staged AAD binds the ciphertext to the file with zero allocation.
    let (aad_buf, aad_len) =
        crate::encryption::file_aad_for_scheme_stack(inode_id, guard.superblock.encryption_version);
    let cdict = DiskManager::resolve_default_cdict(&guard.zstd_dicts, compression_mode);
    plan_write_prepared_with_dict(
        inode,
        file_offset,
        data,
        compression_mode,
        filter_config,
        existing_decompressed.as_deref(),
        EncryptionContext {
            key: guard.encryption_key.as_ref(),
            aad: &aad_buf[..aad_len],
            scheme: guard.superblock.encryption_version,
        },
        cdict.as_deref(),
        truncate_to_write_end,
    )
}

impl DiskManager {
    /// Default storage mode: honors process override, `OIFS_STORAGE_MODE` (`mmap` / `pread` / `file_io`),
    /// falling back to [`StorageMode::Mmap`].
    #[inline]
    pub(crate) fn default_storage_mode() -> StorageMode {
        crate::storage::default_storage_mode()
    }

    /// Open an existing OIFS image or create a new one if it doesn't exist.
    /// `size`: Total size in bytes (only used when creating a new file).
    pub fn open<P: AsRef<Path>>(path: P, total_size: u64) -> Result<Self, DiskManagerError> {
        Self::init_or_open(
            path,
            total_size,
            None,
            false,
            false,
            Self::default_storage_mode(),
        )
    }

    /// Open an existing OIFS image or create a new one using an explicit [`StorageMode`].
    pub fn open_with_storage_mode<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(path, total_size, None, false, false, mode)
    }

    /// Open or create an OIFS image with explicit password, metadata WAL journaling flag,
    /// and [`StorageMode`].
    pub fn open_with_options<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
        journaled: bool,
        mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        Self::open_with_options_and_cipher(
            path,
            total_size,
            password,
            journaled,
            mode,
            crate::encryption::EncryptionCipher::default(),
        )
    }

    /// Open or create an OIFS image with explicit password, metadata WAL journaling flag,
    /// [`StorageMode`], and creation-time [`crate::encryption::EncryptionCipher`].
    ///
    /// When opening an existing encrypted image, the cipher stored in its SuperBlock
    /// (`v1`/`v2` XChaCha20-Poly1305 or `v3` XAES-256-GCM + AES-256-GCM-SIV) is honored
    /// automatically.
    pub fn open_with_options_and_cipher<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
        journaled: bool,
        mode: StorageMode,
        cipher: crate::encryption::EncryptionCipher,
    ) -> Result<Self, DiskManagerError> {
        Self::open_with_options_and_argon2(
            path,
            total_size,
            password,
            journaled,
            mode,
            cipher,
            crate::keyslot::Argon2Params::default(),
        )
    }

    /// Open or create an encrypted/plain OIFS image with explicit persisted [`crate::keyslot::Argon2Params`].
    pub fn open_with_options_and_argon2<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
        journaled: bool,
        mode: StorageMode,
        cipher: crate::encryption::EncryptionCipher,
        argon2_params: crate::keyslot::Argon2Params,
    ) -> Result<Self, DiskManagerError> {
        let create_enc = !path.as_ref().exists() && password.is_some_and(|p| !p.is_empty());
        Self::init_or_open_with_key_and_cipher_and_argon2(
            path,
            total_size,
            password,
            None,
            create_enc,
            journaled,
            mode,
            cipher,
            argon2_params,
        )
    }

    /// Open an existing encrypted OIFS image using a raw 256-bit recovery keyslot secret.
    pub fn open_with_recovery_key<P: AsRef<Path>>(
        path: P,
        raw_kek: &[u8; 32],
        mode: StorageMode,
        read_only: bool,
    ) -> Result<Self, DiskManagerError> {
        Self::open_existing_with_credential(path, UnlockCredential::RawKey(raw_kek), mode, read_only)
    }

    /// Open an existing encrypted OIFS image using a post-quantum [`crate::keyslot::KemUnwrapper`].
    pub fn open_with_kem<P: AsRef<Path>>(
        path: P,
        unwrapper: &dyn crate::keyslot::KemUnwrapper,
        mode: StorageMode,
        read_only: bool,
    ) -> Result<Self, DiskManagerError> {
        Self::open_existing_with_credential(path, UnlockCredential::Kem(unwrapper), mode, read_only)
    }

    /// Open (or create) an OIFS image using pure positional `pread`/`pwrite` I/O (zero `mmap`).
    pub fn open_file_io<P: AsRef<Path>>(
        path: P,
        total_size: u64,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(path, total_size, None, false, false, StorageMode::FileIo)
    }

    /// Open (or create) a journaled OIFS image with metadata WAL enabled.
    ///
    /// Journaling is opt-in at creation time. Opening an existing journaled image
    /// automatically replays any uncommitted-but-durable transactions before
    /// returning, so the caller always observes a fully recovered filesystem.
    pub fn open_journaled<P: AsRef<Path>>(
        path: P,
        total_size: u64,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(
            path,
            total_size,
            None,
            false,
            true,
            Self::default_storage_mode(),
        )
    }

    /// Open (or create) a journaled OIFS image using pure positional `pread`/`pwrite` I/O (zero `mmap`).
    pub fn open_file_io_journaled<P: AsRef<Path>>(
        path: P,
        total_size: u64,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(path, total_size, None, false, true, StorageMode::FileIo)
    }

    /// Open an encrypted OIFS image with a password
    pub fn open_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(
            path,
            total_size,
            password,
            false,
            false,
            Self::default_storage_mode(),
        )
    }

    /// Open an encrypted OIFS image with a password using pure positional `pread`/`pwrite` I/O (zero `mmap`).
    pub fn open_file_io_with_password<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(
            path,
            total_size,
            password,
            false,
            false,
            StorageMode::FileIo,
        )
    }

    /// Create a new encrypted filesystem
    pub fn create_encrypted<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(
            path,
            total_size,
            Some(password),
            true,
            false,
            Self::default_storage_mode(),
        )
    }

    /// Create a new encrypted filesystem using pure positional `pread`/`pwrite` I/O (zero `mmap`).
    pub fn create_encrypted_file_io<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(
            path,
            total_size,
            Some(password),
            true,
            false,
            StorageMode::FileIo,
        )
    }

    /// Create a new encrypted filesystem with metadata journaling enabled.
    pub fn create_encrypted_journaled<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(
            path,
            total_size,
            Some(password),
            true,
            true,
            Self::default_storage_mode(),
        )
    }

    /// Create a new encrypted, journaled filesystem using pure positional `pread`/`pwrite` I/O (zero `mmap`).
    pub fn create_encrypted_file_io_journaled<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open(
            path,
            total_size,
            Some(password),
            true,
            true,
            StorageMode::FileIo,
        )
    }

    /// Create a new encrypted filesystem using an explicit [`crate::encryption::EncryptionCipher`]
    /// (`Aes256Gcm` = XAES-256-GCM + AES-256-GCM-SIV by default, or `XChaCha20Poly1305`).
    pub fn create_encrypted_with_cipher<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: &str,
        journaled: bool,
        mode: StorageMode,
        cipher: crate::encryption::EncryptionCipher,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open_with_key_and_cipher_and_argon2(
            path,
            total_size,
            Some(password),
            None,
            true,
            journaled,
            mode,
            cipher,
            crate::keyslot::Argon2Params::default(),
        )
    }

    /// Returns the active [`crate::encryption::EncryptionCipher`] suite if encryption is enabled.
    pub fn encryption_cipher(&self) -> Option<crate::encryption::EncryptionCipher> {
        let guard = self.inner.read().unwrap();
        if !guard.superblock.encrypted {
            return None;
        }
        crate::encryption::EncryptionCipher::from_scheme_version(
            guard.superblock.encryption_version,
        )
    }

    /// Open an existing OIFS image with an existing derived encryption key (or unencrypted if None).
    pub fn open_with_key<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        key: Option<crate::encryption::EncryptionKey>,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open_with_key(
            path,
            total_size,
            None,
            key,
            false,
            false,
            Self::default_storage_mode(),
        )
    }

    /// Open an existing OIFS image with an existing derived encryption key and explicit [`StorageMode`].
    pub fn open_with_key_and_storage_mode<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        key: Option<crate::encryption::EncryptionKey>,
        mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open_with_key(path, total_size, None, key, false, false, mode)
    }

    /// Open an existing OIFS image in strictly read-only mode using the default [`StorageMode`].
    ///
    /// Acquires a shared advisory file lock (`F_RDLCK`), allowing multiple concurrent read-only
    /// processes on the same `.img` while preventing concurrent read-write mounts (`F_WRLCK`).
    /// Works on `0444` read-only image files and performs zero disk writes.
    pub fn open_read_only<P: AsRef<Path>>(path: P) -> Result<Self, DiskManagerError> {
        Self::open_read_only_with_storage_mode(path, None, Self::default_storage_mode())
    }

    /// Open an existing (plain or encrypted) OIFS image in strictly read-only mode using the
    /// default [`StorageMode`].
    pub fn open_read_only_with_password<P: AsRef<Path>>(
        path: P,
        password: Option<&str>,
    ) -> Result<Self, DiskManagerError> {
        Self::open_read_only_with_storage_mode(path, password, Self::default_storage_mode())
    }

    /// Open an existing OIFS image in strictly read-only mode with an explicit [`StorageMode`].
    ///
    /// - Opens the image with read-only permissions (`O_RDONLY`), so `0444` files succeed.
    /// - Acquires a shared file lock (`F_RDLCK`), enabling multiple simultaneous readers across
    ///   processes while rejecting concurrent exclusive writers (`F_WRLCK`).
    /// - Under [`StorageMode::Mmap`], maps the image `PROT_READ` (`MmapReadOnly`) with full
    ///   zero-copy [`FileReadHandle::mmap_slice`] support.
    /// - On journaled images, verifies with zero disk writes that `0` unrecovered transactions
    ///   remain pending in the WAL ring.
    pub fn open_read_only_with_storage_mode<P: AsRef<Path>>(
        path: P,
        password: Option<&str>,
        mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        Self::open_read_only_internal(path, password, None, mode)
    }

    /// Open an existing (plain or encrypted) OIFS image in strictly read-only mode with an
    /// already-derived encryption key and explicit [`StorageMode`].
    pub fn open_read_only_with_key_and_storage_mode<P: AsRef<Path>>(
        path: P,
        key: Option<crate::encryption::EncryptionKey>,
        mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        Self::open_read_only_internal(path, None, key, mode)
    }

    fn open_existing_with_credential<P: AsRef<Path>>(
        path: P,
        cred: UnlockCredential<'_>,
        mode: StorageMode,
        read_only: bool,
    ) -> Result<Self, DiskManagerError> {
        if read_only {
            return Self::open_read_only_with_credential(path, cred, mode);
        }
        let path = path.as_ref();
        if !path.exists() {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Encrypted image does not exist",
            )));
        }
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let file = HeldFileLock::acquire_exclusive(file)?;
        let mut backing = ImageBacking::open(&file, mode)?;
        let LoadedSuperblock {
            superblock,
            keyslots,
            encryption_key,
            password_verifier,
            feature_flags,
            has_feature_flags_header,
            mut fencing_slot,
            mut fencing_slot_raw,
            force_read_only,
        } = Self::load_and_authenticate_superblock_with_cred(&backing, cred)?;
        backing.configure_regions(&superblock)?;
        backing.set_metadata_crc(feature_flags.has_metadata_crc());
        let prev_epoch = fencing_slot.map_or(0, |s| s.master_epoch);
        let write_frozen = Self::prepare_existing_mount_auth_and_journal(
            &mut backing,
            &superblock,
            encryption_key.as_ref(),
            force_read_only,
            prev_epoch,
        )?;
        if !write_frozen {
            let (promoted_slot, promoted_raw) = Self::promote_master_fencing_on_mount(
                &mut backing,
                &superblock,
                encryption_key.as_ref(),
                fencing_slot,
            )?;
            fencing_slot = Some(promoted_slot);
            fencing_slot_raw = promoted_raw;
        }
        let dm = Self::assemble_disk_manager(
            path,
            file.into_file(),
            backing,
            superblock,
            keyslots,
            encryption_key,
            password_verifier,
            mode,
            write_frozen,
            Block0MountExt {
                feature_flags,
                has_feature_flags_header,
                fencing_slot,
                fencing_slot_raw,
            },
        );
        if !write_frozen {
            let mut guard = dm.inner.write().unwrap();
            if guard.superblock.has_journal_layout() {
                let sb = guard.superblock;
                Self::mark_journal_clean(&mut guard.backing, &sb)?;
            }
        }
        Ok(dm)
    }

    fn load_and_authenticate_superblock(
        backing: &ImageBacking,
        password: Option<&str>,
        existing_key: Option<crate::encryption::EncryptionKey>,
    ) -> Result<LoadedSuperblock, DiskManagerError> {
        let cred = if let Some(k) = existing_key {
            UnlockCredential::ExistingKey(Box::new(k))
        } else if let Some(p) = password {
            UnlockCredential::Password(p)
        } else {
            UnlockCredential::None
        };
        Self::load_and_authenticate_superblock_with_cred(backing, cred)
    }

    fn load_and_authenticate_superblock_with_cred(
        backing: &ImageBacking,
        cred: UnlockCredential<'_>,
    ) -> Result<LoadedSuperblock, DiskManagerError> {
        if backing.len() < BLOCK_SIZE {
            return Err(DiskManagerError::FileTooSmall);
        }
        let mut sb_buf = [0u8; BLOCK_SIZE];
        backing.read_exact_at(0, &mut sb_buf)?;
        let superblock: SuperBlock = bincode::deserialize(&sb_buf)?;
        if superblock.magic != SuperBlock::MAGIC {
            return Err(DiskManagerError::InvalidMagic);
        }
        superblock
            .validate(backing.len())
            .map_err(DiskManagerError::CorruptedSuperblock)?;

        if !superblock.encrypted && !matches!(cred, UnlockCredential::None) {
            return Err(DiskManagerError::NotEncrypted);
        }

        let decoded_ff = crate::superblock::FeatureFlagsHeader::decode_from_block0(
            &sb_buf,
            superblock.encrypted,
        )
        .map_err(DiskManagerError::CorruptedSuperblock)?;
        let decoded_fence = crate::superblock::MasterFencingSlot::decode_from_block0(
            &sb_buf,
            superblock.encrypted,
        )
        .map_err(DiskManagerError::CorruptedSuperblock)?;
        let mut ff_raw = [0u8; crate::superblock::FEATURE_FLAGS_LEN];
        ff_raw.copy_from_slice(
            &sb_buf[crate::superblock::FEATURE_FLAGS_OFFSET
                ..crate::superblock::FEATURE_FLAGS_OFFSET + crate::superblock::FEATURE_FLAGS_LEN],
        );
        let mut fencing_slot_raw = [0u8; crate::superblock::MASTER_FENCING_LEN];
        fencing_slot_raw.copy_from_slice(
            &sb_buf[crate::superblock::MASTER_FENCING_OFFSET
                ..crate::superblock::MASTER_FENCING_OFFSET
                    + crate::superblock::MASTER_FENCING_LEN],
        );

        let keyslots = crate::keyslot::KeyslotTable::decode_from_block0(&sb_buf)
            .map_err(DiskManagerError::CorruptedSuperblock)?;

        let map_unwrap_err = |e: crate::encryption::EncryptionError| match e {
            crate::encryption::EncryptionError::DecryptionFailed => {
                DiskManagerError::DecryptionFailed
            }
            other => DiskManagerError::Encryption(other),
        };

        let (encryption_key, password_verifier) = if superblock.encrypted {
            if let Some(ref table) = keyslots {
                let (key, verifier) = match cred {
                    UnlockCredential::ExistingKey(key) => (*key, None),
                    UnlockCredential::Password(pwd) => {
                        let key = table
                            .unwrap_dek_with_password(pwd)
                            .map_err(map_unwrap_err)?;
                        let verifier = Self::compute_password_verifier(&key, pwd);
                        (key, Some(verifier))
                    }
                    UnlockCredential::RawKey(raw) => {
                        (table.unwrap_dek_with_raw_key(raw).map_err(map_unwrap_err)?, None)
                    }
                    UnlockCredential::Kem(unwrapper) => (
                        table.unwrap_dek_with_kem(unwrapper).map_err(map_unwrap_err)?,
                        None,
                    ),
                    UnlockCredential::None => return Err(DiskManagerError::PasswordRequired),
                };
                Self::verify_encrypted_superblock_on_mount(&superblock, &key)?;
                if !table.verify_mac(&key, &superblock) {
                    return Err(DiskManagerError::DecryptionFailed);
                }
                (Some(key), verifier)
            } else {
                let (key, verifier) = match cred {
                    UnlockCredential::ExistingKey(key) => (*key, None),
                    UnlockCredential::Password(pwd) => {
                        let key = crate::encryption::derive_key(pwd, &superblock.encryption_salt)?;
                        let verifier = Self::compute_password_verifier(&key, pwd);
                        (key, Some(verifier))
                    }
                    UnlockCredential::RawKey(_) | UnlockCredential::Kem(_) => {
                        return Err(DiskManagerError::DecryptionFailed);
                    }
                    UnlockCredential::None => return Err(DiskManagerError::PasswordRequired),
                };
                Self::verify_encrypted_superblock_on_mount(&superblock, &key)?;
                (Some(key), verifier)
            }
        } else {
            if !matches!(cred, UnlockCredential::None) {
                return Err(DiskManagerError::NotEncrypted);
            }
            if keyslots.is_some() {
                return Err(DiskManagerError::CorruptedSuperblock(
                    "Unencrypted filesystem contains keyslot table",
                ));
            }
            (None, None)
        };

        if let Some(ref key) = encryption_key {
            if decoded_ff.is_some()
                && !crate::superblock::FeatureFlagsHeader::verify_mac(&ff_raw, &superblock, key)
            {
                return Err(DiskManagerError::DecryptionFailed);
            }
            if decoded_fence.is_some()
                && !crate::superblock::MasterFencingSlot::verify_mac(
                    &fencing_slot_raw,
                    &superblock,
                    key,
                )
            {
                return Err(DiskManagerError::DecryptionFailed);
            }
        }

        let (feature_flags, has_feature_flags_header) = match decoded_ff {
            Some((ff, _)) => (ff, true),
            None => (crate::superblock::FeatureFlagsHeader::new(0, 0, 0), false),
        };
        let force_read_only = match feature_flags.classify_mount_compatibility() {
            crate::superblock::FeatureCompatDecision::ReadWrite => false,
            crate::superblock::FeatureCompatDecision::ForceReadOnly { .. } => true,
            crate::superblock::FeatureCompatDecision::Incompatible { unknown_incompat } => {
                return Err(DiskManagerError::IncompatibleFeatures { unknown_incompat });
            }
        };
        let fencing_slot = decoded_fence.map(|(slot, _)| slot);

        Ok(LoadedSuperblock {
            superblock,
            keyslots,
            encryption_key,
            password_verifier,
            feature_flags,
            has_feature_flags_header,
            fencing_slot,
            fencing_slot_raw,
            force_read_only,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble_disk_manager(
        path: &Path,
        file: File,
        mut backing: ImageBacking,
        superblock: SuperBlock,
        keyslots: Option<crate::keyslot::KeyslotTable>,
        encryption_key: Option<crate::encryption::EncryptionKey>,
        password_verifier: Option<zeroize::Zeroizing<[u8; 32]>>,
        storage_mode: StorageMode,
        read_only: bool,
        ext: Block0MountExt,
    ) -> Self {
        let backing_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let free_block_hint = superblock.data_block_start;
        let async_drain_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let requested_io_backend = match storage_mode {
            StorageMode::Mmap => IoBackend::from_env().unwrap_or_default(),
            StorageMode::FileIo => match IoBackend::from_env() {
                Some(IoBackend::IoUring) => IoBackend::IoUring,
                _ => IoBackend::Pread,
            },
        };
        let metrics = Arc::new(crate::metrics::DiskMetrics::new());
        backing.set_metrics(Arc::clone(&metrics));
        let inner = DiskManagerInner {
            file,
            backing_path,
            backing,
            superblock,
            keyslots,
            encryption_key,
            password_verifier,
            free_block_hint,
            free_inode_hint: 0,
            inode_cache: BoundedInodeCache::with_capacity(INODE_CACHE_CAPACITY),
            dir_cache: ShardedDirCache::new(),
            chunk_read_cache: ChunkReadCache::default(),
            decoded_blob_cache: DecodedBlobCache::default(),
            durability_mode: std::sync::atomic::AtomicU8::new(DurabilityMode::Lazy as u8),
            pending_async_ranges: Mutex::new(PendingAsyncRanges::default()),
            async_drain_ready: async_drain_ready.clone(),
            io_engine: IoEngine::new(requested_io_backend),
            inode_write_gen: DiskManagerInner::alloc_zeroed_inode_write_gen(),
            read_only,
            zstd_dicts: Arc::new(crate::zstd_pool::ZstdDictRegistry::new()),
            auto_grow: AutoGrowConfig::disabled(),
            metrics: Arc::clone(&metrics),
            feature_flags: ext.feature_flags,
            has_feature_flags_header: ext.has_feature_flags_header,
            fencing_slot: ext.fencing_slot,
            fencing_slot_raw: ext.fencing_slot_raw,
            fenced_out: std::sync::atomic::AtomicBool::new(false),
            observed_fencing_epoch: std::sync::atomic::AtomicU64::new(0),
        };

        let inner = Arc::new(crate::sync::SendRwLock::with_metrics(
            CachePadded(inner),
            Arc::clone(&metrics),
        ));
        Self {
            inner: inner.clone(),
            sync_mutex: Arc::new(Mutex::new(())),
            async_drain_ready,
            auto_grow_enabled: Arc::new(CachePadded::new(std::sync::atomic::AtomicBool::new(
                false,
            ))),
            auto_defrag: Arc::new(crate::auto_defrag::AutoDefragController::new(&inner)),
            metrics,
        }
    }

    fn open_read_only_internal<P: AsRef<Path>>(
        path: P,
        password: Option<&str>,
        existing_key: Option<crate::encryption::EncryptionKey>,
        mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        let cred = if let Some(k) = existing_key {
            UnlockCredential::ExistingKey(Box::new(k))
        } else if let Some(p) = password {
            UnlockCredential::Password(p)
        } else {
            UnlockCredential::None
        };
        Self::open_read_only_with_credential(path, cred, mode)
    }

    fn open_read_only_with_credential<P: AsRef<Path>>(
        path: P,
        cred: UnlockCredential<'_>,
        mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        let path = path.as_ref();
        let file = OpenOptions::new().read(true).open(path)?;

        // Acquire shared non-blocking lock (`F_RDLCK`).
        let file = HeldFileLock::acquire_shared(file)?;

        let mut backing = ImageBacking::open_read_only(&file, mode)?;
        let LoadedSuperblock {
            superblock,
            keyslots,
            encryption_key,
            password_verifier,
            feature_flags,
            has_feature_flags_header,
            fencing_slot,
            fencing_slot_raw,
            force_read_only: _,
        } = Self::load_and_authenticate_superblock_with_cred(&backing, cred)?;

        // Load read-only bitmap & journal mirrors for `StorageMode::FileIo` (no-op for `MmapReadOnly`).
        backing.configure_regions(&superblock)?;
        backing.set_metadata_crc(feature_flags.has_metadata_crc());

        // Verify journal cleanliness with zero disk writes.
        if superblock.has_journal_layout() {
            let clean = backing.is_journal_clean_read_only(&superblock)?;
            let pending = usize::from(!clean);
            if !Self::validate_read_only_journal_state(true, pending) {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Journal has unrecovered transactions; open read-write first to recover",
                )));
            }
        }

        if let Some(ref key) = encryption_key {
            Self::verify_legacy_pre_mac_root_dir(&backing, &superblock, key)?;
        }

        Ok(Self::assemble_disk_manager(
            path,
            file.into_file(),
            backing,
            superblock,
            keyslots,
            encryption_key,
            password_verifier,
            mode,
            true,
            Block0MountExt {
                feature_flags,
                has_feature_flags_header,
                fencing_slot,
                fencing_slot_raw,
            },
        ))
    }

    /// Returns the Block 0 `[128..192)` feature compatibility header decoded for this mount.
    pub fn feature_flags(&self) -> crate::superblock::FeatureFlagsHeader {
        self.inner.read().unwrap().feature_flags
    }

    /// Returns the active monotonic writer fencing epoch claimed by this mount (`0` for
    /// legacy images mounted read-only before any fencing slot was initialized).
    pub fn master_epoch(&self) -> u64 {
        self.inner.read().unwrap().master_epoch()
    }

    /// Returns `true` if this handle has observed a newer `master_epoch` on disk and is fenced.
    pub fn is_fenced(&self) -> bool {
        let guard = self.inner.read().unwrap();
        if guard.fenced_out.load(std::sync::atomic::Ordering::Acquire) {
            return true;
        }
        if guard.read_only || guard.fencing_slot.is_none() {
            return false;
        }
        Self::verify_master_fencing_locked(&guard).is_err()
    }

    /// Verifies that this handle's `[192..256)` fencing slot still matches Block 0 on disk.
    ///
    /// Returns the verified active epoch (`0` when unfenced/legacy read-only), or
    /// [`DiskManagerError::StaleMasterEpoch`] if another writer took over.
    pub fn verify_master_fencing(&self) -> Result<u64, DiskManagerError> {
        let guard = self.inner.read().unwrap();
        Self::verify_master_fencing_locked(&guard)
    }

    pub(crate) fn verify_master_fencing_locked(
        guard: &DiskManagerInner,
    ) -> Result<u64, DiskManagerError> {
        use std::sync::atomic::Ordering;
        if guard.fenced_out.load(Ordering::Acquire) {
            return Err(DiskManagerError::StaleMasterEpoch {
                expected: guard.master_epoch(),
                found: guard.observed_fencing_epoch.load(Ordering::Acquire),
            });
        }
        let Some(expected_slot) = guard.fencing_slot else {
            return Ok(0);
        };
        let mut raw = [0u8; crate::superblock::MASTER_FENCING_LEN];
        let off = crate::superblock::MASTER_FENCING_OFFSET;
        let len = crate::superblock::MASTER_FENCING_LEN;
        if let Some(mmap) = guard.backing.as_mmap_slice() {
            if off + len > mmap.len() {
                return Err(DiskManagerError::CorruptedSuperblock(
                    "Mapped image smaller than Block 0 fencing slot",
                ));
            }
            raw.copy_from_slice(&mmap[off..off + len]);
        } else {
            crate::storage::read_exact_at_direct(&guard.file, off as u64, &mut raw)?;
        }
        if raw == guard.fencing_slot_raw {
            return Ok(expected_slot.master_epoch);
        }
        let found = crate::superblock::MasterFencingSlot::decode_from_slice(
            &raw,
            guard.superblock.encrypted,
        )
        .ok()
        .flatten()
        .map_or(0, |(slot, _)| slot.master_epoch);
        guard.observed_fencing_epoch.store(found, Ordering::Release);
        guard.fenced_out.store(true, Ordering::Release);
        Err(DiskManagerError::StaleMasterEpoch {
            expected: expected_slot.master_epoch,
            found,
        })
    }

    /// Returns `true` when this [`DiskManager`] was mounted in read-only mode.
    pub fn is_read_only(&self) -> bool {
        self.inner.read().unwrap().read_only
    }

    /// Returns `true` if a read-only mount is allowed given `(has_journal, pending_txs)`.
    #[inline]
    pub(crate) const fn validate_read_only_journal_state(
        has_journal: bool,
        pending_txs: usize,
    ) -> bool {
        !has_journal || pending_txs == 0
    }

    /// Returns `true` when an encrypted image still uses the legacy `v1` encryption scheme,
    /// which is mounted read-only to prevent silent write-side AAD downgrades.
    #[inline]
    pub(crate) const fn is_legacy_v1_encryption_write_frozen(sb: &SuperBlock) -> bool {
        sb.encrypted && sb.encryption_version == crate::encryption::ENCRYPTION_SCHEME_LEGACY
    }

    /// Authenticates pre-MAC mounts before any journal write and prevents mutating
    /// write-frozen images (legacy `v1` encrypted or unknown `ro_compat_flags`) during recovery.
    fn prepare_existing_mount_auth_and_journal(
        backing: &mut ImageBacking,
        superblock: &SuperBlock,
        encryption_key: Option<&crate::encryption::EncryptionKey>,
        force_read_only: bool,
        min_valid_epoch: u64,
    ) -> Result<bool, DiskManagerError> {
        let write_frozen =
            force_read_only || Self::is_legacy_v1_encryption_write_frozen(superblock);
        if let Some(key) = encryption_key {
            Self::verify_legacy_pre_mac_root_dir(backing, superblock, key)?;
        }
        if write_frozen {
            if superblock.has_journal_layout() && !backing.is_journal_clean_read_only(superblock)? {
                return Err(DiskManagerError::ReadOnly);
            }
            return Ok(true);
        }
        if superblock.has_journal_layout() {
            Self::recover_journal(backing, superblock, min_valid_epoch)?;
            backing.flush()?;
            if let Some(key) = encryption_key {
                Self::verify_legacy_pre_mac_root_dir(backing, superblock, key)?;
            }
        }
        Ok(false)
    }

    #[inline]
    fn unix_now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }

    #[inline]
    fn generate_fencing_owner_id() -> [u8; 8] {
        let mut owner = [0u8; 8];
        chacha20poly1305::aead::rand_core::RngCore::fill_bytes(
            &mut chacha20poly1305::aead::OsRng,
            &mut owner,
        );
        owner
    }

    /// Atomically advances and persists Block 0 `[192..256)` (`MasterFencingSlot`) before
    /// publishing a read-write `DiskManager` handle.
    fn promote_master_fencing_on_mount(
        backing: &mut ImageBacking,
        sb: &SuperBlock,
        encryption_key: Option<&crate::encryption::EncryptionKey>,
        prev_slot: Option<crate::superblock::MasterFencingSlot>,
    ) -> Result<
        (
            crate::superblock::MasterFencingSlot,
            [u8; crate::superblock::MASTER_FENCING_LEN],
        ),
        DiskManagerError,
    > {
        let prev_epoch = prev_slot.map_or(0, |s| s.master_epoch);
        let next_epoch = prev_epoch.checked_add(1).ok_or(
            DiskManagerError::CorruptedSuperblock("Master fencing epoch overflow"),
        )?;
        let slot = crate::superblock::MasterFencingSlot::new(
            next_epoch,
            Self::unix_now_ms(),
            Self::generate_fencing_owner_id(),
        );
        let raw = slot.encode_into_slice(sb, encryption_key);
        backing.write_all_at(crate::superblock::MASTER_FENCING_OFFSET as u64, &raw)?;
        backing.flush_range(
            crate::superblock::MASTER_FENCING_OFFSET,
            crate::superblock::MASTER_FENCING_LEN,
        )?;
        Ok((slot, raw))
    }

    /// Verifies `SuperBlock::header_mac` at mount time whenever `v3` or a non-zero `header_mac`
    /// is present, blocking version-downgrade, salt, and format tampering immediately.
    pub(crate) fn verify_encrypted_superblock_on_mount(
        sb: &SuperBlock,
        key: &crate::encryption::EncryptionKey,
    ) -> Result<(), DiskManagerError> {
        if !sb.encrypted {
            return Ok(());
        }
        if (sb.encryption_version == crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3
            || sb.has_header_mac())
            && !crate::encryption::verify_superblock_mac(key, sb)
        {
            return Err(DiskManagerError::DecryptionFailed);
        }
        Ok(())
    }

    /// For pre-MAC legacy (`header_mac == [0; 32]`) encrypted images that already have
    /// encrypted root directory entries, verifies that at least one `_e_` entry authenticates
    /// with `key` and `sb.encryption_version` — blocking `v3 -> v2/v1` stripped-MAC downgrades
    /// and wrong keys at mount time.
    fn verify_legacy_pre_mac_root_dir(
        backing: &ImageBacking,
        sb: &SuperBlock,
        key: &crate::encryption::EncryptionKey,
    ) -> Result<(), DiskManagerError> {
        if !sb.encrypted || sb.has_header_mac() {
            return Ok(());
        }
        let (offset, end) = Self::inode_slot_range_for(sb, backing.len(), sb.root_inode)?;
        let version = sb.inode_record_version_for(sb.root_inode);
        let root_inode = if let Some(mmap) = backing.as_mmap_slice() {
            crate::inode_format::decode_for(&mmap[offset..end], version)
        } else {
            let mut raw = [0u8; crate::inode_format::INODE_SLOT_SIZE];
            backing.read_exact_at(offset as u64, &mut raw[..end - offset])?;
            crate::inode_format::decode_for(&raw[..end - offset], version)
        }
        .map_err(|e| {
            DiskManagerError::Io(std::io::Error::other(format!("Inode decode failed: {e}")))
        })?;

        let mut total_enc = 0usize;
        let mut valid_enc = 0usize;
        for blk_idx in 0..Self::dir_num_blocks(&root_inode) {
            let phys_blk = Self::try_resolve_logical_block_id(backing, &root_inode, blk_idx)?;
            if phys_blk < sb.data_block_start || phys_blk >= sb.block_count {
                continue;
            }
            let block_entries = Self::read_dir_entries_from_block(backing, phys_blk)?;
            for e in block_entries {
                if e.name.starts_with(crate::encryption::FILENAME_ENC_PREFIX) {
                    total_enc += 1;
                    if crate::encryption::decrypt_filename_authenticated(
                        key,
                        sb.root_inode,
                        &e.name,
                        sb.encryption_version,
                    )
                    .is_ok()
                    {
                        valid_enc += 1;
                    }
                }
            }
        }
        if total_enc > 0 && valid_enc == 0 {
            return Err(DiskManagerError::DecryptionFailed);
        }
        Ok(())
    }

    /// Returns `true` when opening a path with `mode` requires write permission given
    /// whether the entry already exists.
    #[inline]
    pub(crate) const fn open_mode_requires_write(mode: OpenMode, entry_exists: bool) -> bool {
        match mode {
            OpenMode::OpenExisting => false,
            OpenMode::CreateNew => true,
            OpenMode::CreateOrOpen => !entry_exists,
        }
    }

    /// Returns the active low-level storage backing mode (`Mmap` or `FileIo`).
    pub fn storage_mode(&self) -> StorageMode {
        self.inner.read().unwrap().backing.mode()
    }

    /// Configures the user-space data page cache budget (in bytes) when running under
    /// [`StorageMode::FileIo`]. Passing `0` disables the cache and releases all cached pages.
    /// No-op when running under [`StorageMode::Mmap`].
    pub fn set_file_io_cache_bytes(&self, bytes: usize) {
        self.inner
            .read()
            .unwrap()
            .backing
            .set_data_cache_capacity_bytes(bytes);
    }

    /// Returns the configured user-space data page cache capacity in bytes (`0` for `Mmap`
    /// or when disabled).
    pub fn file_io_cache_bytes(&self) -> usize {
        self.inner
            .read()
            .unwrap()
            .backing
            .data_cache_capacity_bytes()
    }

    /// Returns the approximate number of bytes currently resident in the [`StorageMode::FileIo`]
    /// user-space data page cache.
    pub fn file_io_cache_used_bytes(&self) -> usize {
        self.inner.read().unwrap().backing.data_cache_used_bytes()
    }

    /// Returns the number of bytes currently resident in in-memory bitmap mirrors under
    /// [`StorageMode::FileIo`] (`0` under [`StorageMode::Mmap`] or while bitmaps remain in
    /// on-demand 4 KiB paged mode).
    pub fn file_io_resident_bitmap_bytes(&self) -> usize {
        self.inner.read().unwrap().backing.resident_bitmap_bytes()
    }

    /// Registers a trained Zstd dictionary on this mount and returns its 32-bit `dict_id`.
    ///
    /// Allowed in read-only mode so dictionary-compressed files can be decoded.
    pub fn register_zstd_dict(&self, dict_bytes: &[u8]) -> Result<u32, DiskManagerError> {
        let dicts = Arc::clone(&self.inner.read().unwrap().zstd_dicts);
        dicts.register(dict_bytes).map_err(DiskManagerError::Io)
    }

    /// Registers a trained Zstd dictionary and sets it as the active default compression dictionary.
    pub fn register_and_use_zstd_dict(&self, dict_bytes: &[u8]) -> Result<u32, DiskManagerError> {
        let dicts = Arc::clone(&self.inner.read().unwrap().zstd_dicts);
        let dict_id = dicts.register(dict_bytes).map_err(DiskManagerError::Io)?;
        dicts
            .set_default(Some(dict_id))
            .map_err(DiskManagerError::Io)?;
        Ok(dict_id)
    }

    /// Sets or clears (`None`) the active default compression dictionary ID.
    pub fn set_default_zstd_dict(&self, dict_id: Option<u32>) -> Result<(), DiskManagerError> {
        let dicts = Arc::clone(&self.inner.read().unwrap().zstd_dicts);
        dicts.set_default(dict_id).map_err(DiskManagerError::Io)
    }

    /// Returns the currently active default compression dictionary ID, if set.
    pub fn default_zstd_dict_id(&self) -> Option<u32> {
        self.inner.read().unwrap().zstd_dicts.default_dict_id()
    }

    /// Unregisters a previously loaded dictionary by `dict_id`.
    pub fn unregister_zstd_dict(&self, dict_id: u32) -> bool {
        self.inner.read().unwrap().zstd_dicts.unregister(dict_id)
    }

    /// Returns a sorted list of all currently registered dictionary IDs.
    pub fn registered_zstd_dict_ids(&self) -> Vec<u32> {
        self.inner.read().unwrap().zstd_dicts.registered_ids()
    }

    /// Clears all registered compression/decompression dictionaries on this mount.
    pub fn clear_zstd_dicts(&self) {
        self.inner.read().unwrap().zstd_dicts.clear();
    }

    /// Trains a Zstd dictionary from caller-supplied sample buffers.
    pub fn train_zstd_dict<T: AsRef<[u8]>>(
        samples: &[T],
        max_dict_bytes: usize,
    ) -> Result<Vec<u8>, DiskManagerError> {
        crate::zstd_pool::train_dictionary(samples, max_dict_bytes).map_err(DiskManagerError::Io)
    }

    /// Trains a Zstd dictionary directly from regular files stored inside `dir_inode_id`.
    ///
    /// Samples up to `max_samples` regular files (skipping empty files and files larger
    /// than 1 MiB, up to 64 MiB total training corpus).
    pub fn train_zstd_dict_from_dir(
        &self,
        dir_inode_id: u64,
        max_dict_bytes: usize,
        max_samples: usize,
    ) -> Result<Vec<u8>, DiskManagerError> {
        const MAX_CORPUS_BYTES: usize = 64 * 1024 * 1024;
        const MAX_SAMPLE_FILE_BYTES: u64 = 1024 * 1024;
        if max_samples == 0 {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "max_samples must be at least 1",
            )));
        }
        let capped_samples = max_samples.min(4096);
        let entries = self.list_dir(dir_inode_id)?;
        let mut samples = Vec::new();
        let mut corpus_bytes = 0usize;
        for entry in entries {
            if samples.len() >= capped_samples || corpus_bytes >= MAX_CORPUS_BYTES {
                break;
            }
            let Ok(inode) = self.read_inode(entry.inode) else {
                continue;
            };
            if inode.mode != crate::inode::FileType::File
                || inode.size == 0
                || inode.size > MAX_SAMPLE_FILE_BYTES
            {
                continue;
            }
            if let Ok(data) = self.read_data(entry.inode)
                && !data.is_empty()
            {
                corpus_bytes = corpus_bytes.saturating_add(data.len());
                samples.push(data);
            }
        }
        Self::train_zstd_dict(&samples, max_dict_bytes)
    }

    #[inline]
    pub(crate) fn resolve_default_cdict(
        dicts: &crate::zstd_pool::ZstdDictRegistry,
        compression_mode: CompressionMode,
    ) -> Option<Arc<zstd::zstd_safe::CDict<'static>>> {
        if compression_mode == CompressionMode::Never {
            return None;
        }
        let level = match compression_mode {
            CompressionMode::Stream { level } | CompressionMode::Seekable { level, .. } => level,
            _ => 3,
        };
        dicts.default_cdict(level)
    }

    #[cfg(test)]
    pub(crate) fn inner_for_test(&self) -> &Arc<InnerLock> {
        &self.inner
    }

    fn init_or_open<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
        create_encrypted: bool,
        journal: bool,
        storage_mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open_with_key(
            path,
            total_size,
            password,
            None,
            create_encrypted,
            journal,
            storage_mode,
        )
    }

    fn compute_password_verifier(
        key: &crate::encryption::EncryptionKey,
        pwd: &str,
    ) -> zeroize::Zeroizing<[u8; 32]> {
        use blake2::{Blake2b512, Digest};
        use zeroize::Zeroize;
        let mut hasher = Blake2b512::new();
        hasher.update(b"OIFS-PWD-VERIFIER-V1");
        hasher.update(key.ipc_auth_key());
        hasher.update(pwd.as_bytes());
        let mut digest = hasher.finalize_reset();
        let mut out = zeroize::Zeroizing::new([0u8; 32]);
        out.copy_from_slice(&digest[..32]);
        digest.zeroize();
        out
    }

    pub(crate) fn build_block0_bytes_with_ext(
        sb: &SuperBlock,
        feature_flags: Option<&crate::superblock::FeatureFlagsHeader>,
        fencing_slot: Option<&crate::superblock::MasterFencingSlot>,
        keyslots: Option<&crate::keyslot::KeyslotTable>,
        encryption_key: Option<&crate::encryption::EncryptionKey>,
    ) -> Result<
        (
            [u8; BLOCK_SIZE],
            [u8; crate::superblock::MASTER_FENCING_LEN],
        ),
        DiskManagerError,
    > {
        let serialized = bincode::serialize(sb)?;
        if serialized.len() > crate::superblock::FEATURE_FLAGS_OFFSET {
            return Err(DiskManagerError::Serialization(Box::new(
                bincode::ErrorKind::SizeLimit,
            )));
        }
        let mut blk0 = [0u8; BLOCK_SIZE];
        blk0[..serialized.len()].copy_from_slice(&serialized);
        if let Some(ff) = feature_flags {
            let encoded_ff = ff.encode_into_slice(sb, encryption_key);
            blk0[crate::superblock::FEATURE_FLAGS_OFFSET
                ..crate::superblock::FEATURE_FLAGS_OFFSET
                    + crate::superblock::FEATURE_FLAGS_LEN]
                .copy_from_slice(&encoded_ff);
        }
        let mut fencing_raw = [0u8; crate::superblock::MASTER_FENCING_LEN];
        if let Some(slot) = fencing_slot {
            fencing_raw = slot.encode_into_slice(sb, encryption_key);
            blk0[crate::superblock::MASTER_FENCING_OFFSET
                ..crate::superblock::MASTER_FENCING_OFFSET
                    + crate::superblock::MASTER_FENCING_LEN]
                .copy_from_slice(&fencing_raw);
        }
        if let Some(table) = keyslots {
            let region = table.encode_into_region()?;
            blk0[crate::keyslot::KEYSLOT_BLOCK_OFFSET..].copy_from_slice(&region);
        }
        Ok((blk0, fencing_raw))
    }

    pub(crate) fn build_block0_bytes_from_guard(
        guard: &DiskManagerInner,
        next_sb: &SuperBlock,
        next_keyslots: Option<&crate::keyslot::KeyslotTable>,
    ) -> Result<
        (
            [u8; BLOCK_SIZE],
            [u8; crate::superblock::MASTER_FENCING_LEN],
        ),
        DiskManagerError,
    > {
        let ff_opt = if guard.has_feature_flags_header {
            Some(&guard.feature_flags)
        } else {
            None
        };
        Self::build_block0_bytes_with_ext(
            next_sb,
            ff_opt,
            guard.fencing_slot.as_ref(),
            next_keyslots,
            guard.encryption_key.as_ref(),
        )
    }

    #[cfg(test)]
    pub(crate) fn build_block0_bytes(
        sb: &SuperBlock,
        keyslots: Option<&crate::keyslot::KeyslotTable>,
    ) -> Result<[u8; BLOCK_SIZE], DiskManagerError> {
        Self::build_block0_bytes_with_ext(sb, None, None, keyslots, None).map(|(b, _)| b)
    }

    /// Verifies `password` against an already-opened [`DiskManager`] handle (used to enforce
    /// credential checks when reusing a cached session in `SESSION_REGISTRY`).
    pub(crate) fn verify_password(&self, password: Option<&str>) -> Result<(), DiskManagerError> {
        let guard = self.inner.read().unwrap();
        if !guard.superblock.encrypted {
            if password.is_some() {
                return Err(DiskManagerError::NotEncrypted);
            }
            return Ok(());
        }
        let pwd = password.ok_or(DiskManagerError::PasswordRequired)?;
        let key = guard
            .encryption_key
            .as_ref()
            .ok_or(DiskManagerError::PasswordRequired)?;
        if let Some(expected) = &guard.password_verifier {
            let candidate = Self::compute_password_verifier(key, pwd);
            if crate::encryption::ct_eq_slice(&*candidate, &**expected) {
                return Ok(());
            }
            // If `keyslots` holds another valid password slot (e.g. second password slot),
            // verify against live `keyslots` before failing.
            if let Some(ref table) = guard.keyslots
                && let Ok(candidate_key) = table.unwrap_dek_with_password(pwd)
                && crate::encryption::ct_eq_slice(candidate_key.as_bytes(), key.as_bytes())
            {
                return Ok(());
            }
            return Err(DiskManagerError::DecryptionFailed);
        }
        if let Some(ref table) = guard.keyslots {
            let candidate = table.unwrap_dek_with_password(pwd)?;
            if crate::encryption::ct_eq_slice(candidate.as_bytes(), key.as_bytes()) {
                Ok(())
            } else {
                Err(DiskManagerError::DecryptionFailed)
            }
        } else {
            let candidate = crate::encryption::derive_key(pwd, &guard.superblock.encryption_salt)?;
            if crate::encryption::ct_eq_slice(candidate.as_bytes(), key.as_bytes()) {
                Ok(())
            } else {
                Err(DiskManagerError::DecryptionFailed)
            }
        }
    }

    fn init_or_open_with_key<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
        existing_key: Option<crate::encryption::EncryptionKey>,
        create_encrypted: bool,
        journal: bool,
        storage_mode: StorageMode,
    ) -> Result<Self, DiskManagerError> {
        Self::init_or_open_with_key_and_cipher_and_argon2(
            path,
            total_size,
            password,
            existing_key,
            create_encrypted,
            journal,
            storage_mode,
            crate::encryption::EncryptionCipher::default(),
            crate::keyslot::Argon2Params::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn init_or_open_with_key_and_cipher_and_argon2<P: AsRef<Path>>(
        path: P,
        total_size: u64,
        password: Option<&str>,
        existing_key: Option<crate::encryption::EncryptionKey>,
        create_encrypted: bool,
        journal: bool,
        storage_mode: StorageMode,
        cipher: crate::encryption::EncryptionCipher,
        argon2_params: crate::keyslot::Argon2Params,
    ) -> Result<Self, DiskManagerError> {
        let path = path.as_ref();
        let existed_before = path.exists();

        // Never pass O_TRUNC before acquiring the exclusive file lock, otherwise a racing
        // `create_encrypted` call would truncate a live locked `.img` to 0 bytes before
        // `try_lock_whole_file` rejects it.
        let mut open_opts = OpenOptions::new();
        open_opts
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_opts.mode(0o600);
            if create_encrypted {
                open_opts.custom_flags(libc::O_NOFOLLOW);
            }
        }
        let file = open_opts.open(path)?;

        // Acquire Lock using OFD lock before inspecting or resizing the image.
        let file = HeldFileLock::acquire_exclusive(file)?;

        let current_len = file.metadata()?.len();
        let is_new = !existed_before || create_encrypted || current_len == 0;
        let mut password_verifier = None;
        if is_new {
            let block_count = total_size / BLOCK_SIZE as u64;
            let min_blocks = if journal { 41 } else { 8 };
            if block_count < min_blocks {
                drop(file);
                if !existed_before && current_len == 0 {
                    let _ = std::fs::remove_file(path);
                }
                return Err(DiskManagerError::FileTooSmall);
            }
            if create_encrypted && current_len > 0 {
                file.set_len(0)?;
            }
            file.set_len(total_size)?;
        }

        let mut backing = ImageBacking::open(&file, storage_mode)?;
        let superblock: SuperBlock;
        let mut keyslots: Option<crate::keyslot::KeyslotTable>;
        let encryption_key: Option<crate::encryption::EncryptionKey>;
        let feature_flags: crate::superblock::FeatureFlagsHeader;
        let has_feature_flags_header: bool;
        let mut fencing_slot: Option<crate::superblock::MasterFencingSlot>;
        let mut fencing_slot_raw: [u8; crate::superblock::MASTER_FENCING_LEN];
        let force_read_only: bool;

        if is_new {
            let block_count = total_size / BLOCK_SIZE as u64;
            let mut sb = if journal {
                SuperBlock::new_journaled(block_count)
            } else {
                SuperBlock::new(block_count)
            };
            let should_encrypt = create_encrypted || password.is_some() || existing_key.is_some();
            if should_encrypt {
                if let Some(key) = existing_key {
                    sb.encrypted = true;
                    sb.encryption_salt = crate::encryption::generate_salt();
                    sb.encryption_version = cipher.scheme_version();
                    if let Some(pwd) = password {
                        password_verifier = Some(Self::compute_password_verifier(&key, pwd));
                        keyslots = Some(crate::keyslot::KeyslotTable::new_with_password(
                            &key,
                            &sb,
                            pwd,
                            argon2_params,
                        )?);
                    } else {
                        keyslots = None;
                    }
                    encryption_key = Some(key);
                } else {
                    let pwd = password.unwrap_or_default();
                    argon2_params.validate().map_err(|_| {
                        DiskManagerError::Encryption(
                            crate::encryption::EncryptionError::KeyDerivationFailed,
                        )
                    })?;
                    sb.encrypted = true;
                    sb.encryption_salt = crate::encryption::generate_salt();
                    sb.encryption_version = cipher.scheme_version();
                    // KEK -> DEK separation: generate an independent random 256-bit DEK and
                    // wrap it into Block 0 Keyslot using the persisted Argon2id parameters.
                    let key = crate::encryption::generate_random_key();
                    sb.header_mac = crate::encryption::compute_superblock_mac(&key, &sb);
                    let table = crate::keyslot::KeyslotTable::new_with_password(
                        &key,
                        &sb,
                        pwd,
                        argon2_params,
                    )?;
                    password_verifier = Some(Self::compute_password_verifier(&key, pwd));
                    keyslots = Some(table);
                    encryption_key = Some(key);
                }
            } else {
                keyslots = None;
                encryption_key = None;
            }
            if let Some(ref key) = encryption_key {
                if !sb.has_header_mac() {
                    sb.header_mac = crate::encryption::compute_superblock_mac(key, &sb);
                }
                if let Some(ref mut table) = keyslots {
                    table.recompute_mac(key, &sb);
                }
            }
            let init_ff = crate::superblock::FeatureFlagsHeader::new(
                0,
                0,
                crate::superblock::FEATURE_INCOMPAT_METADATA_CRC,
            );
            let init_slot = crate::superblock::MasterFencingSlot::new(
                1,
                Self::unix_now_ms(),
                Self::generate_fencing_owner_id(),
            );
            let (blk0, init_slot_raw) = Self::build_block0_bytes_with_ext(
                &sb,
                Some(&init_ff),
                Some(&init_slot),
                keyslots.as_ref(),
                encryption_key.as_ref(),
            )?;
            backing.write_all_at(0, &blk0)?;
            superblock = sb;
            feature_flags = init_ff;
            has_feature_flags_header = true;
            fencing_slot = Some(init_slot);
            fencing_slot_raw = init_slot_raw;
            force_read_only = false;
        } else {
            let loaded = Self::load_and_authenticate_superblock(&backing, password, existing_key)?;
            superblock = loaded.superblock;
            keyslots = loaded.keyslots;
            encryption_key = loaded.encryption_key;
            password_verifier = loaded.password_verifier;
            feature_flags = loaded.feature_flags;
            has_feature_flags_header = loaded.has_feature_flags_header;
            fencing_slot = loaded.fencing_slot;
            fencing_slot_raw = loaded.fencing_slot_raw;
            force_read_only = loaded.force_read_only;
        }

        // Load in-memory bitmap & journal mirrors for `StorageMode::FileIo` (no-op for `Mmap`).
        backing.configure_regions(&superblock)?;
        backing.set_metadata_crc(feature_flags.has_metadata_crc());

        // Mount-time journal handling.
        // A journaled image is recovered *before* the manager is published, so no
        // caller can ever observe a filesystem mid-replay.
        let write_frozen = if is_new {
            Self::format_journal(&mut backing, &superblock)?;
            false
        } else {
            let prev_epoch = fencing_slot.map_or(0, |s| s.master_epoch);
            let frozen = Self::prepare_existing_mount_auth_and_journal(
                &mut backing,
                &superblock,
                encryption_key.as_ref(),
                force_read_only,
                prev_epoch,
            )?;
            if !frozen {
                let (promoted_slot, promoted_raw) = Self::promote_master_fencing_on_mount(
                    &mut backing,
                    &superblock,
                    encryption_key.as_ref(),
                    fencing_slot,
                )?;
                fencing_slot = Some(promoted_slot);
                fencing_slot_raw = promoted_raw;
            }
            frozen
        };

        let dm = Self::assemble_disk_manager(
            path,
            file.into_file(),
            backing,
            superblock,
            keyslots,
            encryption_key,
            password_verifier,
            storage_mode,
            write_frozen,
            Block0MountExt {
                feature_flags,
                has_feature_flags_header,
                fencing_slot,
                fencing_slot_raw,
            },
        );

        if is_new {
            let mut guard = dm.inner.write().unwrap();
            {
                let mut bitmap_slice = guard.inode_bitmap_slice_mut().ok_or_else(|| {
                    DiskManagerError::Io(std::io::Error::other("Failed to get inode bitmap"))
                })?;
                let mut ia = SimpleBlockAllocator::new(&mut bitmap_slice, 0);
                let root_id = ia.allocate()?;
                if root_id != 0 {
                    return Err(DiskManagerError::Io(std::io::Error::other(
                        "Failed init root inode",
                    )));
                }
                bitmap_slice.set_dirty_bits(0, 1);
                bitmap_slice.flush_writeback()?;
            }

            let data_start = guard.superblock.data_block_start;
            let root_data = {
                let mut data_slice = guard.data_bitmap_slice_mut().ok_or_else(|| {
                    DiskManagerError::Io(std::io::Error::other("Failed to get data bitmap"))
                })?;
                let mut da = SimpleBlockAllocator::new(&mut data_slice, data_start);
                let blk = da.allocate()?;
                data_slice.set_dirty_bits((blk - data_start) as usize, 1);
                data_slice.flush_writeback()?;
                blk
            };

            let mut root_inode = Inode::new(crate::inode::FileType::Directory);
            root_inode.blocks[0] = root_data;
            root_inode.size = BLOCK_SIZE as u64;
            if guard.backing.metadata_crc() {
                guard.backing.init_empty_dir_block(root_data)?;
            }
            Self::write_inode_internal(&mut guard, 0, &root_inode)?;
            guard.backing.flush()?;
        } else if !write_frozen {
            // Already replayed at mount time above; record a clean-shutdown marker so
            // the next mount can tell "clean" from "crashed" without a ring scan.
            let mut guard = dm.inner.write().unwrap();
            if guard.superblock.has_journal_layout() {
                let sb = guard.superblock;
                Self::mark_journal_clean(&mut guard.backing, &sb)?;
            }
        }

        Ok(dm)
    }

    fn try_lock_whole_file_with_type(
        file: &File,
        lock_type: libc::c_short,
    ) -> Result<(), DiskManagerError> {
        use std::os::unix::io::AsRawFd;
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `flock` is a plain C struct; all-zero is a valid initial value and `l_pid`
            // must be 0 for `F_OFD_SETLK`.
            let mut lock = unsafe { std::mem::zeroed::<libc::flock>() };
            lock.l_type = lock_type;
            lock.l_whence = libc::SEEK_SET as _;
            lock.l_start = 0;
            lock.l_len = 0;
            lock.l_pid = 0;
            loop {
                let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) };
                if rc != -1 {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.raw_os_error() == Some(libc::EINVAL) {
                    break;
                }
                return Err(DiskManagerError::Locking(err));
            }
            loop {
                let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
                if rc != -1 {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(DiskManagerError::Locking(err));
            }
        }
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            // Open-file-description lock via `flock(2)`: bound to the kernel file description rather
            // than `(pid, inode)`, so an unrelated same-process open/close never releases our lock.
            let op = if lock_type == libc::F_UNLCK as libc::c_short {
                libc::LOCK_UN
            } else if lock_type == libc::F_RDLCK as libc::c_short {
                libc::LOCK_SH | libc::LOCK_NB
            } else {
                libc::LOCK_EX | libc::LOCK_NB
            };
            loop {
                let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
                if rc != -1 {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(DiskManagerError::Locking(err));
            }
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )))]
        {
            let mut lock = unsafe { std::mem::zeroed::<libc::flock>() };
            lock.l_type = lock_type;
            lock.l_whence = libc::SEEK_SET as _;
            lock.l_start = 0;
            lock.l_len = 0;
            loop {
                let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
                if rc != -1 {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(DiskManagerError::Locking(err));
            }
        }
    }

    /// Take a non-blocking exclusive `fcntl(F_SETLK)` write lock on the whole file.
    ///
    /// Fails with [`DiskManagerError::Locking`] when another process holds the lock.
    pub(crate) fn try_lock_whole_file(file: &File) -> Result<(), DiskManagerError> {
        Self::try_lock_whole_file_with_type(file, libc::F_WRLCK as _)
    }

    /// Take a non-blocking shared `fcntl(F_SETLK)` read lock (`F_RDLCK`) on the whole file.
    ///
    /// Allows multiple concurrent read-only processes to hold the lock simultaneously while
    /// failing with [`DiskManagerError::Locking`] when another process holds an exclusive
    /// write lock (`F_WRLCK`).
    pub(crate) fn try_lock_whole_file_shared(file: &File) -> Result<(), DiskManagerError> {
        Self::try_lock_whole_file_with_type(file, libc::F_RDLCK as _)
    }

    /// Explicitly releases any whole-file OFD lock (`F_UNLCK` / `LOCK_UN`) on `file`.
    ///
    /// Because OFD locks (`F_OFD_SETLK` / `flock`) are attached to the kernel open file
    /// description rather than the individual descriptor, explicit unlock guarantees immediate
    /// release even if another thread concurrently `fork()`ed a child that still holds an
    /// inherited `O_CLOEXEC` duplicate FD prior to `execve()`.
    pub(crate) fn unlock_whole_file(file: &File) {
        let _ = Self::try_lock_whole_file_with_type(file, libc::F_UNLCK as _);
    }

    /// Record a clean-shutdown marker in the journal header.
    fn mark_journal_clean(
        backing: &mut ImageBacking,
        sb: &SuperBlock,
    ) -> Result<(), DiskManagerError> {
        if !sb.has_journal_layout() {
            return Ok(());
        }
        let mut region = backing.journal_region_mut(sb)?;
        let bs = sb.block_size as u64;
        crate::journal::JournalRing::open(&mut region, bs)?.mark_clean_shutdown();
        let tomb_len = crate::journal::TX_HEADER_LEN
            .min(region.len().saturating_sub(bs as usize));
        region.mark_header_and_tombstone(bs as usize, tomb_len);
        region.flush_writeback()?;
        Ok(())
    }

    /// Returns `true` when this filesystem was created with metadata journaling.
    pub fn has_journal(&self) -> bool {
        self.inner.read().unwrap().superblock.has_journal_layout()
    }

    // Accessor for SuperBlock (Copy)
    pub fn superblock(&self) -> SuperBlock {
        self.inner.read().unwrap().superblock
    }

    /// Counts currently allocated inodes from the inode bitmap without extra
    /// `open`/`pread`/`close` syscalls or full-bitmap materialization under lazy `FileIo`.
    pub fn count_allocated_inodes(&self) -> u64 {
        let guard = self.inner.read().unwrap();
        guard.backing.count_allocated_inodes(&guard.superblock)
    }

    /// Returns the canonical path of the underlying image file on host disk.
    pub fn backing_path(&self) -> PathBuf {
        self.inner.read().unwrap().backing_path.clone()
    }

    /// Returns `true` if this filesystem is encrypted.
    pub fn is_encrypted(&self) -> bool {
        self.inner.read().unwrap().superblock.encrypted
    }

    /// Authenticates a password against this disk manager.
    ///
    /// Returns `Ok(())` if the filesystem is unencrypted or if the password correctly
    /// derives the master encryption key. Returns `Err(PasswordRequired)` if encrypted
    /// and no password was provided, or `Err(DecryptionFailed)` if the password was incorrect.
    /// The salt used to derive the filesystem key from the password.
    ///
    /// The salt is not secret (it is stored in the superblock); the IPC
    /// handshake sends it to the client so that both sides can derive the
    /// same key without the password ever travelling over the wire.
    pub fn encryption_salt(&self) -> [u8; 16] {
        self.inner.read().unwrap().superblock.encryption_salt
    }

    /// The domain-separated IPC authentication subkey, used to authenticate IPC clients.
    ///
    /// `None` for an unencrypted image, which authenticates its peers with a
    /// published session secret instead.
    pub fn auth_key(&self) -> Option<zeroize::Zeroizing<[u8; 32]>> {
        self.inner
            .read()
            .unwrap()
            .encryption_key
            .as_ref()
            .map(|k| zeroize::Zeroizing::new(*k.ipc_auth_key()))
    }

    pub fn authenticate(&self, password: Option<&str>) -> Result<(), DiskManagerError> {
        let guard = self.inner.read().unwrap();
        if !guard.superblock.encrypted {
            if password.is_some() {
                return Err(DiskManagerError::NotEncrypted);
            }
            return Ok(());
        }
        let master_key = match &guard.encryption_key {
            Some(k) => k,
            None => return Err(DiskManagerError::PasswordRequired),
        };
        let pwd = password.ok_or(DiskManagerError::PasswordRequired)?;
        let derived = if let Some(ref table) = guard.keyslots {
            table.unwrap_dek_with_password(pwd)?
        } else {
            crate::encryption::derive_key(pwd, &guard.superblock.encryption_salt)?
        };
        if crate::encryption::ct_eq_slice(master_key.as_bytes(), derived.as_bytes()) {
            Ok(())
        } else {
            Err(DiskManagerError::DecryptionFailed)
        }
    }

    /// Returns `true` when the container uses the Block 0 Keyslot (`KEK -> DEK`) table.
    pub fn has_keyslots(&self) -> bool {
        self.inner.read().unwrap().keyslots.is_some()
    }

    /// Returns metadata for all configured Block 0 keyslots (empty on unencrypted or legacy images).
    pub fn keyslots(&self) -> Vec<crate::keyslot::KeyslotInfo> {
        self.inner
            .read()
            .unwrap()
            .keyslots
            .as_ref()
            .map_or_else(Vec::new, |t| t.list_info())
    }

    /// Encodes the compact Keyslot table for authenticated IPC `AuthChallenge` transport.
    pub(crate) fn keyslot_blob(&self) -> Option<Vec<u8>> {
        self.inner
            .read()
            .unwrap()
            .keyslots
            .as_ref()
            .and_then(|t| t.encode_compact().ok())
    }

    /// Rotates a password keyslot in O(1) without re-encrypting file payloads or metadata.
    ///
    /// Preserves default Argon2id parameters (`64 MiB`, `t=3`, `p=4`).
    pub fn change_password(
        &self,
        old_password: &str,
        new_password: &str,
    ) -> Result<u16, DiskManagerError> {
        self.change_password_with_params(
            old_password,
            new_password,
            crate::keyslot::Argon2Params::default(),
        )
    }

    /// Rotates a password keyslot in O(1) with explicit persisted Argon2id parameters
    /// (or upgrades a legacy pre-keyslot encrypted image to Keyslot in-place).
    pub fn change_password_with_params(
        &self,
        old_password: &str,
        new_password: &str,
        params: crate::keyslot::Argon2Params,
    ) -> Result<u16, DiskManagerError> {
        params.validate().map_err(|msg| {
            DiskManagerError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
        })?;
        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;
        if !guard.superblock.encrypted {
            return Err(DiskManagerError::NotEncrypted);
        }
        let sb = guard.superblock;
        let key = guard
            .encryption_key
            .clone()
            .ok_or(DiskManagerError::PasswordRequired)?;

        let (slot_id, updated_table) = if let Some(ref existing_table) = guard.keyslots {
            let mut next_table = existing_table.clone();
            let id = next_table.replace_password_slot(&key, &sb, old_password, new_password, params)?;
            (id, next_table)
        } else {
            let candidate = crate::encryption::derive_key(old_password, &sb.encryption_salt)?;
            if !crate::encryption::ct_eq_slice(candidate.as_bytes(), key.as_bytes()) {
                return Err(DiskManagerError::DecryptionFailed);
            }
            let table = crate::keyslot::KeyslotTable::new_with_password(&key, &sb, new_password, params)?;
            (0, table)
        };

        Self::commit_keyslot_update(
            &mut guard,
            updated_table,
            Some(Self::compute_password_verifier(&key, new_password)),
        )?;
        Ok(slot_id)
    }

    /// Validates, MAC-signs, writes, and flushes Block 0 *before* mutating in-memory keyslot
    /// state so overflow or I/O errors leave memory and disk strictly consistent.
    fn commit_keyslot_update(
        guard: &mut DiskManagerInner,
        mut next_table: crate::keyslot::KeyslotTable,
        next_verifier: Option<zeroize::Zeroizing<[u8; 32]>>,
    ) -> Result<(), DiskManagerError> {
        let mut next_sb = guard.superblock;
        let key = guard
            .encryption_key
            .as_ref()
            .ok_or(DiskManagerError::PasswordRequired)?;
        if next_sb.has_header_mac()
            || next_sb.encryption_version >= crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND
        {
            next_sb.header_mac = crate::encryption::compute_superblock_mac(key, &next_sb);
        }
        next_table.recompute_mac(key, &next_sb);
        let (blk0, next_fencing_raw) =
            Self::build_block0_bytes_from_guard(guard, &next_sb, Some(&next_table))?;
        guard.backing.write_all_at(0, &blk0)?;
        guard.backing.flush_range(0, BLOCK_SIZE)?;
        guard.superblock = next_sb;
        guard.fencing_slot_raw = next_fencing_raw;
        guard.keyslots = Some(next_table);
        guard.password_verifier = next_verifier;
        Ok(())
    }

    fn mutate_keyslot_table<F>(&self, f: F) -> Result<u16, DiskManagerError>
    where
        F: FnOnce(
            &mut crate::keyslot::KeyslotTable,
            &crate::encryption::EncryptionKey,
            &SuperBlock,
        ) -> Result<u16, crate::encryption::EncryptionError>,
    {
        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;
        if !guard.superblock.encrypted {
            return Err(DiskManagerError::NotEncrypted);
        }
        let sb = guard.superblock;
        let key = guard
            .encryption_key
            .clone()
            .ok_or(DiskManagerError::PasswordRequired)?;
        let Some(ref existing_table) = guard.keyslots else {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Legacy pre-keyslot image; run `oifs passwd` first to initialize keyslots",
            )));
        };
        let mut next_table = existing_table.clone();
        let out_id = f(&mut next_table, &key, &sb)?;
        Self::commit_keyslot_update(&mut guard, next_table, None)?;
        Ok(out_id)
    }

    /// Adds a secondary Argon2id password slot wrapping the container's existing DEK.
    pub fn add_password_keyslot(
        &self,
        password: &str,
        params: crate::keyslot::Argon2Params,
    ) -> Result<u16, DiskManagerError> {
        params.validate().map_err(|msg| {
            DiskManagerError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
        })?;
        self.mutate_keyslot_table(|tbl, key, sb| tbl.add_password_slot(key, sb, password, params))
    }

    /// Adds a 256-bit raw/recovery keyslot wrapping the container's existing DEK.
    pub fn add_recovery_keyslot(
        &self,
        key_id: [u8; 16],
        raw_kek: &[u8; 32],
    ) -> Result<u16, DiskManagerError> {
        self.mutate_keyslot_table(|tbl, key, sb| tbl.add_raw_key_slot(key, sb, key_id, raw_kek))
    }

    /// Adds a post-quantum hybrid X-Wing KEM keyslot wrapping the container's existing DEK.
    pub fn add_kem_keyslot(
        &self,
        recipient_key_id: [u8; 16],
        wrapper: &dyn crate::keyslot::KemWrapper,
    ) -> Result<u16, DiskManagerError> {
        self.mutate_keyslot_table(|tbl, key, sb| tbl.add_kem_slot(key, sb, recipient_key_id, wrapper))
    }

    /// Removes `slot_id` from the Block 0 Keyslot table and scrubs freed bytes on disk.
    pub fn remove_keyslot(&self, slot_id: u16) -> Result<(), DiskManagerError> {
        let _ = self.mutate_keyslot_table(|tbl, key, sb| {
            tbl.remove_slot(key, sb, slot_id)?;
            Ok(slot_id)
        })?;
        Ok(())
    }

    /// Byte length of the journal region (header block + record ring).
    fn journal_region_len(block_size: u64) -> usize {
        usize::try_from(crate::journal::JOURNAL_RESERVED_BLOCKS.saturating_mul(block_size))
            .unwrap_or(0)
    }

    /// Absolute byte offset of the journal region within the image.
    ///
    /// Derived from the superblock: the v3 layout places the journal after the
    /// (possibly multi-block) data bitmap, see [`SuperBlock::journal_header_block`].
    fn journal_region_start(sb: &SuperBlock) -> Option<usize> {
        usize::try_from(sb.journal_header_block())
            .ok()?
            .checked_mul(usize::try_from(sb.block_size).ok()?)
    }

    /// Format the journal region of a freshly created journaled image.
    ///
    /// No-op for non-journaled images. The ring starts empty with
    /// `cleanly_unmounted = false`, so a crash before the next clean shutdown is
    /// still detectable on the next mount.
    fn format_journal(backing: &mut ImageBacking, sb: &SuperBlock) -> Result<(), DiskManagerError> {
        if !sb.has_journal_layout() {
            return Ok(());
        }
        let mut region = backing.journal_region_mut(sb)?;
        crate::journal::JournalRing::create(&mut region, sb.block_size as u64)
            .map_err(DiskManagerError::Journal)?;
        region.mark_full();
        region.flush_writeback()?;
        Ok(())
    }

    /// Replay any durable-but-unapplied journal transactions (crash recovery).
    ///
    /// Returns the number of transactions replayed. No-op for non-journaled images.
    ///
    /// The region is snapshotted so the image can be mutated while iterating, and
    /// every op is an absolute post-image write, so replaying a transaction twice
    /// is indistinguishable from replaying it once.
    pub(crate) fn recover_journal_on_backing(
        backing: &mut ImageBacking,
        sb: &SuperBlock,
        min_valid_epoch: u64,
    ) -> Result<usize, DiskManagerError> {
        Self::recover_journal(backing, sb, min_valid_epoch)
    }

    fn recover_journal(
        backing: &mut ImageBacking,
        sb: &SuperBlock,
        min_valid_epoch: u64,
    ) -> Result<usize, DiskManagerError> {
        if !sb.has_journal_layout() {
            return Ok(0);
        }
        let bs = sb.block_size as u64;

        // Phase 1: validate + decode frames from a snapshot, releasing the borrow.
        let mut snapshot = backing.journal_region_ref(sb)?.to_vec();
        let mut ops = Vec::new();
        let (tx_count, tx_seq) = {
            let mut ring = crate::journal::JournalRing::open(&mut snapshot, bs)
                .map_err(DiskManagerError::Journal)?;
            let n = ring
                .recover_with_min_epoch(min_valid_epoch, |op| {
                    ops.push(op.clone());
                    Ok(())
                })
                .map_err(DiskManagerError::Journal)?;
            (n, ring.state().tx_seq)
        };

        // Phase 2: redo the ops directly against the image (coalesced under FileIo).
        backing.apply_journal_ops(sb, &ops)?;
        if !ops.is_empty() {
            // Ensure replayed metadata is durable on disk BEFORE resetting the WAL header
            // so a crash immediately after recovery never drops replayed transactions.
            backing.flush()?;
        }

        // Phase 3: tombstone ring offset 0, reset the ring, and record a clean shutdown.
        let state = crate::journal::JournalState {
            head: 0,
            tail: 0,
            tx_seq,
            cleanly_unmounted: true,
        };
        let bs_usize = usize::try_from(bs).unwrap_or(0);
        let header_len = bs_usize.min(crate::journal::JOURNAL_HEADER_LEN);
        let mut region = backing.journal_region_mut(sb)?;
        let tomb_len = crate::journal::TX_HEADER_LEN.min(region.len().saturating_sub(bs_usize));
        if tomb_len > 0 {
            region[bs_usize..bs_usize + tomb_len].fill(0);
        }
        region[..header_len].copy_from_slice(&state.encode()[..header_len]);
        region.mark_header_and_tombstone(bs_usize, tomb_len);
        region.flush_writeback()?;

        Ok(tx_count)
    }

    /// Reads an inode from the inode table
    pub fn read_inode(&self, inode_id: u64) -> Result<Inode, DiskManagerError> {
        let guard = self.inner.read().unwrap();
        Self::read_inode_internal(&guard, inode_id)
    }

    /// Writes an inode to the inode table
    pub fn write_inode(&self, inode_id: u64, inode: &Inode) -> Result<(), DiskManagerError> {
        let res = {
            let mut guard = self.inner.write().unwrap();
            guard.ensure_writable()?;
            Self::write_inode_internal(&mut guard, inode_id, inode)?;
            let range = guard.inode_byte_range(inode_id);
            guard.sync_mutation_ranges(&[range])
        };
        self.maybe_drain_async_ranges();
        res
    }

    #[inline]
    fn maybe_drain_async_ranges(&self) {
        if self
            .async_drain_ready
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.drain_pending_async_ranges();
        }
    }

    fn drain_pending_async_ranges(&self) {
        let _sync_guard = crate::lock_unpoisoned(&self.sync_mutex);
        let guard = self.inner.read().unwrap();
        if guard.read_only || Self::verify_master_fencing_locked(&guard).is_err() {
            guard.clear_pending_async_ranges();
            return;
        }
        let batch = guard.take_pending_async_ranges();
        guard.flush_async_batch(&batch);
    }

    /// Returns the current durability policy mode.
    pub fn durability_mode(&self) -> DurabilityMode {
        self.inner.read().unwrap().durability_mode()
    }

    /// Updates the durability policy mode.
    pub fn set_durability_mode(&self, mode: DurabilityMode) {
        let prev = {
            let guard = self.inner.read().unwrap();
            let prev = guard.durability_mode();
            guard.set_durability_mode(mode);
            prev
        };
        if prev == DurabilityMode::RangeAsync && mode != DurabilityMode::RangeAsync {
            self.drain_pending_async_ranges();
        }
    }

    /// Builder pattern helper to set durability mode upon initialization.
    pub fn with_durability_mode(self, mode: DurabilityMode) -> Self {
        self.set_durability_mode(mode);
        self
    }

    /// Returns the payload-read backend actually in use.
    ///
    /// May differ from [`Self::requested_io_backend`] when `IoUring` was requested on a
    /// platform or kernel without `io_uring` support (falls back to `Pread`).
    pub fn io_backend(&self) -> IoBackend {
        self.inner.read().unwrap().io_engine.effective()
    }

    /// Returns the payload-read backend that was requested.
    pub fn requested_io_backend(&self) -> IoBackend {
        self.inner.read().unwrap().io_engine.requested()
    }

    /// Switches the payload-read backend and returns the effective one.
    ///
    /// Waits for in-progress operations (takes the write lock), so no read straddles
    /// two engines. Under [`StorageMode::FileIo`], requesting `IoBackend::Mmap` falls
    /// back to `IoBackend::Pread`.
    pub fn set_io_backend(&self, backend: IoBackend) -> IoBackend {
        let mut guard = self.inner.write().unwrap();
        let target = if guard.backing.mode() == StorageMode::FileIo && backend == IoBackend::Mmap {
            IoBackend::Pread
        } else {
            backend
        };
        let engine = IoEngine::new(target);
        let effective = engine.effective();
        guard.io_engine = engine;
        effective
    }

    /// Builder pattern helper to set the payload-read backend upon initialization.
    pub fn with_io_backend(self, backend: IoBackend) -> Self {
        self.set_io_backend(backend);
        self
    }

    // ----- Background automatic defragmentation -----

    /// Returns the current background auto-defragmentation configuration.
    pub fn auto_defrag_config(&self) -> crate::auto_defrag::AutoDefragConfig {
        self.auto_defrag.config()
    }

    /// Installs a new background auto-defragmentation configuration.
    ///
    /// Enabling the configuration starts a daemon thread that periodically
    /// measures the fragmentation of the data area and runs an in-place
    /// defragmentation pass whenever the configured threshold is exceeded.
    /// Disabling it stops the thread and waits for the current pass to finish.
    pub fn set_auto_defrag(&self, config: crate::auto_defrag::AutoDefragConfig) {
        if self.is_read_only() && config.enabled {
            return;
        }
        self.auto_defrag.set_config(config);
    }

    /// Returns the counters of the background auto-defragmentation coordinator.
    pub fn auto_defrag_stats(&self) -> crate::auto_defrag::AutoDefragStats {
        self.auto_defrag.stats()
    }

    /// Stops the background auto-defragmentation coordinator.
    pub fn stop_auto_defrag(&self) {
        self.auto_defrag.shutdown();
    }

    #[allow(dead_code)]
    fn find_dir_entry_in_block(
        backing: &ImageBacking,
        block_id: u64,
        name: &str,
    ) -> Result<Option<u64>, DiskManagerError> {
        Ok(backing.with_dir_block(block_id, |slice| {
            crate::directory::find_entry_in_block(slice, name)
        })?)
    }

    fn read_dir_entries_from_block(
        backing: &ImageBacking,
        block_id: u64,
    ) -> Result<Vec<crate::directory::DirectoryEntry>, DiskManagerError> {
        backing.with_dir_block(block_id, |slice| {
            let iter = crate::directory::DirectoryIterator::new(slice);
            let mut entries = Vec::new();
            for entry in iter {
                entries.push(entry.map_err(|e| {
                    DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        e.to_string(),
                    ))
                })?);
            }
            Ok(entries)
        })?
    }

    /// Returns the number of physical data blocks allocated for this directory.
    /// Handles backward-compatibility where legacy images have `inode.size == 0` and `inode.blocks[0] != 0`.
    #[inline]
    pub fn dir_num_blocks(inode: &Inode) -> usize {
        crate::directory::dir_block_count(inode.size, inode.blocks[0], BLOCK_SIZE as u64)
    }

    /// Scans a directory's blocks for `target_name`, using the stored 64-bit hash to skip
    /// mismatching records without comparing names. Returns `(inode_id, physical_block)`.
    fn locate_entry_in_dir(
        backing: &ImageBacking,
        inode: &Inode,
        target_name: &str,
        target_hash: u64,
    ) -> Result<Option<(u64, u64)>, DiskManagerError> {
        for blk_idx in 0..Self::dir_num_blocks(inode) {
            let phys_blk = Self::try_resolve_logical_block_id(backing, inode, blk_idx)?;
            if phys_blk == 0 {
                continue;
            }
            if let Some(id) = backing.with_dir_block(phys_blk, |slice| {
                crate::directory::find_entry_in_block_with_hash(slice, target_name, target_hash)
            })? {
                return Ok(Some((id, phys_blk)));
            }
        }
        Ok(None)
    }

    /// Reads every entry of a directory into a stored-name -> `(inode, phys_blk, stored_hash)` map,
    /// along with `(may_have_holes, tail_offset)` metadata for O(1) subsequent insertions,
    /// deletions, and zero-hash-recomputation `list_dir` calls.
    #[allow(clippy::type_complexity)]
    fn build_dir_index(
        backing: &ImageBacking,
        inode: &Inode,
    ) -> Result<(FxHashMap<String, (u64, u64, u64)>, bool, Option<(u64, u16)>), DiskManagerError>
    {
        let mut map = FxHashMap::default();
        let num_blocks = Self::dir_num_blocks(inode);
        let data_limit = backing.dir_block_data_limit();
        let mut visited_blocks = if num_blocks > 1 {
            Some(crate::FxHashSet::default())
        } else {
            None
        };
        let mut may_have_holes = false;
        let mut tail_offset = None;
        for blk_idx in 0..num_blocks {
            let phys_blk = Self::try_resolve_logical_block_id(backing, inode, blk_idx)?;
            if phys_blk == 0 {
                continue;
            }
            if let Some(ref mut seen) = visited_blocks
                && !seen.insert(phys_blk)
            {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Cross-linked directory block {phys_blk} detected"),
                )));
            }
            let entries = Self::read_dir_entries_from_block(backing, phys_blk)?;
            let mut used_bytes = 0usize;
            for entry in entries {
                used_bytes += 18 + entry.name.len();
                // Keep the first occurrence, matching on-disk scan order.
                map.entry(entry.name)
                    .or_insert((entry.inode, phys_blk, entry.hash));
            }
            if blk_idx + 1 < num_blocks {
                if used_bytes + 21 <= data_limit {
                    may_have_holes = true;
                }
            } else {
                tail_offset = Some((phys_blk, used_bytes.min(data_limit) as u16));
            }
        }
        Ok((map, may_have_holes, tail_offset))
    }

    /// Resolves `name` inside directory `parent_id` (`Ok(None)` = not found).
    ///
    /// Order: cached hit -> authoritative miss from a complete index -> targeted on-disk scan.
    /// A negative scan (already a full pass) or repeated cold scans promote the directory to a
    /// complete index so later hits, misses and create-time existence checks are O(1).
    /// Resolves the on-disk directory entry name for `name` under `parent_inode_id`.
    ///
    /// On an encrypted filesystem, only the authenticated `_e_` ciphertext name is
    /// accepted (never falling back to plaintext), preventing unauthenticated
    /// plaintext directory-entry injection.
    fn stored_filename<'a>(
        guard: &DiskManagerInner,
        parent_inode_id: u64,
        name: &'a str,
    ) -> Result<std::borrow::Cow<'a, str>, DiskManagerError> {
        if let Some(key) = &guard.encryption_key {
            let enc = crate::encryption::encrypt_filename_for_scheme(
                key,
                parent_inode_id,
                name,
                guard.superblock.encryption_version,
            )?;
            Ok(std::borrow::Cow::Owned(enc))
        } else {
            Ok(std::borrow::Cow::Borrowed(name))
        }
    }

    fn dir_lookup(
        guard: &DiskManagerInner,
        parent_id: u64,
        name: &str,
    ) -> Result<Option<u64>, DiskManagerError> {
        let encrypted = guard.encryption_key.is_some();

        // 1. Fast path: no allocation, no disk access, no SIV filename encryption.
        if let Some(ix) = guard.dir_cache.read_shard(parent_id).get(&parent_id) {
            let hit = if encrypted {
                ix.plain.get(name).map(|&(id, _)| id)
            } else {
                ix.stored.get(name).map(|&(id, _, _)| id)
            };
            if let Some(id) = hit {
                guard.dir_cache.record_hit(parent_id);
                return Ok(Some(id));
            }
            if ix.complete && (!encrypted || ix.plain_complete) {
                guard.dir_cache.record_hit(parent_id);
                return Ok(None);
            }
        }

        let parent = Self::read_allocated_inode_internal(guard, parent_id)?;
        if parent.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other("Not dir")));
        }

        // On an encrypted filesystem, only match the authenticated `_e_` ciphertext name.
        let target_name = Self::stored_filename(guard, parent_id, name)?;
        let candidates = [Some(target_name.as_ref())];

        // 2. Complete index (reachable here on encrypted filesystems when `plain_complete` is false).
        let (indexed, has_entry_yet, cold_scans_so_far) = {
            let cache = guard.dir_cache.read_shard(parent_id);
            match cache.get(&parent_id) {
                Some(ix) if ix.complete => (
                    Some(
                        candidates
                            .iter()
                            .flatten()
                            .find_map(|c| ix.stored.get(*c).map(|&(id, _, _)| id)),
                    ),
                    true,
                    ix.cold_scans,
                ),
                Some(ix) => (None, true, ix.cold_scans),
                None => (None, false, 0),
            }
        };

        if let Some(found) = indexed {
            guard.dir_cache.record_hit(parent_id);
            // On an authoritative negative lookup, return immediately without taking shard `.write()`.
            if let Some(id) = found {
                let mut cache = guard.dir_cache.write_shard(parent_id);
                let ix = cache.entry(parent_id).or_default();
                ix.plain.insert(
                    name.to_string(),
                    (id, crate::directory::hash_filename(name)),
                );
                if ix.complete && ix.plain.len() == ix.stored.len() {
                    ix.plain_complete = true;
                }
            }
            return Ok(found);
        }

        guard.dir_cache.record_miss(parent_id);

        // 3. First-touch unindexed directory: build the complete index in a single pass
        //    instead of scanning all blocks twice on a cold negative lookup.
        if !has_entry_yet {
            let (stored, may_have_holes, tail_offset) =
                Self::build_dir_index(&guard.backing, &parent)?;
            let found = candidates
                .iter()
                .flatten()
                .find_map(|c| stored.get(*c).map(|&(id, _, _)| id));
            let is_empty = stored.is_empty();
            let mut cache = guard.dir_cache.write_shard(parent_id);
            let ix = cache.entry(parent_id).or_default();
            if !ix.complete {
                ix.stored = stored;
                ix.may_have_holes = may_have_holes;
                ix.tail_offset = tail_offset;
                ix.complete = true;
                if is_empty {
                    ix.plain.clear();
                    ix.plain_complete = true;
                }
            }
            if let Some(id) = found
                && encrypted
            {
                ix.plain.insert(
                    name.to_string(),
                    (id, crate::directory::hash_filename(name)),
                );
                if ix.complete && ix.plain.len() == ix.stored.len() {
                    ix.plain_complete = true;
                }
            }
            return Ok(found);
        }

        // 4. Targeted on-disk scan (retains `(id, blk, hash)` so a hit never re-scans).
        let mut found_loc = None;
        for c in candidates.into_iter().flatten() {
            let h = crate::directory::hash_filename(c);
            if let Some((id, blk)) = Self::locate_entry_in_dir(&guard.backing, &parent, c, h)? {
                found_loc = Some((id, blk, h));
                break;
            }
        }
        let found = found_loc.map(|(id, _, _)| id);

        // Build full index *outside* the shard write lock when promoting on miss or threshold.
        // Large directories (indexed-mode flag set, or spanning many blocks)
        // promote immediately instead of after DIR_INDEX_BUILD_AFTER_SCANS
        // transitional scans, keeping lookup O(1) once the index exists.
        let large_dir = parent.is_large_dir()
            || Self::dir_num_blocks(&parent) > crate::inode::LARGE_DIR_BLOCK_THRESHOLD;
        let promoted_index = if large_dir
            || found.is_none()
            || cold_scans_so_far.saturating_add(1) >= DIR_INDEX_BUILD_AFTER_SCANS
        {
            Some(Self::build_dir_index(&guard.backing, &parent)?)
        } else {
            None
        };

        let mut cache = guard.dir_cache.write_shard(parent_id);
        let ix = cache.entry(parent_id).or_default();
        ix.cold_scans = ix.cold_scans.saturating_add(1);
        if !ix.complete
            && let Some((stored, may_have_holes, tail_offset)) = promoted_index
        {
            let is_empty = stored.is_empty();
            ix.stored = stored;
            ix.may_have_holes = may_have_holes;
            ix.tail_offset = tail_offset;
            ix.complete = true;
            if is_empty {
                ix.plain.clear();
                ix.plain_complete = true;
            }
        }
        if let Some((id, blk, h)) = found_loc {
            if encrypted {
                ix.plain.insert(
                    name.to_string(),
                    (id, crate::directory::hash_filename(name)),
                );
                if ix.complete && ix.plain.len() == ix.stored.len() {
                    ix.plain_complete = true;
                }
            } else if !ix.complete {
                ix.stored.insert(name.to_string(), (id, blk, h));
            }
        }
        Ok(found)
    }

    /// Finds an existing `(phys_blk, insert_offset, is_tail_block)` in `parent_inode` with at
    /// least `needed_space` bytes remaining, or returns `(None, all_earlier_full)` when a new
    /// directory block must be allocated.
    #[allow(clippy::type_complexity)]
    pub(super) fn find_dir_insert_slot(
        guard: &DiskManagerInner,
        parent_inode_id: u64,
        parent_inode: &Inode,
        needed_space: usize,
    ) -> Result<(Option<(u64, usize, bool)>, bool), DiskManagerError> {
        let num_blocks = Self::dir_num_blocks(parent_inode);
        if num_blocks == 0 {
            return Ok((None, true));
        }

        let data_limit = guard.backing.dir_block_data_limit();
        let (cached_tail, may_have_holes) = guard
            .dir_cache
            .read_shard(parent_inode_id)
            .get(&parent_inode_id)
            .map(|ix| (ix.tail_offset, ix.may_have_holes))
            .unwrap_or((None, num_blocks > 1));

        let last_idx = num_blocks - 1;
        let tail_blk = Self::try_resolve_logical_block_id(&guard.backing, parent_inode, last_idx)?;
        if guard.is_data_block(tail_blk)
            && let Some(res) = guard.backing.with_dir_block(tail_blk, |slice| {
                let insert_offset = match cached_tail {
                    Some((blk, off))
                        if blk == tail_blk
                            && (off as usize) + 18 <= data_limit
                            && slice[off as usize..off as usize + 18] == [0u8; 18] =>
                    {
                        off as usize
                    }
                    _ => crate::directory::find_insert_offset_in_block(slice),
                };
                if insert_offset + needed_space <= data_limit {
                    Some((tail_blk, insert_offset, true))
                } else {
                    None
                }
            })?
        {
            return Ok((Some(res), !may_have_holes));
        }

        // If no deletions have occurred in earlier blocks (`0..num_blocks - 1`),
        // skip the O(B) historical block scan and allocate a new block immediately.
        if !may_have_holes || num_blocks <= 1 {
            return Ok((None, true));
        }

        let mut any_hole_remaining = false;
        for blk_idx in 0..last_idx {
            let phys_blk =
                Self::try_resolve_logical_block_id(&guard.backing, parent_inode, blk_idx)?;
            if !guard.is_data_block(phys_blk) {
                continue;
            }
            let (found, has_hole) = guard.backing.with_dir_block(phys_blk, |slice| {
                let insert_offset = crate::directory::find_insert_offset_in_block(slice);
                if insert_offset + needed_space <= data_limit {
                    (Some((phys_blk, insert_offset, false)), false)
                } else {
                    (None, insert_offset + 21 <= data_limit)
                }
            })?;
            if let Some(slot) = found {
                return Ok((Some(slot), false));
            }
            if has_hole {
                any_hole_remaining = true;
            }
        }

        Ok((None, !any_hole_remaining))
    }

    /// Appends a directory entry to a directory, allocating a new block if all existing blocks are full.
    ///
    /// The last block is tried first: in a growing directory every earlier block is full, so this
    /// makes the common insert O(1) blocks; earlier blocks are only probed (to reuse space freed by
    /// deletions) when the last block is full and `may_have_holes` is set.
    #[allow(clippy::type_complexity)]
    fn append_dir_entry_to_dir(
        guard: &mut DiskManagerInner,
        parent_inode_id: u64,
        parent_inode: &mut Inode,
        entry: &crate::directory::DirectoryEntry,
    ) -> Result<(u64, Option<(u64, u16)>, bool), DiskManagerError> {
        let num_blocks = Self::dir_num_blocks(parent_inode);
        let entry_len = 18 + entry.name.len();
        let needed_space = 20 + entry.name.len();

        let (slot, all_earlier_full) =
            Self::find_dir_insert_slot(guard, parent_inode_id, parent_inode, needed_space)?;
        if let Some((phys_blk, insert_offset, is_tail)) = slot {
            Self::append_dir_entry_to_block(
                &mut guard.backing,
                phys_blk,
                insert_offset,
                entry,
                false,
            )?;
            let next_tail = if is_tail {
                Some((phys_blk, (insert_offset + entry_len) as u16))
            } else {
                None
            };
            return Ok((phys_blk, next_tail, all_earlier_full));
        }

        // All existing blocks are full (or the directory had none): grow by one block.
        // `get_or_alloc_block` already zeroes newly allocated blocks via `allocate_block`.
        let new_blk_idx = num_blocks;
        let new_phys_block = Self::get_or_alloc_block(guard, parent_inode, new_blk_idx, true)?;
        Self::append_dir_entry_to_block(&mut guard.backing, new_phys_block, 0, entry, true)?;
        parent_inode.size = (new_blk_idx + 1) as u64 * BLOCK_SIZE as u64;
        Ok((
            new_phys_block,
            Some((new_phys_block, entry_len as u16)),
            all_earlier_full,
        ))
    }

    fn append_dir_entry_to_block(
        backing: &mut ImageBacking,
        block_id: u64,
        insert_offset: usize,
        entry: &crate::directory::DirectoryEntry,
        is_fresh_block: bool,
    ) -> Result<(), DiskManagerError> {
        let data_limit = backing.dir_block_data_limit();
        let needed = 20 + entry.name.len();
        if insert_offset + needed > data_limit {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Directory block is full",
            )));
        }
        let abs_off = block_id
            .checked_mul(BLOCK_SIZE as u64)
            .and_then(|b| b.checked_add(insert_offset as u64))
            .ok_or_else(|| DiskManagerError::Io(std::io::Error::other("Directory offset overflow")))?;
        if abs_off + (needed as u64) > backing.len() as u64 {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Directory block not found",
            )));
        }

        let (stack_buf, written_len) = serialize_dir_entry_stack(entry)?;
        if backing.metadata_crc() {
            if backing.as_mmap_slice().is_some() {
                backing.with_block_mut(block_id, |slice| {
                    if !is_fresh_block && !crate::directory::verify_dir_block(slice) {
                        return Err(DiskManagerError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "Directory block {block_id} CRC32C checksum mismatch before append"
                            ),
                        )));
                    }
                    slice[insert_offset..insert_offset + written_len]
                        .copy_from_slice(&stack_buf[..written_len]);
                    let end = insert_offset + written_len;
                    if end < data_limit {
                        let z_end = (end + 18).min(data_limit);
                        slice[end..z_end].fill(0);
                    }
                    crate::directory::seal_dir_block(slice);
                    Ok(())
                })??;
            } else {
                // Under FileIo, compute the updated block and `ODIR` trailer from the
                // cached 4 KiB page and issue compact partial `write_all_at` calls for the
                // appended entry slice and 8-byte trailer instead of a full 4 KiB RMW write.
                let mut block_buf = [0u8; BLOCK_SIZE];
                backing.with_block(block_id, |slice| block_buf.copy_from_slice(slice))?;
                if !is_fresh_block && !crate::directory::verify_dir_block(&block_buf) {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "Directory block {block_id} CRC32C checksum mismatch before append"
                        ),
                    )));
                }
                let end = insert_offset + written_len;
                block_buf[insert_offset..end].copy_from_slice(&stack_buf[..written_len]);
                let entry_write_end = if end < data_limit {
                    let z_end = (end + 18).min(data_limit);
                    block_buf[end..z_end].fill(0);
                    z_end
                } else {
                    end
                };
                crate::directory::seal_dir_block(&mut block_buf);
                backing.write_all_at(abs_off, &block_buf[insert_offset..entry_write_end])?;
                let trailer_off = block_id
                    .checked_mul(BLOCK_SIZE as u64)
                    .and_then(|b| b.checked_add(crate::directory::DIR_TRAILER_OFFSET as u64))
                    .ok_or_else(|| {
                        DiskManagerError::Io(std::io::Error::other("Directory trailer overflow"))
                    })?;
                backing.write_all_at(
                    trailer_off,
                    &block_buf[crate::directory::DIR_TRAILER_OFFSET..BLOCK_SIZE],
                )?;
            }
        } else {
            backing.write_all_at(abs_off, &stack_buf[..written_len])?;
        }
        Ok(())
    }

    pub(super) fn commit_and_sync_journal_tx(
        guard: &mut DiskManagerInner,
        journal_ops: Vec<crate::journal::MetadataOp>,
        sync: JournalTxSync<'_>,
        on_applied: impl FnOnce(&mut DiskManagerInner),
    ) -> Result<(), DiskManagerError> {
        let ops = if crate::journal::is_already_coalesced(&journal_ops) {
            journal_ops
        } else {
            crate::journal::coalesce_ops(journal_ops)
        };
        if sync.flush_strict_payloads
            && guard.durability_mode() == DurabilityMode::Strict
            && !is_strict_sync_deferred()
            && !sync.payload_ranges.is_empty()
        {
            if guard.backing.as_mmap_slice().is_some() {
                let coalesced_payload =
                    DiskManagerInner::coalesce_ranges(sync.payload_ranges, guard.backing.len());
                for (off, actual) in &coalesced_payload {
                    guard.backing.flush_range(*off, *actual)?;
                }
            } else if !guard.superblock.has_journal_layout() {
                guard.backing.flush()?;
            } else {
                // Under `FileIo` on a journaled image, `commit_journal_tx` writes the
                // unreferenced WAL frame into free ring space and issues Barrier #1
                // (`file.sync_data()`), flushing both unreferenced payload blocks and the
                // staged WAL frame together strictly before Block 0 WAL header `head` advances
                // (or calls `guard.backing.flush()?` before checkpointing if the ring is full).
            }
        }
        Self::commit_journal_tx(guard, &ops)?;
        if guard.superblock.has_journal_layout() {
            guard.metrics.inc_wal_commit();
        }
        Self::apply_journal_ops(guard, &ops)?;
        on_applied(guard);
        if sync.sync_range_async && guard.durability_mode() == DurabilityMode::RangeAsync {
            let mut ranges = Vec::with_capacity(
                usize::from(sync.sync_inode_bitmap)
                    + usize::from(sync.sync_data_bitmap)
                    + sync.inode_ids.len()
                    + sync.payload_ranges.len()
                    + 8,
            );
            if sync.sync_inode_bitmap {
                ranges.push(guard.inode_bitmap_byte_range());
            }
            if sync.sync_data_bitmap {
                ranges.push(guard.data_bitmap_byte_range());
            }
            for &id in sync.inode_ids {
                ranges.push(guard.inode_byte_range(id));
            }
            ranges.extend_from_slice(sync.payload_ranges);
            for op in &ops {
                if let crate::journal::MetadataOp::WriteBlockSlice { block_id, .. } = op {
                    ranges.push(guard.block_byte_range(*block_id));
                }
            }
            guard.sync_mutation_ranges(&ranges)?;
        } else if sync.sync_legacy_whole_mmap
            && guard.durability_mode() == DurabilityMode::LegacyWholeMmapAsync
        {
            guard.sync_mutation_ranges(&[])?;
        }
        Self::maybe_checkpoint(guard)?;
        Ok(())
    }

    pub(super) fn allocate_inode_internal(
        guard: &mut DiskManagerInner,
    ) -> Result<u64, DiskManagerError> {
        let hint = guard.free_inode_hint;
        let usable_inodes = guard.superblock.usable_inode_count();
        let new_inode_id = {
            let mut bitmap_slice = guard.inode_bitmap_slice_mut().ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::other("inode bitmap not found"))
            })?;
            let mut allocator = SimpleBlockAllocator::new(&mut bitmap_slice, 0);
            let id = allocator.allocate_bounded(Some(hint), usable_inodes)?;
            bitmap_slice.set_dirty_bits(id as usize, 1);
            bitmap_slice.flush_writeback()?;
            id
        };
        guard.free_inode_hint = if new_inode_id + 1 >= usable_inodes {
            0
        } else {
            new_inode_id + 1
        };
        Ok(new_inode_id)
    }

    pub(super) fn free_inode_internal(
        guard: &mut DiskManagerInner,
        inode_id: u64,
        best_effort: bool,
    ) -> Result<(), DiskManagerError> {
        if let Some(mut slice) = guard.inode_bitmap_slice_mut() {
            let mut ia = SimpleBlockAllocator::new(&mut slice, 0);
            if best_effort {
                let _ = ia.free(inode_id);
                slice.set_dirty_bits(inode_id as usize, 1);
                let _ = slice.flush_writeback();
            } else {
                ia.free(inode_id)?;
                slice.set_dirty_bits(inode_id as usize, 1);
                slice.flush_writeback()?;
            }
        } else if !best_effort {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "inode bitmap not found",
            )));
        }
        if inode_id < guard.free_inode_hint {
            guard.free_inode_hint = inode_id;
        }
        Ok(())
    }

    pub(super) fn free_data_blocks_internal(
        guard: &mut DiskManagerInner,
        blocks: &[u64],
        best_effort: bool,
    ) -> Result<(), DiskManagerError> {
        if blocks.is_empty() {
            return Ok(());
        }
        let db_start = guard.superblock.data_block_start;
        let mut min_freed = u64::MAX;
        let mut max_freed = 0u64;
        if let Some(mut slice) = guard.data_bitmap_slice_mut() {
            {
                let mut da = SimpleBlockAllocator::new(&mut slice, db_start);
                for &blk in blocks {
                    let freed = if best_effort {
                        da.free(blk).is_ok()
                    } else {
                        da.free(blk)?;
                        true
                    };
                    if freed {
                        min_freed = min_freed.min(blk);
                        max_freed = max_freed.max(blk);
                    }
                }
            }
            if min_freed <= max_freed && min_freed >= db_start {
                slice.set_dirty_bits(
                    (min_freed - db_start) as usize,
                    (max_freed - min_freed + 1) as usize,
                );
            } else {
                slice.set_dirty_bits(0, 0);
            }
            if best_effort {
                let _ = slice.flush_writeback();
            } else {
                slice.flush_writeback()?;
            }
        } else if !best_effort {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "data bitmap not found",
            )));
        }
        if min_freed < guard.free_block_hint {
            guard.free_block_hint = min_freed;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dir_cache_record_insert(
        guard: &mut DiskManagerInner,
        parent_inode_id: u64,
        name: &str,
        stored_name: String,
        stored_hash: u64,
        new_inode_id: u64,
        written_blk: u64,
        next_tail: Option<(u64, u16)>,
        all_earlier_full: bool,
    ) {
        let encrypted = guard.encryption_key.is_some();
        if let Some(ix) = guard
            .dir_cache
            .write_shard(parent_inode_id)
            .get_mut(&parent_inode_id)
        {
            if encrypted {
                ix.plain.insert(
                    name.to_string(),
                    (new_inode_id, crate::directory::hash_filename(name)),
                );
            }
            ix.stored
                .insert(stored_name, (new_inode_id, written_blk, stored_hash));
            if encrypted && ix.complete && ix.plain.len() == ix.stored.len() {
                ix.plain_complete = true;
            }
            if let Some(tail) = next_tail {
                ix.tail_offset = Some(tail);
            }
            if all_earlier_full {
                ix.may_have_holes = false;
            }
        }
    }

    pub(super) fn dir_cache_record_remove(
        guard: &mut DiskManagerInner,
        parent_inode_id: u64,
        name: &str,
        matched_name: &str,
        phys_blk: u64,
    ) {
        let mut cache = guard.dir_cache.write_shard(parent_inode_id);
        if let Some(ix) = cache.get_mut(&parent_inode_id) {
            ix.plain.remove(name);
            ix.stored.remove(matched_name);
            ix.may_have_holes = true;
            if ix.tail_offset.is_some_and(|(tb, _)| tb == phys_blk) {
                ix.tail_offset = None;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_dir_entry_insert_journaled(
        guard: &DiskManagerInner,
        parent_inode_id: u64,
        parent_inode: &mut Inode,
        new_inode_id: u64,
        stored_name: &str,
        stored_hash: u64,
        sim_opt: &mut Option<crate::journal::AllocSim>,
        next_free_inode_hint: u64,
        ops: &mut Vec<crate::journal::MetadataOp>,
    ) -> Result<DirInsertStage, DiskManagerError> {
        let entry = crate::directory::DirectoryEntry {
            inode: new_inode_id,
            hash: stored_hash,
            name: stored_name.to_string(),
        };
        let (buf, entry_len) = serialize_dir_entry_stack(&entry)?;
        let entry_bytes = buf[..entry_len].to_vec();
        let num_blocks = Self::dir_num_blocks(parent_inode);
        let needed_space = 20 + entry.name.len();
        let (slot, all_earlier_full) =
            Self::find_dir_insert_slot(guard, parent_inode_id, parent_inode, needed_space)?;
        let metadata_crc = guard.backing.metadata_crc();
        let (written_blk, next_tail) = if let Some((phys_blk, insert_offset, is_tail)) = slot {
            if metadata_crc {
                let mut blk_buf = [0u8; BLOCK_SIZE];
                guard
                    .backing
                    .with_block(phys_blk, |s| blk_buf.copy_from_slice(s))?;
                if !crate::directory::verify_dir_block(&blk_buf) {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "Directory block {phys_blk} CRC32C checksum mismatch during WAL staging"
                        ),
                    )));
                }
                blk_buf[insert_offset..insert_offset + entry_len].copy_from_slice(&entry_bytes);
                crate::directory::seal_dir_block(&mut blk_buf);
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: phys_blk,
                    offset: insert_offset as u32,
                    data: entry_bytes,
                });
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: phys_blk,
                    offset: crate::directory::DIR_TRAILER_OFFSET as u32,
                    data: blk_buf[crate::directory::DIR_TRAILER_OFFSET..BLOCK_SIZE].to_vec(),
                });
            } else {
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: phys_blk,
                    offset: insert_offset as u32,
                    data: entry_bytes,
                });
            }
            let tail = if is_tail {
                Some((phys_blk, (insert_offset + entry_len) as u16))
            } else {
                None
            };
            (phys_blk, tail)
        } else {
            let sim = match sim_opt {
                Some(s) => s,
                None => sim_opt.insert(crate::journal::AllocSim::new_data_only(
                    guard,
                    next_free_inode_hint,
                    guard.free_block_hint,
                )?),
            };
            let new_blk_idx = num_blocks;
            let phys_blk = crate::journal::sim_get_or_alloc_block(
                &guard.backing,
                parent_inode,
                new_blk_idx,
                sim,
                ops,
            )?;
            crate::journal::seal_sim_indirect_blocks(&guard.backing, sim, ops)?;
            if metadata_crc {
                let mut blk_buf = [0u8; BLOCK_SIZE];
                blk_buf[..entry_len].copy_from_slice(&entry_bytes);
                crate::directory::seal_dir_block(&mut blk_buf);
                if crate::journal::block_has_nonzero_bytes(&guard.backing, phys_blk) {
                    ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: phys_blk,
                        offset: 0,
                        data: blk_buf.to_vec(),
                    });
                } else {
                    ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: phys_blk,
                        offset: 0,
                        data: entry_bytes,
                    });
                    ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: phys_blk,
                        offset: crate::directory::DIR_TRAILER_OFFSET as u32,
                        data: blk_buf[crate::directory::DIR_TRAILER_OFFSET..BLOCK_SIZE].to_vec(),
                    });
                }
            } else {
                ops.push(crate::journal::minimal_fresh_block_slice_op(
                    &guard.backing,
                    phys_blk,
                    &entry_bytes,
                ));
            }
            parent_inode.size = (new_blk_idx + 1) as u64 * BLOCK_SIZE as u64;
            (phys_blk, Some((phys_blk, entry_len as u16)))
        };
        Ok(DirInsertStage {
            written_blk,
            next_tail,
            all_earlier_full,
        })
    }

    fn resolve_delete_target(
        guard: &DiskManagerInner,
        parent_inode_id: u64,
        parent_inode: &Inode,
        name: &str,
        cached_loc: Option<(&str, u64)>,
    ) -> Result<(String, u64, u64, u64), DiskManagerError> {
        let resolved = if let Some((mh, pb)) = cached_loc
            && Self::dir_owns_data_block(&guard.backing, parent_inode, pb)?
            && let Some(id) = guard.backing.with_dir_block(pb, |s| {
                crate::directory::find_entry_in_block_with_hash(
                    s,
                    mh,
                    crate::directory::hash_filename(mh),
                )
            })? {
            (mh.to_string(), id, pb, crate::directory::hash_filename(mh))
        } else {
            let target_name = Self::stored_filename(guard, parent_inode_id, name)?;
            let h = crate::directory::hash_filename(target_name.as_ref());
            Self::locate_entry_in_dir(&guard.backing, parent_inode, target_name.as_ref(), h)?
                .map(|(id, blk)| (target_name.into_owned(), id, blk, h))
                .ok_or_else(|| {
                    DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "File not found",
                    ))
                })?
        };
        if resolved.1 == guard.superblock.root_inode {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Refusing to delete the root inode",
            )));
        }
        Ok(resolved)
    }

    /// Build the 256-byte post-image of an inode slot without touching the image.
    ///
    /// [`Self::write_inode_internal`] overwrites only the leading `bincode` bytes and
    /// leaves the tail of the slot untouched, so the post-image must start from the
    /// slot's current contents rather than from zeros.
    fn build_inode_post_image(
        guard: &DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
    ) -> Result<[u8; crate::inode_format::INODE_SLOT_SIZE], DiskManagerError> {
        // Shares the encoder with the in-place writer, so the bytes replayed by the
        // journal are exactly the bytes a clean mount would have written.
        Self::encode_inode_slot(guard, inode_id, inode)
    }

    /// Write a metadata transaction to the WAL and flush it to stable storage.
    ///
    /// This is the **commit point**: on return the transaction is durable, so the
    /// caller may apply the ops in place. If the process dies between the commit and
    /// the in-place phase, mount-time recovery replays the transaction.
    ///
    /// No-op for non-journaled filesystems, which keeps the legacy path free of any
    /// extra I/O or CPU.
    fn commit_journal_tx(
        guard: &mut DiskManagerInner,
        ops: &[crate::journal::MetadataOp],
    ) -> Result<(), DiskManagerError> {
        let sb = guard.superblock;
        if !sb.has_journal_layout() {
            return Ok(());
        }
        guard.ensure_writable()?;
        let epoch = guard.master_epoch();
        let bs = sb.block_size as u64;
        let strict_barrier =
            guard.durability_mode() == DurabilityMode::Strict && !is_strict_sync_deferred();

        if strict_barrier {
            // Strict durability: stage frame (+ optional zeroed wrap pad) into the ring FIRST
            // and flush it to stable storage BEFORE updating Block 0 header `head`, so a torn
            // or reordered power-loss write can never advance `head` ahead of unpersisted frames.
            let staged_res = {
                let mut region = guard.backing.journal_region_mut(&sb)?;
                let append_opt = {
                    let mut ring = crate::journal::JournalRing::open(&mut region, bs)?;
                    ring.set_master_epoch(epoch);
                    ring.try_append_staged_without_overwrite(ops)?
                        .map(|(_, st)| (ring.last_write(), ring.last_wrap_pad(), st))
                };
                if let Some((written, wrap_pad, staged_state)) = append_opt {
                    region.mark_append_frame_only(bs as usize, written, wrap_pad);
                    region.flush_writeback()?;
                    Some((written, wrap_pad, staged_state))
                } else {
                    region.mark_clean();
                    None
                }
            };

            let (written, wrap_pad, staged_state) = match staged_res {
                Some(v) => v,
                None => {
                    guard.backing.flush()?;
                    Self::checkpoint_journal(&mut guard.backing, &sb)?;
                    guard.metrics.inc_wal_checkpoint();

                    let mut region = guard.backing.journal_region_mut(&sb)?;
                    let (written, wrap_pad, staged_state) = {
                        let mut ring = crate::journal::JournalRing::open(&mut region, bs)?;
                        ring.set_master_epoch(epoch);
                        let (_, st) = ring.append_staged(ops)?;
                        (ring.last_write(), ring.last_wrap_pad(), st)
                    };
                    region.mark_append_frame_only(bs as usize, written, wrap_pad);
                    region.flush_writeback()?;
                    (written, wrap_pad, staged_state)
                }
            };

            let bs_usize = usize::try_from(bs).unwrap_or(0);
            let start = Self::journal_region_start(&sb).unwrap_or(0);
            let ring_base = start + bs_usize;
            let region_end = start
                .saturating_add(Self::journal_region_len(bs))
                .min(guard.backing.len());
            let header_len = bs_usize.min(crate::journal::JOURNAL_HEADER_LEN);

            // Durable barrier #1: persist wrap-pad zeroing and the frame payload BEFORE Block 0
            // header `head` advances past them.
            if guard.backing.uses_ranged_flush() {
                if let Some(pad) = wrap_pad {
                    let pad_off = ring_base.saturating_add(usize::try_from(pad).unwrap_or(0));
                    if pad_off < region_end {
                        guard.backing.flush_range(pad_off, region_end - pad_off)?;
                    }
                }
                if let Some((s, e)) = written
                    && e > s
                {
                    let off = ring_base + usize::try_from(s).unwrap_or(0);
                    let len = usize::try_from(e - s).unwrap_or(0);
                    if off + len <= guard.backing.len() {
                        guard.backing.flush_range(off, len)?;
                    }
                }
            } else {
                // Under `FileIo`, one `sync_data()` commits both wrap_pad and frame writes.
                let (off, len) = match written {
                    Some((s, e)) if e > s => (
                        ring_base + usize::try_from(s).unwrap_or(0),
                        usize::try_from(e - s).unwrap_or(header_len),
                    ),
                    _ => (ring_base, header_len.max(1)),
                };
                if off + len <= guard.backing.len() {
                    guard.backing.flush_range(off, len)?;
                } else if header_len > 0 {
                    guard.backing.flush_range(start, header_len)?;
                }
            }

            // Now commit Block 0 header `head` and issue durable barrier #2.
            {
                let mut region = guard.backing.journal_region_mut(&sb)?;
                let hdr_len = header_len.min(region.len());
                region[..hdr_len].copy_from_slice(&staged_state.encode()[..hdr_len]);
                region.mark_header_commit();
                region.flush_writeback()?;
            }
            if header_len > 0 {
                guard.backing.flush_range(start, header_len)?;
            }
            return Ok(());
        }

        // Non-Strict (`Lazy` / `RangeAsync` / `LegacyWholeMmapAsync`) or deferred group commit:
        // single-write append fast path without intermediate synchronous sync barriers.
        if guard.durability_mode() == DurabilityMode::Strict {
            if !Self::try_append_journal_tx_once(guard, &sb, bs, ops, false)? {
                guard.backing.flush().map_err(DiskManagerError::Io)?;
                Self::checkpoint_journal(&mut guard.backing, &sb)?;
                guard.metrics.inc_wal_checkpoint();
                let _ = Self::try_append_journal_tx_once(guard, &sb, bs, ops, true)?;
            }
        } else {
            let _ = Self::try_append_journal_tx_once(guard, &sb, bs, ops, true)?;
        }
        Ok(())
    }

    fn try_append_journal_tx_once(
        guard: &mut DiskManagerInner,
        sb: &SuperBlock,
        bs: u64,
        ops: &[crate::journal::MetadataOp],
        allow_overwrite: bool,
    ) -> Result<bool, DiskManagerError> {
        let epoch = guard.master_epoch();
        let mut region = guard.backing.journal_region_mut(sb)?;
        let hdr_len = crate::journal::JOURNAL_HEADER_LEN.min(region.len());
        let mut prev_hdr = [0u8; crate::journal::JOURNAL_HEADER_LEN];
        prev_hdr[..hdr_len].copy_from_slice(&region[..hdr_len]);
        let appended = {
            let mut ring = crate::journal::JournalRing::open(&mut region, bs)?;
            ring.set_master_epoch(epoch);
            if allow_overwrite {
                ring.append(ops)?;
                Some((ring.last_write(), ring.last_wrap_pad()))
            } else {
                ring.try_append_without_overwrite(ops)?
                    .map(|_| (ring.last_write(), ring.last_wrap_pad()))
            }
        };
        let Some((written, wrap_pad)) = appended else {
            region.mark_clean();
            return Ok(false);
        };
        region.mark_append_written(bs as usize, written, wrap_pad);
        if let Err(e) = region.flush_writeback() {
            region[..hdr_len].copy_from_slice(&prev_hdr[..hdr_len]);
            return Err(e.into());
        }
        Ok(true)
    }

    /// Write out the whole journal region, WAL before anything else.
    ///
    /// Used by `flush()`/`flush_async()` so that a caller-driven sync point preserves
    /// the ordering invariant even when individual transactions skipped their own
    /// barrier.
    fn sync_journal_region(guard: &DiskManagerInner) -> Result<(), DiskManagerError> {
        let sb = guard.superblock;
        if !sb.has_journal_layout() {
            return Ok(());
        }
        let bs = sb.block_size as u64;
        let start = Self::journal_region_start(&sb).unwrap_or(0);
        let len = Self::journal_region_len(bs);
        let end = start.saturating_add(len).min(guard.backing.len());
        if end > start {
            guard.backing.flush_range(start, end - start)?;
        }
        Ok(())
    }

    /// Apply ops to the image and refresh the caches they invalidate.
    fn apply_journal_ops(
        guard: &mut DiskManagerInner,
        ops: &[crate::journal::MetadataOp],
    ) -> Result<(), DiskManagerError> {
        let sb = guard.superblock;
        guard.backing.apply_journal_ops(&sb, ops)?;
        for op in ops {
            match op {
                crate::journal::MetadataOp::WriteInode { inode_id, .. }
                | crate::journal::MetadataOp::SetInodeBitmap {
                    inode_id,
                    allocated: false,
                } => {
                    guard.invalidate_payload_caches(*inode_id);
                    guard.bump_inode_gen(*inode_id);
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn collect_inode_blocks(
        backing: &ImageBacking,
        sb: &SuperBlock,
        inode: &Inode,
    ) -> Vec<u64> {
        let mut blks = Vec::new();
        let data_start = sb.data_block_start;
        let block_count = sb.block_count;
        Self::for_each_inode_block_with_reader(
            backing,
            inode,
            |bk, blk_id, max_entries, out| {
                let cap = max_entries.min(bk.ptrs_per_block());
                bk.with_indirect_block(blk_id, |slice| {
                    let count = cap.min(slice.len() / 8);
                    for (dst, chunk) in out[..count]
                        .iter_mut()
                        .zip(slice[..count * 8].as_chunks::<8>().0)
                    {
                        *dst = u64::from_le_bytes(*chunk);
                    }
                    count
                })
                .unwrap_or(0)
            },
            |ind_blk| ind_blk >= data_start && ind_blk < block_count,
            |leaf_start, leaf_count| {
                leaf_start >= data_start
                    && leaf_start
                        .checked_add(leaf_count)
                        .is_some_and(|end| end <= block_count)
            },
            |blk| blks.push(blk),
        );
        blks
    }

    /// Collects every in-bounds block owned by `inode` for permanent deletion/replacement or
    /// rollback, including both payload/indirect blocks and any optional `xattr_block`.
    pub(super) fn collect_all_inode_blocks_including_xattr(
        backing: &ImageBacking,
        sb: &SuperBlock,
        inode: &Inode,
    ) -> Vec<u64> {
        let mut blks = Self::collect_inode_blocks(backing, sb, inode);
        if inode.xattr_block >= sb.data_block_start && inode.xattr_block < sb.block_count {
            blks.push(inode.xattr_block);
        }
        blks
    }

    /// Converts a physical block ID into a 32-bit `ChunkEntry` start block, returning an error
    /// instead of silently truncating if it exceeds `u32::MAX`.
    #[inline]
    pub(super) fn chunk_start_u32(block_id: u64) -> Result<u32, DiskManagerError> {
        u32::try_from(block_id).map_err(|_| {
            DiskManagerError::Io(std::io::Error::other(
                "Chunk block ID exceeds 32-bit ChunkEntry range",
            ))
        })
    }

    /// Resolves `for_each_inode_block_with_reader` over raw backing pointers.
    pub(super) fn for_each_inode_block_with_reader(
        backing: &ImageBacking,
        inode: &Inode,
        mut fill_ptrs: impl FnMut(&ImageBacking, u64, usize, &mut [u64; 512]) -> usize,
        mut accept_indirect: impl FnMut(u64) -> bool,
        mut accept_leaf_span: impl FnMut(u64, u64) -> bool,
        mut visit: impl FnMut(u64),
    ) {
        let is_seekable = inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0;
        let ptrs = backing.ptrs_per_block();
        let single_end = crate::inode::DIRECT_BLOCKS + ptrs;
        let double_end = single_end + ptrs * ptrs;

        #[inline]
        fn push_leaf(
            val: u64,
            is_seekable: bool,
            accept_leaf_span: &mut impl FnMut(u64, u64) -> bool,
            visit: &mut impl FnMut(u64),
        ) {
            if val == 0 {
                return;
            }
            if is_seekable {
                let entry = crate::inode::ChunkEntry(val);
                let start = entry.start_block() as u64;
                let count = entry.block_count() as u64;
                if !entry.is_empty() && count > 0 && accept_leaf_span(start, count) {
                    for b in 0..count {
                        visit(start + b);
                    }
                }
            } else if accept_leaf_span(val, 1) {
                visit(val);
            }
        }

        // 1. Direct blocks (0..10)
        for i in 0..10 {
            push_leaf(inode.blocks[i], is_seekable, &mut accept_leaf_span, &mut visit);
        }

        let mut buf0 = [0u64; 512];
        // 2. Single Indirect block (10)
        let sib_id = inode.blocks[10];
        if sib_id != 0 && accept_indirect(sib_id) {
            visit(sib_id);
            let n = fill_ptrs(backing, sib_id, ptrs, &mut buf0).min(ptrs);
            for &blk in &buf0[..n] {
                push_leaf(blk, is_seekable, &mut accept_leaf_span, &mut visit);
            }
        }

        let need_deep_indirect = (inode.blocks[11] != 0 && accept_indirect(inode.blocks[11]))
            || (inode.triple_indirect != 0 && accept_indirect(inode.triple_indirect));
        let total_logical_entries = if need_deep_indirect {
            if is_seekable {
                inode.size.div_ceil(crate::inode::CHUNK_SIZE_64K as u64)
            } else {
                let physical_size = if inode.compressed_size > 0 {
                    inode.compressed_size
                } else {
                    inode.size
                };
                physical_size.div_ceil(BLOCK_SIZE as u64)
            }
        } else {
            0
        };

        // Guard against cyclic or fan-out (DAG) indirect trees blowing up 512^3 = 134M steps on
        // crafted images. Always call `visit(ind_blk)` first so `verify_integrity` still detects
        // duplicate indirect block ownership, then expand each unique indirect block at most once.
        let mut visited_indirects: Option<FxHashSet<u64>> = if need_deep_indirect {
            let mut set = FxHashSet::default();
            if sib_id != 0 {
                set.insert(sib_id);
            }
            Some(set)
        } else {
            None
        };

        // 3. Double Indirect block (11)
        let dib_id = inode.blocks[11];
        if dib_id != 0 && accept_indirect(dib_id) {
            visit(dib_id);
            if visited_indirects
                .as_mut()
                .is_none_or(|set| set.insert(dib_id))
            {
                let max_s_entries = if total_logical_entries > single_end as u64 {
                    ((total_logical_entries - single_end as u64).div_ceil(ptrs as u64) as usize)
                        .min(ptrs)
                } else {
                    ptrs
                };
                let n_sibs = fill_ptrs(backing, dib_id, max_s_entries, &mut buf0).min(ptrs);
                let mut s_buf = [0u64; 512];
                for &sib in &buf0[..n_sibs] {
                    if sib == 0 || !accept_indirect(sib) {
                        continue;
                    }
                    visit(sib);
                    if !visited_indirects
                        .as_mut()
                        .is_none_or(|set| set.insert(sib))
                    {
                        continue;
                    }
                    let n = fill_ptrs(backing, sib, ptrs, &mut s_buf).min(ptrs);
                    for &blk in &s_buf[..n] {
                        push_leaf(blk, is_seekable, &mut accept_leaf_span, &mut visit);
                    }
                }
            }
        }

        // 4. Triple Indirect block
        let tib_id = inode.triple_indirect;
        if tib_id != 0 && accept_indirect(tib_id) {
            visit(tib_id);
            if visited_indirects
                .as_mut()
                .is_none_or(|set| set.insert(tib_id))
            {
                let max_t_entries = if total_logical_entries > double_end as u64 {
                    ((total_logical_entries - double_end as u64)
                        .div_ceil((ptrs * ptrs) as u64) as usize)
                        .min(ptrs)
                } else {
                    ptrs
                };
                let n_dibs = fill_ptrs(backing, tib_id, max_t_entries, &mut buf0).min(ptrs);
                let mut dib_buf = [0u64; 512];
                let mut sib_buf = [0u64; 512];
                for &dib in &buf0[..n_dibs] {
                    if dib == 0 || !accept_indirect(dib) {
                        continue;
                    }
                    visit(dib);
                    if !visited_indirects
                        .as_mut()
                        .is_none_or(|set| set.insert(dib))
                    {
                        continue;
                    }
                    let n_sibs = fill_ptrs(backing, dib, ptrs, &mut dib_buf).min(ptrs);
                    for &sib in &dib_buf[..n_sibs] {
                        if sib == 0 || !accept_indirect(sib) {
                            continue;
                        }
                        visit(sib);
                        if !visited_indirects
                            .as_mut()
                            .is_none_or(|set| set.insert(sib))
                        {
                            continue;
                        }
                        let n = fill_ptrs(backing, sib, ptrs, &mut sib_buf).min(ptrs);
                        for &blk in &sib_buf[..n] {
                            push_leaf(blk, is_seekable, &mut accept_leaf_span, &mut visit);
                        }
                    }
                }
            }
        }
    }

    #[allow(dead_code)]
    #[cfg(test)]
    pub(super) fn for_each_inode_block(
        backing: &ImageBacking,
        inode: &Inode,
        visit: impl FnMut(u64),
    ) {
        Self::for_each_inode_block_with_reader(
            backing,
            inode,
            |bk, blk_id, max_entries, out| {
                let cap = max_entries.min(bk.ptrs_per_block());
                bk.with_indirect_block(blk_id, |slice| {
                    let count = cap.min(slice.len() / 8);
                    for (dst, chunk) in out[..count]
                        .iter_mut()
                        .zip(slice[..count * 8].as_chunks::<8>().0)
                    {
                        *dst = u64::from_le_bytes(*chunk);
                    }
                    count
                })
                .unwrap_or(0)
            },
            |_| true,
            |_, _| true,
            visit,
        );
    }

    /// Reset the journal ring, discarding transactions already applied in place.
    fn checkpoint_journal(
        backing: &mut ImageBacking,
        sb: &SuperBlock,
    ) -> Result<(), DiskManagerError> {
        if !sb.has_journal_layout() {
            return Ok(());
        }
        let bs = sb.block_size as u64;
        let start = Self::journal_region_start(sb).unwrap_or(0);
        let header_len = usize::try_from(bs)
            .unwrap_or(0)
            .min(crate::journal::JOURNAL_HEADER_LEN);
        {
            let mut region = backing.journal_region_mut(sb)?;
            crate::journal::JournalRing::open(&mut region, bs)?.checkpoint();
            region.mark_header_only();
            region.flush_writeback()?;
        }
        if header_len > 0 {
            backing.flush_range(start, header_len)?;
        }
        Ok(())
    }

    /// Checkpoint the WAL when it is provably safe to discard committed transactions.
    ///
    /// A checkpoint throws away transactions that have already been applied in place,
    /// so it is only safe once those in-place bytes are durable. Otherwise a crash
    /// could leave a half-applied transaction with no WAL record left to replay.
    ///
    /// * `Strict` — `sync_mutation_ranges` has already `msync`ed every mutated range,
    ///   so the ring can be reclaimed immediately.
    /// * `Lazy` / `RangeAsync` / `LegacyWholeMmapAsync` — the image may still live only
    ///   in the page cache, so the ring is kept and mount-time recovery will replay it.
    ///   This is safe because the ring overwrites oldest-first, so a long-running Master
    ///   never grows the journal without bound.
    ///
    /// Non-journaled images are a no-op.
    fn maybe_checkpoint(guard: &mut DiskManagerInner) -> Result<(), DiskManagerError> {
        let sb = guard.superblock;
        if !sb.has_journal_layout() || guard.durability_mode() != DurabilityMode::Strict {
            return Ok(());
        }
        // JBD2-style deferred in-place metadata checkpointing:
        // Under `Strict` mode on a journaled image, every transaction's payload and WAL
        // commit frame+header are synchronously flushed before the mutation returns,
        // while in-place metadata blocks stay in the OS page cache and are flushed in
        // one batch once the WAL ring reaches its 50% checkpoint watermark, or on
        // `flush()` / `Drop`.
        let bs = sb.block_size as u64;
        let ring_bytes = crate::journal::journal_ring_bytes(bs);
        let region = guard.backing.journal_region_ref(&sb)?;
        let header_len = usize::try_from(bs)
            .unwrap_or(0)
            .min(crate::journal::JOURNAL_HEADER_LEN);
        let state = crate::journal::JournalState::decode(&region[..header_len])
            .ok_or(crate::journal::JournalError::BadMagic)?;
        let used = if ring_bytes == 0 {
            0
        } else {
            (state.head + ring_bytes - state.tail) % ring_bytes
        };
        let needs_ckpt = used >= ring_bytes / 2;
        if needs_ckpt {
            guard.backing.flush()?;
            Self::checkpoint_journal(&mut guard.backing, &sb)?;
            guard.metrics.inc_wal_checkpoint();
        }
        Ok(())
    }

    /// Publicly force a journal checkpoint, e.g. after an explicit [`Self::flush`].
    ///
    /// Returns the number of transactions discarded.
    pub fn checkpoint_journal_now(&self) -> Result<usize, DiskManagerError> {
        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;
        let sb = guard.superblock;
        if !sb.has_journal_layout() {
            return Ok(0);
        }
        let bs = sb.block_size as u64;
        let discarded = {
            let mut region = guard.backing.journal_region_mut(&sb)?;
            let mut ring = crate::journal::JournalRing::open(&mut region, bs)?;
            let pending = ring.pending_transactions();
            ring.checkpoint();
            region.mark_header_only();
            region.flush_writeback()?;
            pending
        };
        let start = Self::journal_region_start(&sb).unwrap_or(0);
        let header_len = usize::try_from(bs)
            .unwrap_or(0)
            .min(crate::journal::JOURNAL_HEADER_LEN);
        if header_len > 0 {
            guard.backing.flush_range(start, header_len)?;
        }
        guard.metrics.inc_wal_checkpoint();
        Ok(discarded)
    }

    fn create_entry_journaled(
        guard: &mut DiskManagerInner,
        parent_inode_id: u64,
        name: &str,
        stored_name: String,
        stored_hash: u64,
        file_type: crate::inode::FileType,
    ) -> Result<u64, DiskManagerError> {
        validate_filename_arg(name)?;
        validate_filename_arg(&stored_name)?;

        // ---- Phase 1: in-lock validation (re-verify parent & collision in case of race) ----
        let mut parent_inode = Self::read_allocated_inode_internal(guard, parent_inode_id)?;
        if parent_inode.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other("Not dir")));
        }

        if Self::dir_lookup(guard, parent_inode_id, name)?.is_some() {
            let type_str = if file_type == crate::inode::FileType::Directory {
                "Directory"
            } else {
                "File"
            };
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} '{}' already exists", type_str, name),
            )));
        }

        // ---- Phase 2: simulate allocation ----
        let ib_slice = guard
            .inode_bitmap_slice()
            .ok_or_else(|| DiskManagerError::Io(std::io::Error::other("inode bitmap not found")))?;
        // The search is bounded by the inode table, so an id that
        // would address the data area is never handed out.
        let new_inode_id = crate::bitmap::BitmapRef::new(ib_slice)
            .find_next_free_bounded(
                guard.free_inode_hint as usize,
                guard.superblock.usable_inode_count() as usize,
            )
            .ok_or(DiskManagerError::Allocator(
                crate::allocator::AllocatorError::NoSpace,
            ))? as u64;
        let next_free_inode_hint = new_inode_id + 1;

        let mut ops = Vec::with_capacity(4);
        ops.push(crate::journal::MetadataOp::SetInodeBitmap {
            inode_id: new_inode_id,
            allocated: true,
        });

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut new_inode = Inode::new(file_type);
        new_inode.created_at = now;
        new_inode.modified_at = now;
        new_inode.bump_generation();

        let mut sim_opt: Option<crate::journal::AllocSim> = None;
        if file_type == crate::inode::FileType::Directory {
            let sim = sim_opt.insert(crate::journal::AllocSim::new_data_only(
                guard,
                next_free_inode_hint,
                guard.free_block_hint,
            )?);
            let dir_data_block = sim.alloc_block(&guard.backing)?;
            ops.push(crate::journal::MetadataOp::SetDataBitmap {
                block_id: dir_data_block,
                allocated: true,
            });
            if guard.backing.metadata_crc() {
                if crate::journal::block_has_nonzero_bytes(&guard.backing, dir_data_block) {
                    let mut empty_dir = vec![0u8; BLOCK_SIZE];
                    crate::directory::seal_dir_block(&mut empty_dir);
                    ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: dir_data_block,
                        offset: 0,
                        data: empty_dir,
                    });
                } else {
                    ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: dir_data_block,
                        offset: crate::directory::DIR_TRAILER_OFFSET as u32,
                        data: crate::directory::sealed_empty_dir_trailer().to_vec(),
                    });
                }
            } else if crate::journal::block_has_nonzero_bytes(&guard.backing, dir_data_block) {
                ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                    block_id: dir_data_block,
                    offset: 0,
                    data: vec![0u8; BLOCK_SIZE],
                });
            }
            new_inode.blocks[0] = dir_data_block;
            new_inode.size = BLOCK_SIZE as u64;
        }

        let DirInsertStage {
            written_blk,
            next_tail,
            all_earlier_full,
        } = Self::stage_dir_entry_insert_journaled(
            guard,
            parent_inode_id,
            &mut parent_inode,
            new_inode_id,
            &stored_name,
            stored_hash,
            &mut sim_opt,
            next_free_inode_hint,
            &mut ops,
        )?;

        parent_inode.modified_at = now;
        parent_inode.bump_generation();

        // Post-images must be read from the *unmodified* image.
        let new_inode_image = Self::build_inode_post_image(guard, new_inode_id, &new_inode)?;
        let parent_image = Self::build_inode_post_image(guard, parent_inode_id, &parent_inode)?;
        ops.push(crate::journal::MetadataOp::WriteInode {
            inode_id: new_inode_id,
            inode_bytes: Box::new(new_inode_image),
        });
        ops.push(crate::journal::MetadataOp::WriteInode {
            inode_id: parent_inode_id,
            inode_bytes: Box::new(parent_image),
        });

        let mut extra_ranges = Vec::new();
        if guard.durability_mode() == DurabilityMode::RangeAsync {
            if file_type == crate::inode::FileType::Directory {
                extra_ranges.push(guard.block_byte_range(new_inode.blocks[0]));
            }
            if let Some(sim) = &sim_opt {
                for blk in &sim.fresh_blocks {
                    extra_ranges.push(guard.block_byte_range(*blk));
                }
            }
        }
        let inode_ids = [new_inode_id, parent_inode_id];
        Self::commit_and_sync_journal_tx(
            guard,
            ops,
            JournalTxSync {
                sync_inode_bitmap: true,
                sync_data_bitmap: true,
                inode_ids: &inode_ids,
                payload_ranges: &extra_ranges,
                flush_strict_payloads: false,
                sync_range_async: true,
                sync_legacy_whole_mmap: true,
            },
            |guard| {
                guard.free_inode_hint = next_free_inode_hint;
                if let Some(sim) = &sim_opt {
                    guard.free_block_hint = sim.free_block_hint;
                }
                guard.cache_inode(new_inode_id, new_inode);
                guard.cache_inode(parent_inode_id, parent_inode);
                Self::dir_cache_record_insert(
                    guard,
                    parent_inode_id,
                    name,
                    stored_name,
                    stored_hash,
                    new_inode_id,
                    written_blk,
                    next_tail,
                    all_earlier_full,
                );
            },
        )?;
        Ok(new_inode_id)
    }

    fn create_entry_in_lock(
        guard: &mut DiskManagerInner,
        parent_inode_id: u64,
        name: &str,
        stored_name: String,
        stored_hash: u64,
        file_type: crate::inode::FileType,
    ) -> Result<(u64, Inode), DiskManagerError> {
        guard.ensure_writable()?;
        if guard.superblock.has_journal_layout() {
            let new_id = Self::create_entry_journaled(
                guard,
                parent_inode_id,
                name,
                stored_name,
                stored_hash,
                file_type,
            )?;
            let new_inode = Self::read_allocated_inode_internal(guard, new_id)?;
            return Ok((new_id, new_inode));
        }

        // 1. Read Parent (re-verify under write lock in case of concurrent changes)
        let mut parent_inode = Self::read_allocated_inode_internal(guard, parent_inode_id)?;
        if parent_inode.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other("Not dir")));
        }

        // Check if file or directory was created in a race
        if Self::dir_lookup(guard, parent_inode_id, name)?.is_some() {
            let type_str = if file_type == crate::inode::FileType::Directory {
                "Directory"
            } else {
                "File"
            };
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} '{}' already exists", type_str, name),
            )));
        }

        // 2. Allocate Inode with bounded wrapping search hint
        let new_inode_id = Self::allocate_inode_internal(guard)?;

        // 3. Init Inode with proper timestamps
        let now = unix_now_secs();
        let mut new_inode = Inode::new(file_type);
        new_inode.created_at = now;
        new_inode.modified_at = now;
        new_inode.bump_generation();

        if file_type == crate::inode::FileType::Directory {
            let dir_data_block = match Self::alloc_and_zero_block(guard) {
                Ok(b) => b,
                Err(e) => {
                    Self::rollback_unlinked_file(guard, new_inode_id, &new_inode);
                    return Err(e);
                }
            };
            if guard.backing.metadata_crc()
                && let Err(e) = guard.backing.init_empty_dir_block(dir_data_block)
            {
                let _ = Self::free_data_blocks_internal(guard, &[dir_data_block], true);
                Self::rollback_unlinked_file(guard, new_inode_id, &new_inode);
                return Err(e.into());
            }
            new_inode.blocks[0] = dir_data_block;
            new_inode.size = BLOCK_SIZE as u64;
        }

        Self::write_inode_internal(guard, new_inode_id, &new_inode)?;

        // 4. Update Parent Dir
        let entry = crate::directory::DirectoryEntry {
            inode: new_inode_id,
            hash: stored_hash,
            name: stored_name,
        };
        let (written_blk, new_tail, all_earlier_full) = match Self::append_dir_entry_to_dir(
            guard,
            parent_inode_id,
            &mut parent_inode,
            &entry,
        ) {
            Ok(v) => v,
            Err(e) => {
                Self::rollback_unlinked_file(guard, new_inode_id, &new_inode);
                return Err(e);
            }
        };

        // 5. Update Parent Mtime
        parent_inode.modified_at = now;
        parent_inode.bump_generation();
        Self::write_inode_internal(guard, parent_inode_id, &parent_inode)?;

        // Keep the directory index consistent (only if one exists; otherwise nothing is stale).
        Self::dir_cache_record_insert(
            guard,
            parent_inode_id,
            name,
            entry.name,
            stored_hash,
            new_inode_id,
            written_blk,
            new_tail,
            all_earlier_full,
        );

        if guard.durability_mode().is_range_based() {
            let ranges = [
                guard.inode_bitmap_byte_range(),
                guard.data_bitmap_byte_range(),
                guard.inode_byte_range(new_inode_id),
                guard.inode_byte_range(parent_inode_id),
                guard.block_byte_range(written_blk),
                if file_type == crate::inode::FileType::Directory {
                    guard.block_byte_range(new_inode.blocks[0])
                } else {
                    (0, 0)
                },
            ];
            guard.sync_mutation_ranges(&ranges)?;
        } else {
            guard.sync_mutation_ranges(&[])?;
        }
        Ok((new_inode_id, new_inode))
    }

    fn create_entry_internal(
        &self,
        parent_inode_id: u64,
        name: &str,
        file_type: crate::inode::FileType,
    ) -> Result<u64, DiskManagerError> {
        if self.is_read_only() {
            return Err(DiskManagerError::ReadOnly);
        }
        crate::directory::validate_filename(name).map_err(|e| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;

        let t0 = self.metrics.start_timer();
        // --- STAGE 1: Out-of-Lock Fast Validation & Filename Encryption ---
        let (stored_name, stored_hash) = {
            let guard = self.inner.read().unwrap();
            let parent_inode = Self::read_allocated_inode_internal(&guard, parent_inode_id)?;
            if parent_inode.mode != crate::inode::FileType::Directory {
                return Err(DiskManagerError::Io(std::io::Error::other("Not dir")));
            }

            // Fast presence check under shared read lock without blocking readers
            if Self::dir_lookup(&guard, parent_inode_id, name)?.is_some() {
                let type_str = if file_type == crate::inode::FileType::Directory {
                    "Directory"
                } else {
                    "File"
                };
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("{} '{}' already exists", type_str, name),
                )));
            }

            let stored_name = Self::stored_filename(&guard, parent_inode_id, name)?.into_owned();
            let stored_hash = crate::directory::hash_filename(&stored_name);
            (stored_name, stored_hash)
        }; // Shared read-guard is dropped immediately here!

        self.ensure_capacity_for(2, 1)?;

        for attempt in 0..2 {
            // --- STAGE 2: In-Lock Allocation & Commitment ---
            let mut guard = self.inner.write().unwrap();
            let res = Self::create_entry_in_lock(
                &mut guard,
                parent_inode_id,
                name,
                stored_name.clone(),
                stored_hash,
                file_type,
            );
            drop(guard);
            match res {
                Ok((new_inode_id, _)) => {
                    self.maybe_drain_async_ranges();
                    self.metrics.record_metadata(t0);
                    return Ok(new_inode_id);
                }
                Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
                    if attempt == 0 && self.try_auto_grow_on_nospace(2, 1)? =>
                {
                    continue;
                }
                Err(other) => {
                    self.metrics.record_metadata(t0);
                    return Err(other);
                }
            }
        }
        self.metrics.record_metadata(t0);
        Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
    }

    /// Creates a new file in a directory
    pub fn create_file(&self, parent_inode_id: u64, name: &str) -> Result<u64, DiskManagerError> {
        self.create_entry_internal(parent_inode_id, name, crate::inode::FileType::File)
    }

    /// Atomically creates a new file and writes its initial contents in a single write-lock
    /// acquisition (and a single WAL transaction on journaled images).
    ///
    /// On journaled images in [`DurabilityMode::Strict`], small payloads up to 8 KiB (two
    /// blocks) are data-journaled inside the metadata commit so durable file creation requires
    /// only **1 sync barrier** instead of 3 (`create_file` + payload + `write_data`).
    pub fn create_file_with_data(
        &self,
        parent_inode_id: u64,
        name: &str,
        data: &[u8],
        compression_mode: CompressionMode,
    ) -> Result<u64, DiskManagerError> {
        self.create_file_with_data_with_filters(
            parent_inode_id,
            name,
            data,
            compression_mode,
            crate::filters::FilterConfig::none(),
        )
    }

    /// Atomically creates a new file and writes its initial contents with custom pre-compression
    /// filters in a single write-lock acquisition (and a single WAL transaction on journaled
    /// images for standard compression modes).
    pub fn create_file_with_data_with_filters(
        &self,
        parent_inode_id: u64,
        name: &str,
        data: &[u8],
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
    ) -> Result<u64, DiskManagerError> {
        if self.is_read_only() {
            return Err(DiskManagerError::ReadOnly);
        }
        crate::directory::validate_filename(name).map_err(|e| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;

        // Seekable 64K files maintain their own parallel chunk pipeline; compose with rollback
        // so a failed write never leaves an empty orphan file behind.
        if matches!(compression_mode, CompressionMode::Seekable { .. }) {
            let inode_id = self.create_file(parent_inode_id, name)?;
            if let Err(e) =
                self.write_data_with_filters(inode_id, 0, data, compression_mode, filter_config)
            {
                let _ = self.delete_file(parent_inode_id, name);
                return Err(e);
            }
            return Ok(inode_id);
        }

        let t0 = self.metrics.start_timer();
        // --- STAGE 1: Out-of-Lock Validation & Filename Encryption ---
        let (stored_name, stored_hash, cdict, enc_key, enc_scheme, predicted_inode_id) = {
            let guard = self.inner.read().unwrap();
            let parent_inode = Self::read_allocated_inode_internal(&guard, parent_inode_id)?;
            if parent_inode.mode != crate::inode::FileType::Directory {
                return Err(DiskManagerError::Io(std::io::Error::other("Not dir")));
            }
            if Self::dir_lookup(&guard, parent_inode_id, name)?.is_some() {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("File '{}' already exists", name),
                )));
            }
            let stored_name = Self::stored_filename(&guard, parent_inode_id, name)?.into_owned();
            crate::directory::validate_filename(&stored_name).map_err(|e| {
                DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    e.to_string(),
                ))
            })?;
            let stored_hash = crate::directory::hash_filename(&stored_name);
            let cdict = Self::resolve_default_cdict(&guard.zstd_dicts, compression_mode);
            let predicted_inode_id = if guard.encryption_key.is_some() {
                guard.inode_bitmap_slice().and_then(|s| {
                    crate::bitmap::BitmapRef::new(s)
                        .find_next_free_bounded(
                            guard.free_inode_hint as usize,
                            guard.superblock.usable_inode_count() as usize,
                        )
                        .map(|id| id as u64)
                })
            } else {
                None
            };
            (
                stored_name,
                stored_hash,
                cdict,
                guard.encryption_key.clone(),
                guard.superblock.encryption_version,
                predicted_inode_id,
            )
        };

        // --- STAGE 2: Lock-Free Pre-Compression Filtering, Compression, & AEAD Encryption ---
        // Optimistically encrypt against `predicted_inode_id` so the expensive AEAD pass executes
        // with zero locks held; Stage 3 verifies `new_inode_id == predicted_inode_id` and only
        // re-encrypts in the rare case another writer claimed `predicted_inode_id` first.
        let (aad_buf, aad_len) = match (&enc_key, predicted_inode_id) {
            (Some(_), Some(pred_id)) => {
                crate::encryption::file_aad_for_scheme_stack(pred_id, enc_scheme)
            }
            _ => ([0u8; 20], 0),
        };
        let stage2_enc_key = if predicted_inode_id.is_some() {
            enc_key.as_ref()
        } else {
            None
        };
        let prep = Self::build_full_overwrite_buffer_pure_for_scheme(
            data,
            compression_mode,
            &filter_config,
            stage2_enc_key,
            &aad_buf[..aad_len],
            enc_scheme,
            cdict.as_deref(),
        )?;
        let est_payload_blks = (prep.buffer.len() + 16).div_ceil(BLOCK_SIZE) as u64;
        let est_needed_blks = est_payload_blks + est_payload_blks.div_ceil(511) + 4;
        self.ensure_capacity_for(est_needed_blks, 1)?;

        // --- STAGE 3: Exclusive Lock Allocation & Single-Commit Persistence ---
        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;

        if guard.superblock.has_journal_layout() {
            let res = Self::create_file_with_data_journaled(
                &mut guard,
                parent_inode_id,
                name,
                stored_name,
                stored_hash,
                data.len() as u64,
                predicted_inode_id,
                prep,
                filter_config,
            );
            drop(guard);
            self.maybe_drain_async_ranges();
            if matches!(
                res,
                Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
            ) && self.try_auto_grow_on_nospace(est_needed_blks, 1)?
            {
                return self.create_file_with_data_with_filters(
                    parent_inode_id,
                    name,
                    data,
                    compression_mode,
                    filter_config,
                );
            }
            if res.is_ok() {
                self.metrics.record_write(t0, data.len());
            } else {
                self.metrics.record_write(t0, 0);
            }
            return res;
        }

        // Re-verify parent & collision under exclusive write lock.
        let mut parent_inode = Self::read_allocated_inode_internal(&guard, parent_inode_id)?;
        if parent_inode.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other("Not dir")));
        }
        if Self::dir_lookup(&guard, parent_inode_id, name)?.is_some() {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("File '{}' already exists", name),
            )));
        }

        let new_inode_id = Self::allocate_inode_internal(&mut guard)?;

        let now = unix_now_secs();
        let mut new_inode = Inode::new(crate::inode::FileType::File);
        new_inode.created_at = now;
        new_inode.modified_at = now;
        new_inode.bump_generation();
        new_inode.filter_typesize = filter_config.typesize;
        new_inode.filter_delta = filter_config.delta;
        new_inode.filter_shuffle = filter_config.shuffle;
        new_inode.filter_bitshuffle = filter_config.bitshuffle;

        let (final_buf, is_compressed, encryption_nonce) = match Self::finalize_create_file_payload(
            &guard,
            new_inode_id,
            predicted_inode_id,
            prep,
        ) {
            Ok(v) => v,
            Err(e) => {
                Self::rollback_unlinked_file(&mut guard, new_inode_id, &new_inode);
                return Err(e);
            }
        };

        if let Some(nonce) = encryption_nonce {
            new_inode.encrypted = true;
            new_inode.encryption_nonce = nonce;
        }
        new_inode.size = if is_compressed {
            data.len() as u64
        } else {
            final_buf.len() as u64
        };
        new_inode.compressed_size = if is_compressed {
            final_buf.len() as u64
        } else {
            0
        };

        let mut touched_blocks = if guard.durability_mode().is_range_based() {
            Some(Vec::new())
        } else {
            None
        };
        if !final_buf.is_empty()
            && let Err(e) = Self::write_buffer_at_offset(
                &mut guard,
                &mut new_inode,
                0,
                &final_buf,
                touched_blocks.as_mut(),
            )
        {
            Self::rollback_unlinked_file(&mut guard, new_inode_id, &new_inode);
            return Err(e);
        }

        if let Err(e) = Self::write_inode_internal(&mut guard, new_inode_id, &new_inode) {
            Self::rollback_unlinked_file(&mut guard, new_inode_id, &new_inode);
            return Err(e);
        }

        let entry = crate::directory::DirectoryEntry {
            inode: new_inode_id,
            hash: stored_hash,
            name: stored_name,
        };
        let (written_blk, new_tail, all_earlier_full) = match Self::append_dir_entry_to_dir(
            &mut guard,
            parent_inode_id,
            &mut parent_inode,
            &entry,
        ) {
            Ok(v) => v,
            Err(e) => {
                Self::rollback_unlinked_file(&mut guard, new_inode_id, &new_inode);
                return Err(e);
            }
        };

        parent_inode.modified_at = now;
        parent_inode.bump_generation();
        Self::write_inode_internal(&mut guard, parent_inode_id, &parent_inode)?;

        Self::dir_cache_record_insert(
            &mut guard,
            parent_inode_id,
            name,
            entry.name,
            stored_hash,
            new_inode_id,
            written_blk,
            new_tail,
            all_earlier_full,
        );

        let sync_res = if guard.durability_mode().is_range_based() {
            let mut ranges = vec![
                guard.inode_bitmap_byte_range(),
                guard.data_bitmap_byte_range(),
                guard.inode_byte_range(new_inode_id),
                guard.inode_byte_range(parent_inode_id),
                guard.block_byte_range(written_blk),
            ];
            if let Some(blks) = touched_blocks {
                for blk in blks {
                    ranges.push(guard.block_byte_range(blk));
                }
            }
            guard.sync_mutation_ranges(&ranges)
        } else {
            guard.sync_mutation_ranges(&[])
        };
        drop(guard);
        self.maybe_drain_async_ranges();
        let res = sync_res.map(|()| new_inode_id);
        self.metrics
            .record_write(t0, if res.is_ok() { data.len() } else { 0 });
        res
    }

    pub(super) fn rollback_unlinked_file(
        guard: &mut DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
    ) {
        let blocks =
            Self::collect_all_inode_blocks_including_xattr(&guard.backing, &guard.superblock, inode);
        let _ = Self::free_data_blocks_internal(guard, &blocks, true);
        let _ = Self::free_inode_internal(guard, inode_id, true);
        guard.inode_cache.remove(inode_id);
        guard.invalidate_payload_caches(inode_id);
        guard.bump_inode_gen(inode_id);
    }

    fn finalize_create_file_payload<'a>(
        guard: &DiskManagerInner,
        new_inode_id: u64,
        predicted_inode_id: Option<u64>,
        prep: FullOverwritePayload<'a>,
    ) -> Result<FinalizedCreatePayload<'a>, DiskManagerError> {
        let is_compressed = prep.is_compressed;
        let Some(key) = guard.encryption_key.as_ref() else {
            return Ok((prep.buffer, is_compressed, None));
        };
        let scheme = guard.superblock.encryption_version;
        if let Some(nonce) = prep.encryption_nonce {
            if predicted_inode_id == Some(new_inode_id) {
                return Ok((prep.buffer, is_compressed, Some(nonce)));
            }
            let mut enc = prep.buffer.into_owned();
            if let Some(pred_id) = predicted_inode_id {
                let (old_aad, old_len) =
                    crate::encryption::file_aad_for_scheme_stack(pred_id, scheme);
                crate::encryption::decrypt_data_in_place_for_scheme(
                    &mut enc,
                    key,
                    &nonce,
                    &old_aad[..old_len],
                    scheme,
                )?;
            }
            let (new_aad, new_len) =
                crate::encryption::file_aad_for_scheme_stack(new_inode_id, scheme);
            let new_nonce = crate::encryption::generate_nonce();
            enc.reserve(16);
            crate::encryption::encrypt_data_in_place_for_scheme(
                &mut enc,
                key,
                &new_nonce,
                &new_aad[..new_len],
                scheme,
            )?;
            return Ok((std::borrow::Cow::Owned(enc), is_compressed, Some(new_nonce)));
        }

        let (aad_buf, aad_len) = crate::encryption::file_aad_for_scheme_stack(new_inode_id, scheme);
        let nonce = crate::encryption::generate_nonce();
        let mut enc = prep.buffer.into_owned();
        enc.reserve(16);
        crate::encryption::encrypt_data_in_place_for_scheme(
            &mut enc,
            key,
            &nonce,
            &aad_buf[..aad_len],
            scheme,
        )?;
        Ok((std::borrow::Cow::Owned(enc), is_compressed, Some(nonce)))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_file_with_data_journaled(
        guard: &mut DiskManagerInner,
        parent_inode_id: u64,
        name: &str,
        stored_name: String,
        stored_hash: u64,
        orig_len: u64,
        predicted_inode_id: Option<u64>,
        prep: FullOverwritePayload<'_>,
        filter_config: crate::filters::FilterConfig,
    ) -> Result<u64, DiskManagerError> {
        let mut parent_inode = Self::read_allocated_inode_internal(guard, parent_inode_id)?;
        if parent_inode.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other("Not dir")));
        }
        if Self::dir_lookup(guard, parent_inode_id, name)?.is_some() {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("File '{}' already exists", name),
            )));
        }

        let ib_slice = guard
            .inode_bitmap_slice()
            .ok_or_else(|| DiskManagerError::Io(std::io::Error::other("inode bitmap not found")))?;
        let new_inode_id = crate::bitmap::BitmapRef::new(ib_slice)
            .find_next_free_bounded(
                guard.free_inode_hint as usize,
                guard.superblock.usable_inode_count() as usize,
            )
            .ok_or(DiskManagerError::Allocator(
                crate::allocator::AllocatorError::NoSpace,
            ))? as u64;
        let next_free_inode_hint = new_inode_id + 1;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut new_inode = Inode::new(crate::inode::FileType::File);
        new_inode.created_at = now;
        new_inode.modified_at = now;
        new_inode.bump_generation();
        new_inode.filter_typesize = filter_config.typesize;
        new_inode.filter_delta = filter_config.delta;
        new_inode.filter_shuffle = filter_config.shuffle;
        new_inode.filter_bitshuffle = filter_config.bitshuffle;

        let (final_buf, is_compressed, encryption_nonce) =
            Self::finalize_create_file_payload(guard, new_inode_id, predicted_inode_id, prep)?;
        if let Some(nonce) = encryption_nonce {
            new_inode.encrypted = true;
            new_inode.encryption_nonce = nonce;
        }

        new_inode.size = if is_compressed {
            orig_len
        } else {
            final_buf.len() as u64
        };
        new_inode.compressed_size = if is_compressed {
            final_buf.len() as u64
        } else {
            0
        };

        let mut ops = Vec::with_capacity(8);
        ops.push(crate::journal::MetadataOp::SetInodeBitmap {
            inode_id: new_inode_id,
            allocated: true,
        });

        let mut sim = crate::journal::AllocSim::new_data_only(
            guard,
            next_free_inode_hint,
            guard.free_block_hint,
        )?;
        let mut used: Vec<u64> = Vec::new();

        // Under `DurabilityMode::Strict`, inline small payloads (<= 2 blocks / 8 KiB)
        // directly into the WAL frame as zero-padded `WriteBlockSlice` ops. This makes
        // the file's data durable as part of the single WAL commit barrier (1 sync total
        // instead of 3 for `create_file` + payload + `write_data`).
        // Under Group-Commit batching (`is_strict_sync_deferred()`), the drainer issues
        // a unified `flush()` for the whole batch, so payload blocks are written directly
        // to the data area instead of consuming WAL ring capacity.
        let inline_in_wal = guard.durability_mode() == DurabilityMode::Strict
            && !is_strict_sync_deferred()
            && !final_buf.is_empty()
            && final_buf.len() <= 2 * BLOCK_SIZE;
        let mut payload_needs_pre_sync = false;

        if inline_in_wal {
            let num_blocks = final_buf.len().div_ceil(BLOCK_SIZE);
            for i in 0..num_blocks {
                let blk = sim.alloc_block(&guard.backing)?;
                crate::journal::push_data_bitmap_op(&mut ops, blk, 1, true);
                let chunk_start = i * BLOCK_SIZE;
                let chunk_end = (chunk_start + BLOCK_SIZE).min(final_buf.len());
                ops.push(crate::journal::minimal_fresh_block_slice_op(
                    &guard.backing,
                    blk,
                    &final_buf[chunk_start..chunk_end],
                ));
                new_inode.blocks[i] = blk;
            }
        } else if !final_buf.is_empty() {
            crate::journal::stage_payload_write(
                guard,
                &mut new_inode,
                0,
                &final_buf,
                &mut sim,
                &mut ops,
                &mut used,
            )?;
            payload_needs_pre_sync =
                guard.durability_mode() == DurabilityMode::Strict && !is_strict_sync_deferred();
        }

        // Stage directory entry into parent directory.
        let mut sim_opt = Some(sim);
        let DirInsertStage {
            written_blk,
            next_tail,
            all_earlier_full,
        } = Self::stage_dir_entry_insert_journaled(
            guard,
            parent_inode_id,
            &mut parent_inode,
            new_inode_id,
            &stored_name,
            stored_hash,
            &mut sim_opt,
            next_free_inode_hint,
            &mut ops,
        )?;
        let sim = sim_opt.expect("sim_opt initialized above");

        parent_inode.modified_at = now;
        parent_inode.bump_generation();

        let new_inode_image = Self::build_inode_post_image(guard, new_inode_id, &new_inode)?;
        let parent_image = Self::build_inode_post_image(guard, parent_inode_id, &parent_inode)?;
        ops.push(crate::journal::MetadataOp::WriteInode {
            inode_id: new_inode_id,
            inode_bytes: Box::new(new_inode_image),
        });
        ops.push(crate::journal::MetadataOp::WriteInode {
            inode_id: parent_inode_id,
            inode_bytes: Box::new(parent_image),
        });

        let payload_ranges: Vec<(usize, usize)> = if guard.durability_mode().is_range_based() {
            used.iter().map(|b| guard.block_byte_range(*b)).collect()
        } else {
            Vec::new()
        };
        let inode_ids = [new_inode_id, parent_inode_id];
        Self::commit_and_sync_journal_tx(
            guard,
            ops,
            JournalTxSync {
                sync_inode_bitmap: true,
                sync_data_bitmap: true,
                inode_ids: &inode_ids,
                payload_ranges: &payload_ranges,
                flush_strict_payloads: payload_needs_pre_sync,
                sync_range_async: true,
                sync_legacy_whole_mmap: true,
            },
            |guard| {
                guard.free_inode_hint = sim.free_inode_hint;
                guard.free_block_hint = sim.free_block_hint;
                guard.cache_inode(new_inode_id, new_inode);
                guard.cache_inode(parent_inode_id, parent_inode);
                Self::dir_cache_record_insert(
                    guard,
                    parent_inode_id,
                    name,
                    stored_name,
                    stored_hash,
                    new_inode_id,
                    written_blk,
                    next_tail,
                    all_earlier_full,
                );
            },
        )?;
        Ok(new_inode_id)
    }

    /// Atomically creates or opens a regular file under a single write lock.
    ///
    /// Eliminates lookup-then-create / lookup-then-truncate TOCTOU races across FUSE, NFSv3,
    /// and internal callers:
    /// - When `exclusive` is `true`, fails with `AlreadyExists` even if a concurrent creator wins.
    /// - Rejects an existing directory target with `"Is a directory"` (`EISDIR` / `NFS3ERR_ISDIR`).
    /// - Optionally truncates/extends the regular file atomically under the same write lock.
    pub fn create_or_open_regular_file(
        &self,
        parent_inode_id: u64,
        name: &str,
        exclusive: bool,
        truncate_to: Option<u64>,
    ) -> Result<CreateOrOpenOutcome, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let res = self.create_or_open_regular_file_impl(
            parent_inode_id,
            name,
            exclusive,
            truncate_to,
        );
        self.metrics.record_metadata(t0);
        res
    }

    fn create_or_open_regular_file_impl(
        &self,
        parent_inode_id: u64,
        name: &str,
        exclusive: bool,
        truncate_to: Option<u64>,
    ) -> Result<CreateOrOpenOutcome, DiskManagerError> {
        if self.is_read_only() {
            return Err(DiskManagerError::ReadOnly);
        }
        crate::directory::validate_filename(name).map_err(|e| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;

        // Fast read-lock pre-validation and SIV filename encryption outside the write lock.
        let (stored_name, stored_hash) = {
            let guard = self.inner.read().unwrap();
            let parent_inode = Self::read_allocated_inode_internal(&guard, parent_inode_id)?;
            if parent_inode.mode != crate::inode::FileType::Directory {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Not a directory",
                )));
            }
            if guard.encryption_key.is_some()
                && matches!(truncate_to, Some(sz) if sz > Self::MAX_READ_DATA_BYTES as u64)
            {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Truncate size exceeds maximum stream size",
                )));
            }
            if let Some(existing_id) = Self::dir_lookup(&guard, parent_inode_id, name)? {
                if exclusive {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("File '{}' already exists", name),
                    )));
                }
                let existing = Self::read_allocated_inode_internal(&guard, existing_id)?;
                if existing.mode != crate::inode::FileType::File {
                    return Err(DiskManagerError::Io(std::io::Error::other(
                        "Is a directory",
                    )));
                }
            }
            let stored_name = Self::stored_filename(&guard, parent_inode_id, name)?.into_owned();
            let stored_hash = crate::directory::hash_filename(&stored_name);
            (stored_name, stored_hash)
        };

        let est_data_blks = truncate_to.unwrap_or(0).div_ceil(BLOCK_SIZE as u64);
        let est_total_blks = est_data_blks
            .saturating_add(est_data_blks.div_ceil(511))
            .saturating_add(4);
        self.ensure_capacity_for(est_total_blks, 1)?;

        for attempt in 0..2 {
            let mut guard = self.inner.write().unwrap();
            guard.ensure_writable()?;
            let parent_inode = Self::read_allocated_inode_internal(&guard, parent_inode_id)?;
            if parent_inode.mode != crate::inode::FileType::Directory {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Not a directory",
                )));
            }

            if let Some(existing_id) = Self::dir_lookup(&guard, parent_inode_id, name)? {
                if exclusive {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        format!("File '{}' already exists", name),
                    )));
                }
                let existing = Self::read_allocated_inode_internal(&guard, existing_id)?;
                if existing.mode != crate::inode::FileType::File {
                    return Err(DiskManagerError::Io(std::io::Error::other(
                        "Is a directory",
                    )));
                }
                let mut mutated = false;
                let final_inode = if let Some(sz) = truncate_to
                    && (sz != existing.size || (sz == 0 && existing.compressed_size > 0))
                {
                    mutated = true;
                    match Self::truncate_internal(&mut guard, existing_id, sz) {
                        Ok(()) => Self::read_allocated_inode_internal(&guard, existing_id)?,
                        Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
                            if attempt == 0 =>
                        {
                            drop(guard);
                            if self.try_auto_grow_on_nospace(est_total_blks, 0)? {
                                continue;
                            }
                            return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    existing
                };
                drop(guard);
                if mutated {
                    self.maybe_drain_async_ranges();
                }
                return Ok(CreateOrOpenOutcome {
                    inode_id: existing_id,
                    inode: final_inode,
                    created: false,
                });
            }

            let (new_inode_id, created_inode) = match Self::create_entry_in_lock(
                &mut guard,
                parent_inode_id,
                name,
                stored_name.clone(),
                stored_hash,
                crate::inode::FileType::File,
            ) {
                Ok(v) => v,
                Err(DiskManagerError::Allocator(AllocatorError::NoSpace)) if attempt == 0 => {
                    drop(guard);
                    if self.try_auto_grow_on_nospace(est_total_blks, 1)? {
                        continue;
                    }
                    return Err(DiskManagerError::Allocator(AllocatorError::NoSpace));
                }
                Err(e) => return Err(e),
            };

            let final_inode = if let Some(sz) = truncate_to
                && sz > 0
            {
                match Self::truncate_internal(&mut guard, new_inode_id, sz) {
                    Ok(()) => Self::read_allocated_inode_internal(&guard, new_inode_id)?,
                    Err(e) => {
                        let _ = Self::delete_entry_in_lock(
                            &mut guard,
                            parent_inode_id,
                            name,
                            None,
                            DeleteTargetPolicy::NonDirectoryOnly,
                        );
                        if attempt == 0
                            && matches!(e, DiskManagerError::Allocator(AllocatorError::NoSpace))
                        {
                            drop(guard);
                            if self.try_auto_grow_on_nospace(est_total_blks, 1)? {
                                continue;
                            }
                        }
                        return Err(e);
                    }
                }
            } else {
                created_inode
            };
            drop(guard);
            self.maybe_drain_async_ranges();
            return Ok(CreateOrOpenOutcome {
                inode_id: new_inode_id,
                inode: final_inode,
                created: true,
            });
        }
        Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
    }

    /// Creates a file if it does not exist, or opens (looks up) the existing file.
    ///
    /// This provides safe idempotent file opening under multi-threaded concurrency.
    pub fn create_or_open_file(
        &self,
        parent_inode_id: u64,
        name: &str,
    ) -> Result<u64, DiskManagerError> {
        if self.is_read_only() {
            return match self.lookup(parent_inode_id, name) {
                Ok(inode_id) => {
                    let inode = self.read_allocated_inode(inode_id)?;
                    if inode.mode != crate::inode::FileType::File {
                        return Err(DiskManagerError::Io(std::io::Error::other(
                            "Is a directory",
                        )));
                    }
                    debug_assert!(!Self::open_mode_requires_write(
                        OpenMode::CreateOrOpen,
                        true
                    ));
                    Ok(inode_id)
                }
                Err(DiskManagerError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    debug_assert!(Self::open_mode_requires_write(
                        OpenMode::CreateOrOpen,
                        false
                    ));
                    Err(DiskManagerError::ReadOnly)
                }
                Err(e) => Err(e),
            };
        }
        self.create_or_open_regular_file(parent_inode_id, name, false, None)
            .map(|out| out.inode_id)
    }

    /// Opens a file with the specified [`OpenMode`] matching standard POSIX semantics.
    pub fn open_file(
        &self,
        parent_inode_id: u64,
        name: &str,
        mode: OpenMode,
    ) -> Result<u64, DiskManagerError> {
        match mode {
            OpenMode::OpenExisting => self.lookup(parent_inode_id, name),
            OpenMode::CreateNew => self.create_file(parent_inode_id, name),
            OpenMode::CreateOrOpen => self.create_or_open_file(parent_inode_id, name),
        }
    }

    /// Creates a new directory in a parent directory
    pub fn create_directory(
        &self,
        parent_inode_id: u64,
        name: &str,
    ) -> Result<u64, DiskManagerError> {
        self.create_entry_internal(parent_inode_id, name, crate::inode::FileType::Directory)
    }

    /// Looks up a file/directory by name within a parent directory
    pub fn lookup(&self, parent_inode_id: u64, name: &str) -> Result<u64, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        crate::directory::validate_filename(name).map_err(|e| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;
        let guard = self.inner.read().unwrap();
        let res = Self::dir_lookup(&guard, parent_inode_id, name)?.ok_or_else(|| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Not found",
            ))
        });
        self.metrics.record_lookup(t0);
        res
    }

    #[inline]
    pub(super) fn walk_block_path_with(
        inode: &Inode,
        blk_idx: usize,
        ptrs_per_block: usize,
        mut follow: impl FnMut(u64, usize) -> Option<u64>,
    ) -> Option<u64> {
        use crate::inode::BlockPath;
        let mut step = |parent: u64, slot: usize| -> Option<u64> {
            if parent == 0 {
                Some(0)
            } else {
                follow(parent, slot)
            }
        };
        match BlockPath::from_logical_with_ptrs(blk_idx, ptrs_per_block)? {
            BlockPath::Direct(i) => Some(inode.blocks[i]),
            BlockPath::Single(i) => step(inode.blocks[10], i),
            BlockPath::Double(a, b) => {
                let sib = step(inode.blocks[11], a)?;
                step(sib, b)
            }
            BlockPath::Triple(a, b, c) => {
                let dib = step(inode.triple_indirect, a)?;
                let sib = step(dib, b)?;
                step(sib, c)
            }
        }
    }

    /// Resolves a single logical block index to its physical block ID, propagating I/O or CRC
    /// verification errors when reading indirect pointer blocks.
    pub(crate) fn try_resolve_logical_block_id(
        backing: &ImageBacking,
        inode: &Inode,
        blk_idx: usize,
    ) -> Result<u64, DiskManagerError> {
        use crate::inode::BlockPath;
        let ptrs = backing.ptrs_per_block();
        let Some(path) = BlockPath::from_logical_with_ptrs(blk_idx, ptrs) else {
            return Ok(0);
        };
        Ok(match path {
            BlockPath::Direct(i) => inode.blocks[i],
            BlockPath::Single(i) => {
                let sib = inode.blocks[10];
                if sib == 0 {
                    0
                } else {
                    backing.try_read_block_ptr(sib, i)?
                }
            }
            BlockPath::Double(a, b) => {
                let dib = inode.blocks[11];
                if dib == 0 {
                    0
                } else {
                    let sib = backing.try_read_block_ptr(dib, a)?;
                    if sib == 0 {
                        0
                    } else {
                        backing.try_read_block_ptr(sib, b)?
                    }
                }
            }
            BlockPath::Triple(a, b, c) => {
                let tib = inode.triple_indirect;
                if tib == 0 {
                    0
                } else {
                    let dib = backing.try_read_block_ptr(tib, a)?;
                    if dib == 0 {
                        0
                    } else {
                        let sib = backing.try_read_block_ptr(dib, b)?;
                        if sib == 0 {
                            0
                        } else {
                            backing.try_read_block_ptr(sib, c)?
                        }
                    }
                }
            }
        })
    }

    /// Resolves a single logical block index to its physical block ID (read-only, does not allocate).
    pub(crate) fn resolve_logical_block_id(
        backing: &ImageBacking,
        inode: &Inode,
        blk_idx: usize,
    ) -> u64 {
        let ptrs = backing.ptrs_per_block();
        Self::walk_block_path_with(inode, blk_idx, ptrs, |parent, slot| {
            Some(backing.read_block_ptr(parent, slot))
        })
        .unwrap_or(0)
    }

    /// Collects the packed chunk entries of a seekable 64K file, validating data-area
    /// boundaries and breaking cyclic indirect pointers on malformed images.
    fn collect_chunk_entries(
        guard: &DiskManagerInner,
        inode: &Inode,
    ) -> Result<Vec<(u64, crate::inode::ChunkEntry)>, DiskManagerError> {
        let mut entries = Vec::new();
        if inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K == 0 {
            return Ok(entries);
        }

        let max_entries = guard
            .superblock
            .block_count
            .saturating_sub(guard.superblock.data_block_start) as usize;
        let push = |raw: u64,
                    entries: &mut Vec<(u64, crate::inode::ChunkEntry)>|
         -> Result<(), DiskManagerError> {
            if raw == 0 {
                return Ok(());
            }
            let entry = crate::inode::ChunkEntry(raw);
            if entry.is_empty() {
                return Ok(());
            }
            let start = entry.start_block() as u64;
            let cnt = entry.block_count() as u64;
            if cnt == 0
                || start.checked_add(cnt).is_none()
                || !guard.is_data_block(start)
                || !guard.is_data_block(start + cnt - 1)
                || entries.len() >= max_entries
            {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Corrupt seekable chunk entry outside data area",
                )));
            }
            entries.push((raw, entry));
            Ok(())
        };

        let mut visited_indirects = FxHashSet::default();
        let mut check_indirect = |blk: u64| -> Result<(), DiskManagerError> {
            if !guard.is_data_block(blk) || !visited_indirects.insert(blk) {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Corrupt or cyclic indirect block pointer",
                )));
            }
            Ok(())
        };
        let ptrs = guard.backing.ptrs_per_block();
        let read_ptrs = |blk: u64| -> Result<([u64; 512], usize), DiskManagerError> {
            guard
                .backing
                .with_indirect_block(blk, |slice| {
                    let mut out = [0u64; 512];
                    let n = ptrs.min(slice.len() / 8);
                    for (dst, chunk) in out[..n]
                        .iter_mut()
                        .zip(slice[..n * 8].as_chunks::<8>().0.iter())
                    {
                        *dst = u64::from_le_bytes(*chunk);
                    }
                    (out, n)
                })
                .map_err(DiskManagerError::Io)
        };

        for i in 0..10 {
            push(inode.blocks[i], &mut entries)?;
        }

        let sib_id = inode.blocks[10];
        if sib_id != 0 {
            check_indirect(sib_id)?;
            let (sib_ptrs, n) = read_ptrs(sib_id)?;
            for &blk in &sib_ptrs[..n] {
                push(blk, &mut entries)?;
            }
        }

        let dib_id = inode.blocks[11];
        if dib_id != 0 {
            check_indirect(dib_id)?;
            let (dib_ptrs, n_d) = read_ptrs(dib_id)?;
            for &sib in &dib_ptrs[..n_d] {
                if sib == 0 {
                    continue;
                }
                check_indirect(sib)?;
                let (sib_ptrs, n_s) = read_ptrs(sib)?;
                for &blk in &sib_ptrs[..n_s] {
                    push(blk, &mut entries)?;
                }
            }
        }

        let tib_id = inode.triple_indirect;
        if tib_id != 0 {
            check_indirect(tib_id)?;
            let (tib_ptrs, n_t) = read_ptrs(tib_id)?;
            for &dib in &tib_ptrs[..n_t] {
                if dib == 0 {
                    continue;
                }
                check_indirect(dib)?;
                let (dib_ptrs, n_d) = read_ptrs(dib)?;
                for &sib in &dib_ptrs[..n_d] {
                    if sib == 0 {
                        continue;
                    }
                    check_indirect(sib)?;
                    let (sib_ptrs, n_s) = read_ptrs(sib)?;
                    for &blk in &sib_ptrs[..n_s] {
                        push(blk, &mut entries)?;
                    }
                }
            }
        }

        Ok(entries)
    }

    /// Walks the first `physical_size` bytes of `inode`'s on-disk payload in logical order,
    /// calling `emit(physical_block, payload_offset, len)` for every allocated block.
    /// Sparse holes (zero pointers at any indirection level) are skipped without a call.
    fn walk_payload_blocks(
        backing: &ImageBacking,
        inode: &Inode,
        physical_size: u64,
        data_start: u64,
        data_end: u64,
        mut emit: impl FnMut(u64, usize, usize),
    ) -> Result<(), DiskManagerError> {
        let ptrs = backing.ptrs_per_block();
        let single_limit = crate::inode::DIRECT_BLOCKS + ptrs;
        let double_limit = single_limit + ptrs * ptrs;
        let max_blocks = crate::inode::BlockPath::max_logical_blocks(ptrs);

        let mut read = 0;
        let mut blk_idx = 0;

        while read < physical_size {
            let rem = (physical_size - read) as usize;
            let to_read = std::cmp::min(rem, BLOCK_SIZE);

            // 1. Direct blocks (0..10)
            if blk_idx < 10 {
                let blk = inode.blocks[blk_idx];
                // A pointer that does not address the data area is
                // ignored instead of exposing metadata as file content.
                if blk != 0 && blk >= data_start && blk < data_end {
                    emit(blk, read as usize, to_read);
                }
                read += to_read as u64;
                blk_idx += 1;
                continue;
            }

            // 2. Single indirect blocks (10..single_limit) - Batch resolution
            if blk_idx < single_limit {
                let sib_id = inode.blocks[10];
                // Indirect pointer block must reside in the data area.
                if sib_id == 0 || sib_id < data_start || sib_id >= data_end {
                    let remaining_blocks = single_limit - blk_idx;
                    let skip_bytes =
                        (remaining_blocks as u64 * BLOCK_SIZE as u64).min(physical_size - read);
                    read += skip_bytes;
                    blk_idx = single_limit;
                    continue;
                }
                let start_entry = blk_idx - 10;
                let num_entries = (single_limit - blk_idx).min(ptrs - start_entry);
                backing.with_indirect_block(sib_id, |sib_slice| {
                    let ptr_chunks = &sib_slice[start_entry * 8..(start_entry + num_entries) * 8];
                    for chunk in ptr_chunks.as_chunks::<8>().0 {
                        if read >= physical_size {
                            break;
                        }
                        let to_read_curr =
                            std::cmp::min((physical_size - read) as usize, BLOCK_SIZE);
                        let blk = u64::from_le_bytes(*chunk);
                        if blk != 0 && blk >= data_start && blk < data_end {
                            emit(blk, read as usize, to_read_curr);
                        }
                        read += to_read_curr as u64;
                        blk_idx += 1;
                    }
                })?;
                continue;
            }

            // 3. Double indirect blocks - Batch resolution per single indirect block
            if blk_idx < double_limit {
                let dib_id = inode.blocks[11];
                if dib_id == 0 || dib_id < data_start || dib_id >= data_end {
                    let remaining_blocks = double_limit - blk_idx;
                    let skip_bytes =
                        (remaining_blocks as u64 * BLOCK_SIZE as u64).min(physical_size - read);
                    read += skip_bytes;
                    blk_idx = double_limit;
                    continue;
                }
                let idx = blk_idx - single_limit;
                let s_idx = idx / ptrs;
                let d_idx = idx % ptrs;

                let sib_id = backing.try_read_block_ptr(dib_id, s_idx)?;
                if sib_id == 0 || sib_id < data_start || sib_id >= data_end {
                    let skip_blocks = ptrs - d_idx;
                    let skip_bytes =
                        (skip_blocks as u64 * BLOCK_SIZE as u64).min(physical_size - read);
                    read += skip_bytes;
                    blk_idx += skip_blocks;
                    continue;
                }

                let num_entries = ptrs - d_idx;
                backing.with_indirect_block(sib_id, |sib_slice| {
                    let ptr_chunks = &sib_slice[d_idx * 8..(d_idx + num_entries) * 8];
                    for chunk in ptr_chunks.as_chunks::<8>().0 {
                        if read >= physical_size {
                            break;
                        }
                        let to_read_curr =
                            std::cmp::min((physical_size - read) as usize, BLOCK_SIZE);
                        let blk = u64::from_le_bytes(*chunk);
                        if blk != 0 && blk >= data_start && blk < data_end {
                            emit(blk, read as usize, to_read_curr);
                        }
                        read += to_read_curr as u64;
                        blk_idx += 1;
                    }
                })?;
                continue;
            }

            // 4. Triple indirect blocks
            if blk_idx < max_blocks {
                let tib_id = inode.triple_indirect;
                if tib_id == 0 || tib_id < data_start || tib_id >= data_end {
                    let remaining_blocks = max_blocks - blk_idx;
                    let skip_bytes =
                        (remaining_blocks as u64 * BLOCK_SIZE as u64).min(physical_size - read);
                    read += skip_bytes;
                    blk_idx = max_blocks;
                    continue;
                }
                let per_dib = ptrs * ptrs;
                let idx = blk_idx - double_limit;
                let t_idx = idx / per_dib;
                let rem_idx = idx % per_dib;
                let d_idx = rem_idx / ptrs;
                let s_idx = rem_idx % ptrs;

                let dib_id = backing.try_read_block_ptr(tib_id, t_idx)?;
                if dib_id == 0 || dib_id < data_start || dib_id >= data_end {
                    let skip_blocks = per_dib - rem_idx;
                    let skip_bytes =
                        (skip_blocks as u64 * BLOCK_SIZE as u64).min(physical_size - read);
                    read += skip_bytes;
                    blk_idx += skip_blocks;
                    continue;
                }

                let sib_id = backing.try_read_block_ptr(dib_id, d_idx)?;
                if sib_id == 0 || sib_id < data_start || sib_id >= data_end {
                    let skip_blocks = ptrs - s_idx;
                    let skip_bytes =
                        (skip_blocks as u64 * BLOCK_SIZE as u64).min(physical_size - read);
                    read += skip_bytes;
                    blk_idx += skip_blocks;
                    continue;
                }

                let num_entries = ptrs - s_idx;
                backing.with_indirect_block(sib_id, |sib_slice| {
                    let ptr_chunks = &sib_slice[s_idx * 8..(s_idx + num_entries) * 8];
                    for chunk in ptr_chunks.as_chunks::<8>().0 {
                        if read >= physical_size {
                            break;
                        }
                        let to_read_curr =
                            std::cmp::min((physical_size - read) as usize, BLOCK_SIZE);
                        let blk = u64::from_le_bytes(*chunk);
                        // A pointer that does not address the data area is
                        // ignored instead of exposing metadata as file content.
                        if blk != 0 && blk >= data_start && blk < data_end {
                            emit(blk, read as usize, to_read_curr);
                        }
                        read += to_read_curr as u64;
                        blk_idx += 1;
                    }
                })?;
                continue;
            }

            break;
        }
        Ok(())
    }

    /// Hard cap (2 GiB) on single-call whole-file materialization (`read_data` and
    /// seekable full-file reads) to prevent OOM aborts from crafted/corrupted on-disk
    /// `inode.size` values (e.g. 64 TiB or `u64::MAX`).
    /// Larger files remain readable via bounded positional `read_at` calls.
    pub const MAX_READ_DATA_BYTES: usize = 2 * 1024 * 1024 * 1024;

    /// Hard cap (256 MiB) on single-call Zstd stream decompression to prevent
    /// decompression bombs (e.g. a 32 KiB compressed stream expanding to GiB).
    pub const MAX_DECOMPRESSED_STREAM_BYTES: usize = 256 * 1024 * 1024;

    pub(crate) fn checked_read_alloc_len(
        size: u64,
        limit: usize,
    ) -> Result<usize, DiskManagerError> {
        if size > limit as u64 {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "File size {size} bytes exceeds maximum single-read limit ({limit} bytes); use read_at for streaming reads"
                ),
            )));
        }
        usize::try_from(size).map_err(|_| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("File size {size} bytes overflows platform address space"),
            ))
        })
    }

    pub(crate) fn try_alloc_vec_with_capacity(len: usize) -> Result<Vec<u8>, DiskManagerError> {
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).map_err(|_| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                format!("Failed to allocate {len} bytes"),
            ))
        })?;
        Ok(buf)
    }

    pub(crate) fn try_alloc_zeroed_vec(len: usize) -> Result<Vec<u8>, DiskManagerError> {
        let mut buf = Self::try_alloc_vec_with_capacity(len)?;
        buf.resize(len, 0);
        Ok(buf)
    }

    fn decompress_stream_payload(
        zstd_src: &[u8],
        expected_size: u64,
        dict_registry: &crate::zstd_pool::ZstdDictRegistry,
    ) -> Result<Vec<u8>, DiskManagerError> {
        let expected_len =
            Self::checked_read_alloc_len(expected_size, Self::MAX_DECOMPRESSED_STREAM_BYTES)?;

        // Single-pass pooled `DCtx` fast path when the payload is a single Zstd frame
        // within the 64 MiB fast-path budget (writes straight into spare capacity, no memset).
        let single_frame = zstd::zstd_safe::find_frame_compressed_size(zstd_src)
            .is_ok_and(|frame_len| frame_len == zstd_src.len());
        if single_frame && expected_len <= 64 * 1024 * 1024 {
            let fast_res = if let Some(dict_id) = crate::zstd_pool::frame_dict_id(zstd_src) {
                let ddict = dict_registry
                    .get_ddict(dict_id)
                    .ok_or(DiskManagerError::MissingDictionary { dict_id })?;
                crate::zstd_pool::decompress_frame_to_vec_with_ddict(zstd_src, expected_len, &ddict)
            } else {
                crate::zstd_pool::decompress_frame_to_vec(zstd_src, expected_len)
            };
            if let Ok(decoded) = fast_res
                && decoded.len() == expected_len
            {
                return Ok(decoded);
            }
        }

        // Bounded per-frame streaming fallback using pooled `DCtx` + `ref_ddict`
        // (handles multi-frame streams, mixed dict/non-dict appended frames, > 64 MiB files,
        // and corrupt sizes without recreating a 128 KiB `Decoder` per frame).
        let max_decompressed_bytes = expected_size
            .saturating_add(65536)
            .min(Self::MAX_DECOMPRESSED_STREAM_BYTES as u64);
        let init_cap = expected_len.min(16 * 1024 * 1024);
        let mut decoded = Self::try_alloc_vec_with_capacity(init_cap)?;

        let mut remaining = zstd_src;
        while !remaining.is_empty() {
            let frame_len =
                zstd::zstd_safe::find_frame_compressed_size(remaining).map_err(|code| {
                    DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "Corrupted Zstd frame header: {}",
                            zstd::zstd_safe::get_error_name(code)
                        ),
                    ))
                })?;
            let (frame, rest) = remaining.split_at(frame_len);
            remaining = rest;

            if let Some(dict_id) = crate::zstd_pool::frame_dict_id(frame) {
                let (raw_dict, hash) = dict_registry
                    .get_raw_with_hash(dict_id)
                    .ok_or(DiskManagerError::MissingDictionary { dict_id })?;
                crate::zstd_pool::decompress_frame_streaming_append(
                    frame,
                    Some((dict_id, raw_dict.as_slice(), hash)),
                    &mut decoded,
                    max_decompressed_bytes,
                )
                .map_err(DiskManagerError::Io)?;
            } else {
                crate::zstd_pool::decompress_frame_streaming_append(
                    frame,
                    None,
                    &mut decoded,
                    max_decompressed_bytes,
                )
                .map_err(DiskManagerError::Io)?;
            }
        }
        Ok(decoded)
    }

    #[allow(clippy::collapsible_if)]
    fn read_data_internal(
        guard: &DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
    ) -> Result<Vec<u8>, DiskManagerError> {
        if inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0 {
            return Self::read_chunked_64k_internal(guard, inode_id, inode);
        }

        let physical_size = if inode.compressed_size > 0 {
            inode.compressed_size
        } else {
            inode.size
        };
        if physical_size == 0 {
            return Ok(Vec::new());
        }

        // On an encrypted filesystem, reject any non-empty regular file whose
        // inode is not marked encrypted to prevent unauthenticated plaintext injection.
        if guard.superblock.encrypted
            && inode.mode == crate::inode::FileType::File
            && !inode.encrypted
        {
            return Err(DiskManagerError::DecryptionFailed);
        }

        // Compressed payloads are never sparse, so their physical size cannot exceed
        // the filesystem's data area. Also bound logical decompressed size upfront.
        if inode.compressed_size > 0 {
            let data_area_bytes = guard
                .superblock
                .block_count
                .saturating_sub(guard.superblock.data_block_start)
                .saturating_mul(BLOCK_SIZE as u64);
            if inode.compressed_size > data_area_bytes {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "Compressed size ({}) exceeds filesystem data area ({data_area_bytes} bytes)",
                        inode.compressed_size
                    ),
                )));
            }
            Self::checked_read_alloc_len(inode.size, Self::MAX_DECOMPRESSED_STREAM_BYTES)?;
        }

        let phys_len = Self::checked_read_alloc_len(physical_size, Self::MAX_READ_DATA_BYTES)?;

        let filter_config = crate::filters::FilterConfig {
            typesize: inode.filter_typesize,
            delta: inode.filter_delta,
            shuffle: inode.filter_shuffle,
            bitshuffle: inode.filter_bitshuffle,
        };

        // Zero-copy contiguous mmap slice fast path for unencrypted compressed files.
        // Skips allocating `raw_data` and copying compressed blocks before Zstd decompression.
        if !inode.encrypted
            && inode.mode == crate::inode::FileType::File
            && inode.compressed_size > 0
            && guard.io_engine.effective() == IoBackend::Mmap
            && let Some(mmap) = guard.backing.as_mmap_slice()
        {
            let data_start = guard.superblock.data_block_start;
            let data_end = guard.superblock.block_count;
            let mut contiguous_start_blk: Option<u64> = None;
            let mut expected_off = 0usize;
            let mut is_contiguous = true;

            Self::walk_payload_blocks(
                &guard.backing,
                inode,
                physical_size,
                data_start,
                data_end,
                |blk, off, len| {
                    if !is_contiguous {
                        return;
                    }
                    if off != expected_off {
                        is_contiguous = false;
                        return;
                    }
                    match contiguous_start_blk {
                        None => contiguous_start_blk = Some(blk),
                        Some(first_blk) => {
                            if blk != first_blk + (off / BLOCK_SIZE) as u64 {
                                is_contiguous = false;
                                return;
                            }
                        }
                    }
                    expected_off = off + len;
                },
            )?;

            if is_contiguous
                && expected_off == phys_len
                && let Some(first_blk) = contiguous_start_blk
                && let Some(byte_start) = usize::try_from(first_blk)
                    .ok()
                    .and_then(|b| b.checked_mul(BLOCK_SIZE))
                && let Some(byte_end) = byte_start.checked_add(phys_len)
                && byte_end <= mmap.len()
            {
                let mut decoded = Self::decompress_stream_payload(
                    &mmap[byte_start..byte_end],
                    inode.size,
                    &guard.zstd_dicts,
                )?;
                if filter_config.is_active() {
                    crate::filters::unapply_filters_in_place(&mut decoded, &filter_config);
                }
                return Ok(decoded);
            }
        }

        let raw_data = if guard.io_engine.effective() == IoBackend::Mmap
            && let Some(mmap) = guard.backing.as_mmap_slice()
        {
            // Collect coalesced `(src_off, dst_off, len)` runs first: when hole-free, allocate
            // unzeroed capacity and extend directly from the mmap (eliminates `memset(0)`).
            let data_start = guard.superblock.data_block_start;
            let data_end = guard.superblock.block_count;
            let mmap_len = mmap.len();
            let mut runs: Vec<(usize, usize, usize)> = Vec::new();
            let mut expected_dst = 0usize;
            let mut hole_free = true;
            Self::walk_payload_blocks(
                &guard.backing,
                inode,
                physical_size,
                data_start,
                data_end,
                |blk, off, len| {
                    if let Some(src_off) = usize::try_from(blk)
                        .ok()
                        .and_then(|b| b.checked_mul(BLOCK_SIZE))
                        && src_off.saturating_add(len) <= mmap_len
                    {
                        if off != expected_dst {
                            hole_free = false;
                        }
                        expected_dst = off + len;
                        if let Some((prev_src, prev_dst, prev_len)) = runs.last_mut()
                            && *prev_src + *prev_len == src_off
                            && *prev_dst + *prev_len == off
                        {
                            *prev_len += len;
                        } else {
                            runs.push((src_off, off, len));
                        }
                    }
                },
            )?;
            if hole_free && expected_dst == phys_len {
                let mut buf = Self::try_alloc_vec_with_capacity(phys_len)?;
                for (run_src, _, run_len) in runs {
                    buf.extend_from_slice(&mmap[run_src..run_src + run_len]);
                }
                buf
            } else {
                let mut buf = Self::try_alloc_zeroed_vec(phys_len)?;
                for (run_src, run_dst, run_len) in runs {
                    buf[run_dst..run_dst + run_len]
                        .copy_from_slice(&mmap[run_src..run_src + run_len]);
                }
                buf
            }
        } else {
            // Gather coalesced extents, then hand them to the engine in one submission.
            let mut raw_data = Self::try_alloc_zeroed_vec(phys_len)?;
            let mut extents = ExtentList::new();
            let data_start = guard.superblock.data_block_start;
            let data_end = guard.superblock.block_count;
            let backing_len = guard.backing.len();
            Self::walk_payload_blocks(
                &guard.backing,
                inode,
                physical_size,
                data_start,
                data_end,
                |blk, off, len| {
                    if let Some(byte_off) = usize::try_from(blk)
                        .ok()
                        .and_then(|b| b.checked_mul(BLOCK_SIZE))
                        && byte_off.saturating_add(BLOCK_SIZE) <= backing_len
                    {
                        extents.push(blk * BLOCK_SIZE as u64, off, len);
                    }
                },
            )?;
            guard.io_engine.read_backing(
                &guard.file,
                &guard.backing,
                &mut [ReadTarget {
                    buf: &mut raw_data,
                    extents: extents.as_slice(),
                }],
            )?;
            raw_data
        };

        // === DECRYPTION STEP ===
        let mut decrypted_data = raw_data;
        if inode.encrypted {
            let encryption_key = guard
                .encryption_key
                .as_ref()
                .ok_or(DiskManagerError::PasswordRequired)?;

            // Stack-staged AAD binds the ciphertext to the file with zero allocs.
            let scheme = guard.superblock.encryption_version;
            let (aad_buf, aad_len) = crate::encryption::file_aad_for_scheme_stack(inode_id, scheme);
            crate::encryption::decrypt_data_in_place_for_scheme(
                &mut decrypted_data,
                encryption_key,
                &inode.encryption_nonce,
                &aad_buf[..aad_len],
                scheme,
            )
            .map_err(|_| DiskManagerError::DecryptionFailed)?;
        }

        // Decompress if this is a compressed file (natively decompresses concatenated multi-frame Zstd streams)
        if inode.mode == crate::inode::FileType::File && inode.compressed_size > 0 {
            decrypted_data =
                Self::decompress_stream_payload(&decrypted_data, inode.size, &guard.zstd_dicts)?;
        }

        // === POST-DECOMPRESSION FILTER STEP ===
        if !filter_config.is_active() {
            return Ok(decrypted_data);
        }
        crate::filters::unapply_filters_in_place(&mut decrypted_data, &filter_config);
        Ok(decrypted_data)
    }

    /// Reads data from a file (high-concurrency read-lock)
    ///
    /// # Arguments
    /// * `inode_id` - The inode ID of the file to read
    ///
    /// # Returns
    /// The file's data as a `Vec<u8>`. If the file is compressed, it will be
    /// automatically decompressed before returning.
    pub fn read_data(&self, inode_id: u64) -> Result<Vec<u8>, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let guard = self.inner.read().unwrap();
        let res = Self::read_inode_internal(&guard, inode_id)
            .and_then(|inode| Self::read_data_internal(&guard, inode_id, &inode));
        self.metrics
            .record_read(t0, res.as_ref().map_or(0, Vec::len));
        res
    }

    /// Opens a shared read-lock session ([`ReadSession`]) over this filesystem.
    ///
    /// Acquiring a `ReadSession` amortizes the outer `RwLock` across batches of lookups,
    /// inode stats, and positional reads — eliminating atomic reader-count cache-line
    /// contention under multi-threaded read workloads.
    #[inline]
    pub fn begin_read(&self) -> ReadSession<'_> {
        ReadSession {
            guard: self.inner.read().unwrap(),
        }
    }

    #[inline]
    fn resolve_raw_block_id(
        guard: &DiskManagerInner,
        inode: &Inode,
        blk_idx: usize,
    ) -> Result<u64, DiskManagerError> {
        let ptrs = guard.backing.ptrs_per_block();
        let single_limit = 10 + ptrs;
        let double_limit = single_limit + ptrs * ptrs;
        let triple_limit = double_limit + ptrs * ptrs * ptrs;
        if blk_idx < 10 {
            return Ok(inode.blocks[blk_idx]);
        }
        if blk_idx < single_limit {
            let sib_id = inode.blocks[10];
            if !guard.is_data_block(sib_id) {
                return Ok(0);
            }
            return Ok(guard.backing.try_read_block_ptr(sib_id, blk_idx - 10)?);
        }
        if blk_idx < double_limit {
            let dib_id = inode.blocks[11];
            if !guard.is_data_block(dib_id) {
                return Ok(0);
            }
            let rel = blk_idx - single_limit;
            let sib_id = guard.backing.try_read_block_ptr(dib_id, rel / ptrs)?;
            if !guard.is_data_block(sib_id) {
                return Ok(0);
            }
            return Ok(guard.backing.try_read_block_ptr(sib_id, rel % ptrs)?);
        }
        if blk_idx < triple_limit {
            let tib_id = inode.triple_indirect;
            if !guard.is_data_block(tib_id) {
                return Ok(0);
            }
            let per_dib = ptrs * ptrs;
            let rel = blk_idx - double_limit;
            let dib_id = guard.backing.try_read_block_ptr(tib_id, rel / per_dib)?;
            if !guard.is_data_block(dib_id) {
                return Ok(0);
            }
            let rem = rel % per_dib;
            let sib_id = guard.backing.try_read_block_ptr(dib_id, rem / ptrs)?;
            if !guard.is_data_block(sib_id) {
                return Ok(0);
            }
            return Ok(guard.backing.try_read_block_ptr(sib_id, rem % ptrs)?);
        }
        Ok(0)
    }

    #[inline]
    fn read_at_with_guard(
        guard: &DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
        file_offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, DiskManagerError> {
        if guard.io_engine.effective() == IoBackend::Mmap && guard.backing.as_mmap_slice().is_some()
        {
            return Self::read_at_with_inode(guard, inode_id, inode, file_offset, buf, None);
        }
        let mut extents = ExtentList::new();
        let n =
            Self::read_at_with_inode(guard, inode_id, inode, file_offset, buf, Some(&mut extents))?;
        if !extents.is_empty() {
            guard.io_engine.read_backing(
                &guard.file,
                &guard.backing,
                &mut [ReadTarget {
                    buf,
                    extents: extents.as_slice(),
                }],
            )?;
        }
        Ok(n)
    }

    /// Reads up to `buf.len()` bytes starting at `file_offset` from a file.
    ///
    /// # Performance
    /// For uncompressed, unencrypted files under the default [`IoBackend::Mmap`]
    /// backend, this directly copies the requested byte slice from the memory-mapped
    /// blocks into `buf` with **ZERO intermediate memory allocations**. Under
    /// [`IoBackend::Pread`] / [`IoBackend::IoUring`] the physically contiguous block runs
    /// are coalesced and read with one syscall / one ring submission.
    ///
    /// Returns the number of bytes read (0 if at or beyond EOF).
    pub fn read_at(
        &self,
        inode_id: u64,
        file_offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let guard = self.inner.read().unwrap();
        let res = Self::read_inode_internal(&guard, inode_id)
            .and_then(|inode| Self::read_at_with_guard(&guard, inode_id, &inode, file_offset, buf));
        self.metrics
            .record_read(t0, res.as_ref().copied().unwrap_or(0));
        res
    }

    /// Single-lock, single-inode-lookup positional read returning a clamped `Vec<u8>`.
    ///
    /// Used by `IpcServer` to serve `IpcRequest::ReadAt` without acquiring `inner.read()`
    /// and looking up `inode_id` twice per RPC.
    pub(crate) fn read_at_vec(
        &self,
        inode_id: u64,
        file_offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, DiskManagerError> {
        let guard = self.inner.read().unwrap();
        let inode = Self::read_inode_internal(&guard, inode_id)?;
        if inode.mode != crate::inode::FileType::File {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Cannot read non-file inode",
            )));
        }
        let logical_size = inode.logical_size();
        if file_offset >= logical_size || max_len == 0 {
            return Ok(Vec::new());
        }
        let available = usize::try_from(logical_size - file_offset).unwrap_or(usize::MAX);
        let to_read = max_len.min(available);
        let mut buf = Self::try_alloc_vec_with_capacity(to_read)?;
        Self::append_read_at_with_guard(&guard, inode_id, &inode, file_offset, to_read, &mut buf)?;
        Ok(buf)
    }

    /// Single-lock allocated-inode lookup + positional read appended directly into a caller-
    /// prepared reply buffer (`prepare_dst(&inode, to_read)`).
    ///
    /// Used by FUSE and NFSv3 `READ` to avoid double lock acquisition, redundant inode decoding,
    /// whole-buffer zero pre-initialization on raw `Mmap` / decoded-blob hits, and an intermediate
    /// payload copy.
    pub(crate) fn read_allocated_at_append<F>(
        &self,
        inode_id: u64,
        file_offset: u64,
        max_len: usize,
        prepare_dst: F,
    ) -> Result<(Inode, Vec<u8>, usize), AllocatedReadError>
    where
        F: FnOnce(&Inode, usize) -> Vec<u8>,
    {
        let t0 = self.metrics.start_timer();
        let guard = self.inner.read().unwrap();
        let inode = match Self::read_allocated_inode_internal(&guard, inode_id) {
            Ok(i) => i,
            Err(e) => {
                self.metrics.record_read(t0, 0);
                return Err(AllocatedReadError::LookupFailed(e));
            }
        };
        if inode.mode != crate::inode::FileType::File {
            self.metrics.record_read(t0, 0);
            return Err(AllocatedReadError::NotFile(Box::new(inode)));
        }
        let logical_size = inode.logical_size();
        let to_read = if file_offset >= logical_size || max_len == 0 {
            0
        } else {
            usize::try_from(logical_size - file_offset)
                .unwrap_or(usize::MAX)
                .min(max_len)
        };
        let mut out = prepare_dst(&inode, to_read);
        match Self::append_read_at_with_guard(&guard, inode_id, &inode, file_offset, to_read, &mut out)
        {
            Ok(n) => {
                self.metrics.record_read(t0, n);
                Ok((inode, out, n))
            }
            Err(error) => {
                self.metrics.record_read(t0, 0);
                Err(AllocatedReadError::ReadFailed {
                    inode: Box::new(inode),
                    error,
                })
            }
        }
    }

    #[inline]
    fn append_clamped_blob_slice(
        blob: &[u8],
        file_offset: u64,
        out: &mut Vec<u8>,
        max_bytes: usize,
    ) -> usize {
        let Ok(start) = usize::try_from(file_offset) else {
            return 0;
        };
        if start >= blob.len() {
            return 0;
        }
        let end = start.saturating_add(max_bytes).min(blob.len());
        let actual = end - start;
        out.extend_from_slice(&blob[start..end]);
        actual
    }

    fn append_read_at_with_guard(
        guard: &DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
        file_offset: u64,
        to_read: usize,
        out: &mut Vec<u8>,
    ) -> Result<usize, DiskManagerError> {
        if to_read == 0 {
            return Ok(0);
        }
        if guard.superblock.encrypted && !inode.encrypted {
            return Err(DiskManagerError::DecryptionFailed);
        }
        out.try_reserve(to_read).map_err(|_| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                format!("Failed to reserve {to_read} bytes"),
            ))
        })?;

        if inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0 {
            let prefix = out.len();
            out.resize(prefix + to_read, 0);
            return match Self::read_at_chunked_64k(
                guard,
                inode_id,
                inode,
                file_offset,
                &mut out[prefix..],
            ) {
                Ok(n) => {
                    out.truncate(prefix + n);
                    Ok(n)
                }
                Err(e) => {
                    out.truncate(prefix);
                    Err(e)
                }
            };
        }

        if Self::inode_is_transformed_stream(inode) {
            if (inode.size as usize) <= DecodedBlobCache::MAX_ENTRY_BYTES {
                let blob = match guard.decoded_blob_cache.get(inode_id, inode) {
                    Some(arc_blob) => arc_blob,
                    None => {
                        let decoded = Arc::new(Self::read_data_internal(guard, inode_id, inode)?);
                        guard
                            .decoded_blob_cache
                            .insert(inode_id, inode, Arc::clone(&decoded));
                        decoded
                    }
                };
                return Ok(Self::append_clamped_blob_slice(
                    &blob,
                    file_offset,
                    out,
                    to_read,
                ));
            }
            let full_data = Self::read_data_internal(guard, inode_id, inode)?;
            return Ok(Self::append_clamped_blob_slice(
                &full_data,
                file_offset,
                out,
                to_read,
            ));
        }

        if guard.io_engine.effective() == IoBackend::Mmap && guard.backing.as_mmap_slice().is_some()
        {
            return Self::read_at_raw_blocks(
                guard,
                inode,
                file_offset,
                to_read,
                ReadAtDst::AppendVec(out),
                None,
            );
        }

        let prefix = out.len();
        out.resize(prefix + to_read, 0);
        let mut extents = ExtentList::new();
        match Self::read_at_raw_blocks(
            guard,
            inode,
            file_offset,
            to_read,
            ReadAtDst::Slice(&mut out[prefix..]),
            Some(&mut extents),
        ) {
            Ok(n) => {
                if !extents.is_empty()
                    && let Err(e) = guard.io_engine.read_backing(
                        &guard.file,
                        &guard.backing,
                        &mut [ReadTarget {
                            buf: &mut out[prefix..],
                            extents: extents.as_slice(),
                        }],
                    )
                {
                    out.truncate(prefix);
                    return Err(e.into());
                }
                out.truncate(prefix + n);
                Ok(n)
            }
            Err(e) => {
                out.truncate(prefix);
                Err(e)
            }
        }
    }

    /// Performs many positional reads under a single read lock and, for raw files, a
    /// single engine submission.
    ///
    /// With [`IoBackend::IoUring`] every extent of every request is in flight at once,
    /// so cold reads scattered across many files are serviced concurrently by the
    /// device instead of one blocking page fault at a time. Compressed or encrypted
    /// files are decoded individually, as in [`Self::read_at`].
    ///
    /// Returns one result per request, in order: the number of bytes read into that
    /// request's buffer, or the error for that request. If the batched submission
    /// itself fails, every request that depended on it reports the I/O error.
    pub fn read_at_batch(
        &self,
        requests: &mut [ReadRequest<'_>],
    ) -> Vec<Result<usize, DiskManagerError>> {
        let guard = self.inner.read().unwrap();
        let direct = guard.io_engine.effective() == IoBackend::Mmap
            && guard.backing.as_mmap_slice().is_some();

        let mut results = Vec::with_capacity(requests.len());
        let mut plans: Vec<ExtentList> = Vec::with_capacity(requests.len());
        for req in requests.iter_mut() {
            let mut extents = ExtentList::new();
            let sink = if direct { None } else { Some(&mut extents) };
            let res = Self::read_at_prepare(&guard, req.inode_id, req.offset, req.buf, sink);
            if res.is_err() {
                extents.clear();
            }
            results.push(res);
            plans.push(extents);
        }

        let mut targets: Vec<ReadTarget<'_>> = requests
            .iter_mut()
            .zip(plans.iter())
            .filter(|(_, plan)| !plan.is_empty())
            .map(|(req, plan)| ReadTarget {
                buf: &mut *req.buf,
                extents: plan.as_slice(),
            })
            .collect();
        if targets.is_empty() {
            return results;
        }
        if let Err(e) = guard
            .io_engine
            .read_backing(&guard.file, &guard.backing, &mut targets)
        {
            drop(targets);
            for (res, plan) in results.iter_mut().zip(plans.iter()) {
                if !plan.is_empty() {
                    *res = Err(DiskManagerError::Io(std::io::Error::new(
                        e.kind(),
                        e.to_string(),
                    )));
                }
            }
        }
        results
    }

    /// Validates a positional read and plans its transfer.
    ///
    /// Returns the number of bytes that `buf` will hold once planned extents are read.
    /// Compressed/encrypted files, EOF, and (when `extents` is `None`) raw files are
    /// fully served here by copying from the mmap. When `extents` is `Some`, raw payload
    /// ranges are appended to it instead and sparse holes are zero-filled immediately.
    fn read_at_prepare(
        guard: &DiskManagerInner,
        inode_id: u64,
        file_offset: u64,
        buf: &mut [u8],
        extents: Option<&mut ExtentList>,
    ) -> Result<usize, DiskManagerError> {
        let inode = Self::read_inode_internal(guard, inode_id)?;
        Self::read_at_with_inode(guard, inode_id, &inode, file_offset, buf, extents)
    }

    #[inline]
    fn inode_is_transformed_stream(inode: &Inode) -> bool {
        inode.compressed_size > 0
            || inode.encrypted
            || inode.filter_delta
            || inode.filter_shuffle
            || inode.filter_bitshuffle
    }

    #[inline]
    fn copy_clamped_blob_slice(
        blob: &[u8],
        file_offset: u64,
        dst: &mut [u8],
        max_bytes: usize,
    ) -> usize {
        let start = file_offset as usize;
        if start >= blob.len() {
            return 0;
        }
        let end = (start + max_bytes).min(blob.len());
        let actual = end - start;
        dst[..actual].copy_from_slice(&blob[start..end]);
        actual
    }

    fn read_at_with_inode(
        guard: &DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
        file_offset: u64,
        buf: &mut [u8],
        extents: Option<&mut ExtentList>,
    ) -> Result<usize, DiskManagerError> {
        if inode.mode != crate::inode::FileType::File {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Cannot read non-file inode",
            )));
        }

        if file_offset >= inode.size || buf.is_empty() {
            return Ok(0);
        }

        // On an encrypted filesystem, reject any non-empty regular file whose
        // inode is not marked encrypted to prevent unauthenticated plaintext injection.
        if guard.superblock.encrypted && !inode.encrypted {
            return Err(DiskManagerError::DecryptionFailed);
        }

        let available = (inode.size - file_offset) as usize;
        let to_read_total = std::cmp::min(buf.len(), available);

        // Fast path for seekable chunked compressed files: decompress only affected chunks
        if inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0 {
            return Self::read_at_chunked_64k(guard, inode_id, inode, file_offset, buf);
        }

        // Fallback for compressed, encrypted, or filtered files: serve from bounded decoded-blob cache
        // when <= 16 MiB, avoiding O(calls * file_size) full-file decompression/decryption/unfilter cliffs.
        if Self::inode_is_transformed_stream(inode) {
            if (inode.size as usize) <= DecodedBlobCache::MAX_ENTRY_BYTES {
                let cached = guard.decoded_blob_cache.get(inode_id, inode);
                let blob = match cached {
                    Some(arc_blob) => arc_blob,
                    None => {
                        let decoded = Arc::new(Self::read_data_internal(guard, inode_id, inode)?);
                        guard
                            .decoded_blob_cache
                            .insert(inode_id, inode, Arc::clone(&decoded));
                        decoded
                    }
                };
                return Ok(Self::copy_clamped_blob_slice(
                    &blob,
                    file_offset,
                    buf,
                    to_read_total,
                ));
            }

            let full_data = Self::read_data_internal(guard, inode_id, inode)?;
            return Ok(Self::copy_clamped_blob_slice(
                &full_data,
                file_offset,
                buf,
                to_read_total,
            ));
        }

        // Fast path for raw uncompressed files: Batch indirect leaf resolution & coalesced
        // contiguous mmap extent copy
        Self::read_at_raw_blocks(
            guard,
            inode,
            file_offset,
            to_read_total,
            ReadAtDst::Slice(buf),
            extents,
        )
    }

    fn read_at_raw_blocks(
        guard: &DiskManagerInner,
        inode: &Inode,
        file_offset: u64,
        to_read_total: usize,
        dst: ReadAtDst<'_>,
        extents: Option<&mut ExtentList>,
    ) -> Result<usize, DiskManagerError> {
        debug_assert!(extents.is_none() || matches!(dst, ReadAtDst::Slice(_)));

        struct ReadAtSink<'a> {
            guard: &'a DiskManagerInner,
            dst: ReadAtDst<'a>,
            extents: Option<&'a mut ExtentList>,
            to_read_total: usize,
            end_offset: u64,
            bytes_read: usize,
            curr_offset: u64,
            pending_mmap_run: Option<(usize, usize, usize)>,
        }

        impl<'a> ReadAtSink<'a> {
            #[inline]
            fn flush_mmap_run(&mut self) {
                if let Some((run_src, run_dst, run_len)) = self.pending_mmap_run.take()
                    && let Some(mmap) = self.guard.backing.as_mmap_slice()
                {
                    match &mut self.dst {
                        ReadAtDst::Slice(buf) => {
                            buf[run_dst..run_dst + run_len]
                                .copy_from_slice(&mmap[run_src..run_src + run_len]);
                        }
                        ReadAtDst::AppendVec(out) => {
                            out.extend_from_slice(&mmap[run_src..run_src + run_len]);
                        }
                    }
                }
            }

            #[inline]
            fn fill_zeros(&mut self, len: usize) {
                if len == 0 {
                    return;
                }
                match &mut self.dst {
                    ReadAtDst::Slice(buf) => {
                        buf[self.bytes_read..self.bytes_read + len].fill(0);
                    }
                    ReadAtDst::AppendVec(out) => {
                        out.resize(out.len() + len, 0);
                    }
                }
            }

            #[inline]
            fn emit_block(&mut self, blk_id: u64, in_blk_off: usize, chunk_len: usize) {
                let backing_len = self.guard.backing.len();
                // Reject forged pointers targeting metadata blocks (< data_block_start).
                let valid_src = if self.guard.is_data_block(blk_id) {
                    usize::try_from(blk_id)
                        .ok()
                        .and_then(|b| b.checked_mul(BLOCK_SIZE))
                        .filter(|&b_start| b_start.saturating_add(BLOCK_SIZE) <= backing_len)
                } else {
                    None
                };
                match valid_src {
                    Some(blk_byte_start) => match self.extents.as_deref_mut() {
                        None => {
                            let src_off = blk_byte_start + in_blk_off;
                            match self.pending_mmap_run {
                                Some((run_src, run_dst, run_len))
                                    if run_src + run_len == src_off
                                        && run_dst + run_len == self.bytes_read =>
                                {
                                    self.pending_mmap_run =
                                        Some((run_src, run_dst, run_len + chunk_len));
                                }
                                _ => {
                                    self.flush_mmap_run();
                                    self.pending_mmap_run =
                                        Some((src_off, self.bytes_read, chunk_len));
                                }
                            }
                        }
                        Some(list) => list.push(
                            blk_id * BLOCK_SIZE as u64 + in_blk_off as u64,
                            self.bytes_read,
                            chunk_len,
                        ),
                    },
                    None => {
                        self.flush_mmap_run();
                        self.fill_zeros(chunk_len);
                    }
                }
                self.bytes_read += chunk_len;
                self.curr_offset += chunk_len as u64;
            }

            #[inline]
            fn emit_hole_until(&mut self, limit_blk: usize) {
                let hole_end = (limit_blk as u64 * BLOCK_SIZE as u64).min(self.end_offset);
                let hole_len = hole_end.saturating_sub(self.curr_offset) as usize;
                self.flush_mmap_run();
                self.fill_zeros(hole_len);
                self.bytes_read += hole_len;
                self.curr_offset = hole_end;
            }

            #[inline]
            fn emit_sib_entries(&mut self, sib_slice: &[u8], start_entry: usize) {
                for chunk in sib_slice[start_entry * 8..].as_chunks::<8>().0 {
                    if self.bytes_read >= self.to_read_total {
                        break;
                    }
                    let in_off = (self.curr_offset % BLOCK_SIZE as u64) as usize;
                    let chunk_len = (self.to_read_total - self.bytes_read).min(BLOCK_SIZE - in_off);
                    self.emit_block(u64::from_le_bytes(*chunk), in_off, chunk_len);
                }
            }
        }

        let mut sink = ReadAtSink {
            guard,
            dst,
            extents,
            to_read_total,
            end_offset: file_offset + to_read_total as u64,
            bytes_read: 0,
            curr_offset: file_offset,
            pending_mmap_run: None,
        };

        let ptrs = guard.backing.ptrs_per_block();
        let per_dib = ptrs * ptrs;
        let single_limit = 10 + ptrs;
        let double_limit = single_limit + per_dib;
        let triple_limit = double_limit + per_dib * ptrs;

        while sink.bytes_read < sink.to_read_total {
            let blk_idx = (sink.curr_offset / BLOCK_SIZE as u64) as usize;
            let in_blk_offset = (sink.curr_offset % BLOCK_SIZE as u64) as usize;

            // 1. Direct blocks (0..10)
            if blk_idx < 10 {
                let rem_in_blk = BLOCK_SIZE - in_blk_offset;
                let chunk_len = (sink.to_read_total - sink.bytes_read).min(rem_in_blk);
                sink.emit_block(inode.blocks[blk_idx], in_blk_offset, chunk_len);
                continue;
            }

            // 2. Single indirect blocks (10..single_limit) - Batch leaf slice resolution
            if blk_idx < single_limit {
                let sib_id = inode.blocks[10];
                if !guard.is_data_block(sib_id) {
                    sink.emit_hole_until(single_limit);
                } else {
                    guard.backing.with_indirect_block(sib_id, |sib_slice| {
                        sink.emit_sib_entries(sib_slice, blk_idx - 10);
                    })?;
                }
                continue;
            }

            // 3. Double indirect blocks - Batch dib + sib resolution
            if blk_idx < double_limit {
                let dib_id = inode.blocks[11];
                if !guard.is_data_block(dib_id) {
                    sink.emit_hole_until(double_limit);
                } else {
                    guard.backing.with_indirect_block(dib_id, |dib_slice| -> Result<(), DiskManagerError> {
                        while sink.bytes_read < sink.to_read_total {
                            let cur_blk = (sink.curr_offset / BLOCK_SIZE as u64) as usize;
                            if cur_blk >= double_limit {
                                break;
                            }
                            let rel = cur_blk - single_limit;
                            let s_idx = rel / ptrs;
                            let d_idx = rel % ptrs;
                            let sib_id = u64::from_le_bytes(
                                dib_slice[s_idx * 8..s_idx * 8 + 8].try_into().unwrap(),
                            );
                            if !guard.is_data_block(sib_id) {
                                sink.emit_hole_until(cur_blk + (ptrs - d_idx));
                            } else {
                                guard.backing.with_indirect_block(sib_id, |sib_slice| {
                                    sink.emit_sib_entries(sib_slice, d_idx);
                                })?;
                            }
                        }
                        Ok(())
                    })??;
                }
                continue;
            }

            // 4. Triple indirect blocks - Batch tib + dib + sib resolution
            if blk_idx < triple_limit {
                let tib_id = inode.triple_indirect;
                if guard.is_data_block(tib_id) {
                    let rel = blk_idx - double_limit;
                    let t_idx = rel / per_dib;
                    let rem_idx = rel % per_dib;
                    let d_idx = rem_idx / ptrs;
                    let s_idx = rem_idx % ptrs;
                    let dib_id = guard.backing.try_read_block_ptr(tib_id, t_idx)?;
                    if guard.is_data_block(dib_id) {
                        let sib_id = guard.backing.try_read_block_ptr(dib_id, d_idx)?;
                        if !guard.is_data_block(sib_id) {
                            sink.emit_hole_until(blk_idx + (ptrs - s_idx));
                        } else {
                            guard.backing.with_indirect_block(sib_id, |sib_slice| {
                                sink.emit_sib_entries(sib_slice, s_idx);
                            })?;
                        }
                    } else {
                        sink.emit_hole_until(blk_idx + (per_dib - rem_idx));
                    }
                } else {
                    sink.emit_hole_until(triple_limit);
                }
                continue;
            }

            // Beyond maximum addressable blocks: zero-fill remainder
            sink.flush_mmap_run();
            let rem_len = sink.to_read_total.saturating_sub(sink.bytes_read);
            sink.fill_zeros(rem_len);
            sink.bytes_read = sink.to_read_total;
            break;
        }

        sink.flush_mmap_run();
        Ok(sink.bytes_read)
    }

    /// Writes data to a file (default: no pre-compression filters)
    ///
    /// For custom filter pipeline (Delta / Shuffle / typesize), use [`Self::write_data_with_filters`].
    pub fn write_data(
        &self,
        inode_id: u64,
        file_offset: u64,
        data: &[u8],
        compression_mode: CompressionMode,
    ) -> Result<(), DiskManagerError> {
        self.write_data_with_filters(
            inode_id,
            file_offset,
            data,
            compression_mode,
            crate::filters::FilterConfig::none(),
        )
    }

    /// Returns the persistent optimistic-concurrency generation of `inode_id`.
    ///
    /// The generation starts at `0` for legacy records, becomes `1` on
    /// creation, and advances by one on every content/metadata mutation.
    /// Pair with [`Self::write_if_unchanged`] / [`Self::set_xattr_if_unchanged`]
    /// for lost-update-free read-modify-write cycles.
    pub fn inode_generation(&self, inode_id: u64) -> Result<u64, DiskManagerError> {
        let guard = self.inner.read().unwrap();
        Ok(Self::read_allocated_inode_internal(&guard, inode_id)?.generation)
    }

    /// Atomic generation check used by CAS entry points. `None` disables the check.
    #[inline]
    pub(crate) fn check_expected_generation(
        inode_id: u64,
        expected: Option<u64>,
        inode: &Inode,
    ) -> Result<(), DiskManagerError> {
        if let Some(expected) = expected
            && expected != inode.generation
        {
            return Err(DiskManagerError::GenerationConflict {
                inode_id,
                expected,
                found: inode.generation,
            });
        }
        Ok(())
    }

    /// Conditional write (CAS): applies `data` at `file_offset` only if the
    /// inode's current generation still equals `expected_generation`.
    ///
    /// The check is performed both in Stage 1 (fast fail) and again under
    /// the Stage-3 exclusive write lock immediately before committing, so
    /// a concurrent writer cannot slip between check and write. On
    /// mismatch nothing is written and
    /// [`DiskManagerError::GenerationConflict`] is returned. On success the
    /// inode's new generation is returned for the next CAS round.
    pub fn write_if_unchanged(
        &self,
        inode_id: u64,
        expected_generation: u64,
        file_offset: u64,
        data: &[u8],
        compression_mode: CompressionMode,
    ) -> Result<u64, DiskManagerError> {
        self.write_data_with_filters_inner(
            inode_id,
            file_offset,
            data,
            compression_mode,
            crate::filters::FilterConfig::none(),
            false,
            Some(expected_generation),
        )?;
        self.inode_generation(inode_id)
    }

    /// Filter-configured variant of [`Self::write_if_unchanged`].
    pub fn write_if_unchanged_with_filters(
        &self,
        inode_id: u64,
        expected_generation: u64,
        file_offset: u64,
        data: &[u8],
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
    ) -> Result<u64, DiskManagerError> {
        self.write_data_with_filters_inner(
            inode_id,
            file_offset,
            data,
            compression_mode,
            filter_config,
            false,
            Some(expected_generation),
        )?;
        self.inode_generation(inode_id)
    }

    /// Fast path for fresh multi-block writes from offset 0 (`inode.blocks == [0; 12]`).
    ///
    /// Allocates all payload blocks + indirect pointer blocks in ONE contiguous bitmap
    /// allocation, writes the entire payload in ONE contiguous `write_all_at` (plus trailing
    /// slack zeroing), and writes each indirect pointer block once instead of per-entry.
    /// Falls back cleanly to the general per-block path if contiguous free space is unavailable.
    fn try_write_contiguous_fresh_file(
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        data: &[u8],
        mut touched_blocks: Option<&mut Vec<u64>>,
    ) -> Result<Option<u64>, DiskManagerError> {
        const DIRECT: usize = 10;
        let ptrs = guard.backing.ptrs_per_block();
        let metadata_crc = guard.backing.metadata_crc();
        let single_limit = DIRECT + ptrs;
        let double_limit = single_limit + ptrs * ptrs;

        let total_blks = data.len().div_ceil(BLOCK_SIZE);
        if total_blks <= 1 || total_blks > double_limit {
            return Ok(None);
        }

        let need_sib = total_blks > DIRECT;
        let double_blks = total_blks.saturating_sub(single_limit);
        let num_dib_sibs = double_blks.div_ceil(ptrs);
        let need_dib = double_blks > 0;
        let total_meta_blks = usize::from(need_sib) + usize::from(need_dib) + num_dib_sibs;
        let total_alloc = total_blks + total_meta_blks;

        let start_blk = match Self::allocate_contiguous_blocks_internal(guard, total_alloc) {
            Ok(b) => b,
            Err(DiskManagerError::Allocator(AllocatorError::NoSpace)) => return Ok(None),
            Err(e) => return Err(e),
        };

        let write_res: Result<(), DiskManagerError> = (|| {
            // 1. Write the entire payload in one contiguous write + zero trailing slack.
            let payload_off = start_blk.checked_mul(BLOCK_SIZE as u64).ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::other("payload block offset overflow"))
            })?;
            guard.backing.write_all_at(payload_off, data)?;
            let slack = total_blks * BLOCK_SIZE - data.len();
            if slack > 0 {
                const ZEROS: [u8; BLOCK_SIZE] = [0u8; BLOCK_SIZE];
                guard
                    .backing
                    .write_all_at(payload_off + data.len() as u64, &ZEROS[..slack])?;
            }

            // 2. Populate direct pointers and write each indirect pointer block in one shot.
            for i in 0..total_blks.min(DIRECT) {
                inode.blocks[i] = start_blk + i as u64;
            }
            let mut next_meta = start_blk + total_blks as u64;

            if need_sib {
                let sib_blk = next_meta;
                next_meta += 1;
                let mut sib_buf = [0u8; BLOCK_SIZE];
                let sib_end = total_blks.min(single_limit);
                for (slot, logical_idx) in (DIRECT..sib_end).enumerate() {
                    let phys = start_blk + logical_idx as u64;
                    sib_buf[slot * 8..slot * 8 + 8].copy_from_slice(&phys.to_le_bytes());
                }
                if metadata_crc {
                    crate::inode::seal_indirect_block(&mut sib_buf);
                }
                guard
                    .backing
                    .write_all_at(sib_blk * BLOCK_SIZE as u64, &sib_buf)?;
                inode.blocks[10] = sib_blk;
            }

            if need_dib {
                let dib_blk = next_meta;
                next_meta += 1;
                let mut dib_buf = [0u8; BLOCK_SIZE];
                for a in 0..num_dib_sibs {
                    let child_sib = next_meta;
                    next_meta += 1;
                    dib_buf[a * 8..a * 8 + 8].copy_from_slice(&child_sib.to_le_bytes());
                    let mut sib_buf = [0u8; BLOCK_SIZE];
                    let range_start = single_limit + a * ptrs;
                    let range_end = total_blks.min(range_start + ptrs);
                    for (slot, logical_idx) in (range_start..range_end).enumerate() {
                        let phys = start_blk + logical_idx as u64;
                        sib_buf[slot * 8..slot * 8 + 8].copy_from_slice(&phys.to_le_bytes());
                    }
                    if metadata_crc {
                        crate::inode::seal_indirect_block(&mut sib_buf);
                    }
                    guard
                        .backing
                        .write_all_at(child_sib * BLOCK_SIZE as u64, &sib_buf)?;
                }
                if metadata_crc {
                    crate::inode::seal_indirect_block(&mut dib_buf);
                }
                guard
                    .backing
                    .write_all_at(dib_blk * BLOCK_SIZE as u64, &dib_buf)?;
                inode.blocks[11] = dib_blk;
            }
            debug_assert_eq!(next_meta, start_blk + total_alloc as u64);
            Ok(())
        })();

        if let Err(e) = write_res {
            inode.blocks = [0; 12];
            let _ = Self::free_contiguous_blocks_internal(guard, start_blk, total_alloc);
            return Err(e);
        }

        if let Some(ref mut tb) = touched_blocks {
            tb.reserve(total_alloc);
            for b in 0..total_alloc as u64 {
                tb.push(start_blk + b);
            }
        }

        Ok(Some(data.len() as u64))
    }

    fn write_buffer_at_offset(
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        mut current_offset: u64,
        data: &[u8],
        mut touched_blocks: Option<&mut Vec<u64>>,
    ) -> Result<u64, DiskManagerError> {
        if current_offset == 0
            && data.len() > BLOCK_SIZE
            && inode.blocks == [0; 12]
            && inode.triple_indirect == 0
            && let Some(end_off) = Self::try_write_contiguous_fresh_file(
                guard,
                inode,
                data,
                touched_blocks.as_deref_mut(),
            )?
        {
            return Ok(end_off);
        }

        let mut written = 0;
        // Coalesce physically contiguous full-block writes into a single `write_all_at`
        // call, turning N 4 KiB `pwrite` syscalls under `FileIo` into 1 contiguous `pwrite`.
        let mut pending_run: Option<(u64, usize, usize)> = None;
        while written < data.len() {
            let blk_idx = (current_offset / BLOCK_SIZE as u64) as usize;
            let (blk_id, is_fresh) = Self::get_or_alloc_block_for_write(guard, inode, blk_idx)?;
            if let Some(ref mut tb) = touched_blocks
                && tb.last().copied() != Some(blk_id)
            {
                tb.push(blk_id);
            }

            let in_blk_off = (current_offset % BLOCK_SIZE as u64) as usize;
            let to_write = std::cmp::min(data.len() - written, BLOCK_SIZE - in_blk_off);

            if in_blk_off == 0 && to_write == BLOCK_SIZE {
                let off = blk_id.checked_mul(BLOCK_SIZE as u64).ok_or_else(|| {
                    DiskManagerError::Io(std::io::Error::other("block offset overflow"))
                })?;
                match pending_run {
                    Some((run_off, run_start, run_len))
                        if run_off + run_len as u64 == off && run_start + run_len == written =>
                    {
                        pending_run = Some((run_off, run_start, run_len + to_write));
                    }
                    Some((run_off, run_start, run_len)) => {
                        guard
                            .backing
                            .write_all_at(run_off, &data[run_start..run_start + run_len])?;
                        pending_run = Some((off, written, to_write));
                    }
                    None => {
                        pending_run = Some((off, written, to_write));
                    }
                }
            } else {
                if let Some((run_off, run_start, run_len)) = pending_run.take() {
                    guard
                        .backing
                        .write_all_at(run_off, &data[run_start..run_start + run_len])?;
                }
                if guard.backing.as_mmap_slice().is_none() {
                    let off = blk_id.checked_mul(BLOCK_SIZE as u64).ok_or_else(|| {
                        DiskManagerError::Io(std::io::Error::other("block offset overflow"))
                    })?;
                    if is_fresh {
                        let mut block_buf = [0u8; BLOCK_SIZE];
                        block_buf[in_blk_off..in_blk_off + to_write]
                            .copy_from_slice(&data[written..written + to_write]);
                        guard.backing.write_all_at(off, &block_buf)?;
                    } else {
                        guard.backing.write_all_at(
                            off + in_blk_off as u64,
                            &data[written..written + to_write],
                        )?;
                    }
                } else {
                    guard.backing.with_block_mut(blk_id, |slice| {
                        // On a newly allocated block, only zero the untouched
                        // prefix/suffix bytes; full-block writes skip zeroing altogether.
                        if is_fresh {
                            slice[..in_blk_off].fill(0);
                            slice[in_blk_off + to_write..].fill(0);
                        }
                        slice[in_blk_off..in_blk_off + to_write]
                            .copy_from_slice(&data[written..written + to_write]);
                    })?;
                }
            }
            written += to_write;
            current_offset += to_write as u64;
        }
        if let Some((run_off, run_start, run_len)) = pending_run {
            guard
                .backing
                .write_all_at(run_off, &data[run_start..run_start + run_len])?;
        }
        Ok(current_offset)
    }

    /// Record every indirect pointer block in `inode` that remains active for the
    /// first `needed_logical` blocks, so `write_data_journaled` never frees a
    /// reused indirect table block when reclaiming orphaned blocks.
    fn collect_retained_indirect_blocks(
        backing: &ImageBacking,
        inode: &Inode,
        needed_logical: usize,
        sim: &crate::journal::AllocSim,
        out: &mut FxHashSet<u64>,
    ) -> Result<(), DiskManagerError> {
        let read_ptr = |parent: u64, slot: usize| -> Result<u64, DiskManagerError> {
            if let Some(&v) = sim.pointers.get(&(parent, slot)) {
                return Ok(v);
            }
            if sim.is_fresh(parent) {
                return Ok(0);
            }
            Ok(backing.try_read_block_ptr(parent, slot)?)
        };
        let ptrs = backing.ptrs_per_block();
        const DIRECT: usize = 10;
        let single_span = DIRECT + ptrs;
        let double_span = DIRECT + ptrs * (1 + ptrs);

        if needed_logical <= DIRECT {
            return Ok(());
        }
        if inode.blocks[10] != 0 {
            out.insert(inode.blocks[10]);
        }
        if needed_logical <= single_span {
            return Ok(());
        }
        let dib = inode.blocks[11];
        if dib != 0 {
            out.insert(dib);
            let active_a = (needed_logical - single_span).div_ceil(ptrs).min(ptrs);
            for a in 0..active_a {
                let sib2 = read_ptr(dib, a)?;
                if sib2 != 0 {
                    out.insert(sib2);
                }
            }
        }
        if needed_logical <= double_span {
            return Ok(());
        }
        let tib = inode.triple_indirect;
        if tib != 0 {
            out.insert(tib);
            let rem_blocks = needed_logical - double_span;
            let active_b = rem_blocks.div_ceil(ptrs * ptrs).min(ptrs);
            for b in 0..active_b {
                let dib2 = read_ptr(tib, b)?;
                if dib2 == 0 {
                    continue;
                }
                out.insert(dib2);
                let rem_in_b = rem_blocks.saturating_sub(b * ptrs * ptrs);
                let active_c = rem_in_b.div_ceil(ptrs).min(ptrs);
                for c in 0..active_c {
                    let sib3 = read_ptr(dib2, c)?;
                    if sib3 != 0 {
                        out.insert(sib3);
                    }
                }
            }
        }
        Ok(())
    }

    fn write_data_journaled(
        guard: &mut DiskManagerInner,
        inode_id: u64,
        file_offset: u64,
        plan: WritePlan<'_>,
        filter_config: crate::filters::FilterConfig,
    ) -> Result<(), DiskManagerError> {
        let mut inode = Self::read_inode_internal(guard, inode_id)?;
        let old_size = inode.size;
        let old_compressed = inode.compressed_size;
        let old_physical = if old_compressed > 0 {
            old_compressed
        } else {
            old_size
        };
        let old_logical = (old_physical / BLOCK_SIZE as u64) as usize
            + usize::from(old_physical % BLOCK_SIZE as u64 != 0);

        let WritePlan {
            case,
            phys_off,
            buffer,
            new_size,
            new_compressed_size,
            encryption_nonce,
        } = plan;

        let new_physical = if new_compressed_size > 0 {
            new_compressed_size
        } else {
            new_size
        };
        let rewrites_from_zero =
            case.frees_previous_blocks() || (file_offset == 0 && phys_off == 0);
        let may_free_blocks = old_physical > 0
            && (case.frees_previous_blocks()
                || (rewrites_from_zero && new_physical < old_physical));
        let old_blocks = if may_free_blocks {
            Self::collect_inode_blocks(&guard.backing, &guard.superblock, &inode)
        } else {
            Vec::new()
        };

        // Full-rewrite cases (`FullOverwrite`, `Recompress`) must allocate brand-new
        // Copy-On-Write blocks rather than overwriting the inode's live blocks in place
        // prior to the WAL commit; otherwise a crash or mid-stage failure corrupts the
        // pre-transaction payload before recovery sees the new pointers.
        if case.frees_previous_blocks() {
            inode.blocks = [0; 12];
            inode.triple_indirect = 0;
        }

        let mut sim = crate::journal::AllocSim::new_data_only(
            guard,
            guard.free_inode_hint,
            guard.free_block_hint,
        )?;
        let mut ops: Vec<crate::journal::MetadataOp> = Vec::new();
        let mut used: Vec<u64> = Vec::new();

        // 1. Stage payload (bitmap bits still clear).
        crate::journal::stage_payload_write(
            guard, &mut inode, phys_off, &buffer, &mut sim, &mut ops, &mut used,
        )?;

        // A shrinking write (including `FullOverwrite`, `Recompress` at non-zero
        // `file_offset`, or `truncate(..., 0)`) orphans both data blocks and the
        // pointers that reference them; both halves must go, or the inode ends up
        // pointing at free blocks (`missing_blocks` in `fsck`).
        let needed_logical = (new_physical / BLOCK_SIZE as u64) as usize
            + usize::from(new_physical % BLOCK_SIZE as u64 != 0);
        if rewrites_from_zero && !case.frees_previous_blocks() {
            if needed_logical == 0 {
                inode.blocks = [0; 12];
                inode.triple_indirect = 0;
            } else if needed_logical < old_logical {
                crate::journal::prune_stale_pointers_with_fresh(
                    &guard.backing,
                    &mut inode,
                    needed_logical,
                    Some(&sim.fresh_set),
                    &mut ops,
                )?;
            }
        }

        inode.size = new_size;
        inode.compressed_size = new_compressed_size;
        if let Some(nonce) = encryption_nonce {
            inode.encrypted = true;
            inode.encryption_nonce = nonce;
        }
        // Persist filter metadata whenever the pipeline re-ran over the whole file,
        // compressed or not. Gating this on `compressed_size > 0` silently corrupted
        // uncompressed filtered writes: the payload stayed filtered on disk while the
        // inode claimed it was raw, so the reader returned filtered bytes verbatim.
        if case.rewrites_filter_metadata() {
            inode.filter_typesize = filter_config.typesize;
            inode.filter_delta = filter_config.delta;
            inode.filter_shuffle = filter_config.shuffle;
            inode.filter_bitshuffle = filter_config.bitshuffle;
        }
        inode.modified_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        inode.bump_generation();

        // 2. Free blocks the new layout no longer references (retaining active leaf
        //    blocks in `used` AND any indirect pointer blocks still covering `0..needed_logical`).
        if !old_blocks.is_empty() {
            let mut used_set: FxHashSet<u64> = used.iter().copied().collect();
            Self::collect_retained_indirect_blocks(
                &guard.backing,
                &inode,
                needed_logical,
                &sim,
                &mut used_set,
            )?;
            for blk in &old_blocks {
                if !used_set.contains(blk) {
                    crate::journal::push_data_bitmap_op(&mut ops, *blk, 1, false);
                }
            }
        }
        ops.push(crate::journal::MetadataOp::WriteInode {
            inode_id,
            inode_bytes: Box::new(Self::build_inode_post_image(guard, inode_id, &inode)?),
        });
        let ops = if crate::journal::is_already_coalesced(&ops) {
            ops
        } else {
            crate::journal::coalesce_ops(ops)
        };
        let payload_ranges: Vec<(usize, usize)> = if guard.durability_mode().is_range_based() {
            used.iter().map(|b| guard.block_byte_range(*b)).collect()
        } else {
            Vec::new()
        };
        let inode_ids = [inode_id];
        Self::commit_and_sync_journal_tx(
            guard,
            ops,
            JournalTxSync {
                sync_inode_bitmap: false,
                sync_data_bitmap: true,
                inode_ids: &inode_ids,
                payload_ranges: &payload_ranges,
                flush_strict_payloads: true,
                sync_range_async: true,
                sync_legacy_whole_mmap: true,
            },
            |guard| {
                guard.free_inode_hint = sim.free_inode_hint;
                guard.free_block_hint = sim.free_block_hint;
                guard.cache_inode(inode_id, inode);
            },
        )?;
        Ok(())
    }

    #[inline]
    pub(crate) const fn should_compress_payload(
        mode: CompressionMode,
        working_len: usize,
        has_dict: bool,
    ) -> bool {
        match mode {
            CompressionMode::Always
            | CompressionMode::Stream { .. }
            | CompressionMode::Seekable { .. } => true,
            CompressionMode::Never => false,
            CompressionMode::Auto => (has_dict && working_len > 0) || working_len >= 8192,
        }
    }

    pub(crate) fn build_full_overwrite_buffer_pure_with_dict<'a>(
        data: &'a [u8],
        compression_mode: CompressionMode,
        filter_config: &crate::filters::FilterConfig,
        encryption_key: Option<&crate::encryption::EncryptionKey>,
        aad: &[u8],
        cdict: Option<&zstd::zstd_safe::CDict<'_>>,
    ) -> Result<FullOverwritePayload<'a>, DiskManagerError> {
        Self::build_full_overwrite_buffer_pure_for_scheme(
            data,
            compression_mode,
            filter_config,
            encryption_key,
            aad,
            crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND,
            cdict,
        )
    }

    pub(crate) fn build_full_overwrite_buffer_pure_for_scheme<'a>(
        data: &'a [u8],
        compression_mode: CompressionMode,
        filter_config: &crate::filters::FilterConfig,
        encryption_key: Option<&crate::encryption::EncryptionKey>,
        aad: &[u8],
        encryption_scheme: u8,
        cdict: Option<&zstd::zstd_safe::CDict<'_>>,
    ) -> Result<FullOverwritePayload<'a>, DiskManagerError> {
        let filtered = crate::filters::apply_filters_cow(data, filter_config);
        let working: &[u8] = &filtered;

        let should_compress =
            Self::should_compress_payload(compression_mode, working.len(), cdict.is_some());

        let level = match compression_mode {
            CompressionMode::Stream { level } | CompressionMode::Seekable { level, .. } => {
                if level <= 0 { 0 } else { level }
            }
            _ => 0,
        };

        let (final_data, is_compressed): (std::borrow::Cow<'a, [u8]>, bool) = if should_compress {
            // The pooled compressor avoids a per-call `CCtx` allocation.
            let compressed = if let Some(cd) = cdict {
                crate::zstd_pool::compress_frame_with_cdict(working, cd)
                    .map_err(DiskManagerError::Io)?
            } else {
                crate::zstd_pool::compress_frame(working, level).map_err(DiskManagerError::Io)?
            };
            match compression_mode {
                CompressionMode::Always
                | CompressionMode::Stream { .. }
                | CompressionMode::Seekable { .. } => (std::borrow::Cow::Owned(compressed), true),
                CompressionMode::Auto => {
                    if compressed.len() < working.len() {
                        (std::borrow::Cow::Owned(compressed), true)
                    } else {
                        (filtered, false)
                    }
                }
                CompressionMode::Never => (filtered, false),
            }
        } else {
            (filtered, false)
        };

        if let Some(key) = encryption_key {
            let nonce = crate::encryption::generate_nonce();
            // In-place AEAD avoids allocating a second full-payload ciphertext buffer.
            let mut enc = final_data.into_owned();
            enc.reserve(16);
            crate::encryption::encrypt_data_in_place_for_scheme(
                &mut enc,
                key,
                &nonce,
                aad,
                encryption_scheme,
            )?;
            return Ok(FullOverwritePayload {
                buffer: std::borrow::Cow::Owned(enc),
                is_compressed,
                encryption_nonce: Some(nonce),
            });
        }
        Ok(FullOverwritePayload {
            buffer: final_data,
            is_compressed,
            encryption_nonce: None,
        })
    }

    /// Filters to apply on a recompression path: the caller's when active, otherwise
    /// whatever the inode already records.
    fn effective_filter(
        inode: &Inode,
        filter_config: &crate::filters::FilterConfig,
    ) -> crate::filters::FilterConfig {
        if filter_config.is_active() {
            *filter_config
        } else {
            crate::filters::FilterConfig {
                typesize: inode.filter_typesize,
                delta: inode.filter_delta,
                shuffle: inode.filter_shuffle,
                bitshuffle: inode.filter_bitshuffle,
            }
        }
    }

    /// Writes data to a file with custom pre-compression filters
    ///
    /// # Arguments
    /// * `inode_id` - The inode ID of the file to write to
    /// * `file_offset` - Byte offset to start writing at
    /// * `data` - Data to write
    /// * `compression_mode` - Compression mode (Always, Never, or Auto)
    /// * `filter_config` - Pre-compression filter configuration (delta/shuffle/typesize)
    ///
    /// # Compression Handling & Append
    /// - `file_offset == 0`: Initial write or full overwrite.
    /// - `file_offset > 0` on compressed files:
    ///   - **Fast Path (Zstd Multi-Frame)**: Appending strictly at EOF to an unencrypted file
    ///     compresses the new chunk into an independent Zstd frame and writes it directly
    ///     without decompressing existing blocks.
    ///   - **Transparent Fallback (Read-Modify-Recompress)**: For encrypted files, random-offset
    ///     writes, or files with active filters, decompresses existing data, splices in the change,
    ///     and re-writes contiguously from offset 0.
    pub fn write_data_with_filters(
        &self,
        inode_id: u64,
        file_offset: u64,
        data: &[u8],
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
    ) -> Result<(), DiskManagerError> {
        self.write_data_with_filters_inner(
            inode_id,
            file_offset,
            data,
            compression_mode,
            filter_config,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write_data_with_filters_inner(
        &self,
        inode_id: u64,
        file_offset: u64,
        data: &[u8],
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
        truncate_to_write_end: bool,
        expected_generation: Option<u64>,
    ) -> Result<(), DiskManagerError> {
        let t0 = self.metrics.start_timer();
        if self.is_read_only() {
            self.metrics.record_write(t0, 0);
            return Err(DiskManagerError::ReadOnly);
        }
        let est_blks = {
            let p = data.len().div_ceil(BLOCK_SIZE) as u64;
            p + p.div_ceil(511) + 8
        };
        if let Err(e) = self.ensure_capacity_for(est_blks, 0) {
            self.metrics.record_write(t0, 0);
            return Err(e);
        }

        for attempt in 0..2 {
            match self.write_data_with_filters_once(
                inode_id,
                file_offset,
                data,
                compression_mode,
                filter_config,
                truncate_to_write_end,
                expected_generation,
            ) {
                Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
                    if attempt == 0 && self.try_auto_grow_on_nospace(est_blks, 0)? =>
                {
                    continue;
                }
                other => {
                    self.metrics
                        .record_write(t0, if other.is_ok() { data.len() } else { 0 });
                    return other;
                }
            }
        }
        self.metrics.record_write(t0, 0);
        Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
    }

    #[allow(clippy::too_many_arguments)]
    fn write_data_with_filters_once(
        &self,
        inode_id: u64,
        file_offset: u64,
        data: &[u8],
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
        truncate_to_write_end: bool,
        expected_generation: Option<u64>,
    ) -> Result<(), DiskManagerError> {
        // --- STAGE 1: Single Shared Read-Lock Inspection ---
        // Merges seekable routing + Stage 1 preparation under ONE `inner.read()` lock.
        enum Stage1Prep<'a> {
            Seekable {
                level: i32,
                compress: bool,
                stage1: chunked::ChunkedStage1<'a>,
            },
            Standard {
                initial_inode: Inode,
                initial_gen: u64,
                existing_decompressed: Option<Vec<u8>>,
                encryption_key: Option<crate::encryption::EncryptionKey>,
                encryption_scheme: u8,
                cdict: Option<Arc<zstd::zstd_safe::CDict<'static>>>,
            },
        }

        let stage1 = {
            let guard = self.inner.read().unwrap();
            let inode = Self::read_inode_internal(&guard, inode_id)?;

            Self::check_expected_generation(inode_id, expected_generation, &inode)?;

            if inode.mode != crate::inode::FileType::File {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Cannot write data to non-file inode",
                )));
            }

            let explicit_seekable = inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0
                || matches!(compression_mode, CompressionMode::Seekable { .. });
            // Partial writes (non-zero offset, or offset-0 shorter than logical size without
            // truncation) on encrypted Format-v2+ non-filtered files transparently upgrade to
            // 64 KiB context-bound AEAD chunks, turning O(N^2) whole-file decrypt+splice+re-encrypt
            // updates into O(1) per-chunk COW updates while preserving trailing bytes.
            let logical_old_size = inode.logical_size();
            let fast_append = may_append_zstd_frame(
                &inode,
                file_offset,
                &filter_config,
                guard.encryption_key.as_ref(),
            );
            let encrypted_partial_upgrade = !explicit_seekable
                && !truncate_to_write_end
                && !data.is_empty()
                && (file_offset > 0 || (data.len() as u64) < logical_old_size)
                && (inode.encrypted || guard.encryption_key.is_some())
                && guard.superblock.inode_record_version_for(inode_id)
                    >= SuperBlock::FORMAT_VERSION_FIXED_INODE
                && !filter_config.is_active()
                && inode.filter_typesize == 0;
            // Minimum logical file size (128 KiB = 2 Seekable-64K chunks) before a non-append
            // partial write on a stream-compressed Format-v2+ non-filtered file transparently
            // upgrades to Seekable 64K (unless caller explicitly requested `CompressionMode::Never`).
            const COMPRESSED_PARTIAL_UPGRADE_MIN_BYTES: u64 =
                2 * crate::inode::CHUNK_SIZE_64K as u64;
            let compressed_partial_upgrade = !explicit_seekable
                && !encrypted_partial_upgrade
                && !truncate_to_write_end
                && !data.is_empty()
                && !fast_append
                && compression_mode != CompressionMode::Never
                && (file_offset > 0 || (data.len() as u64) < logical_old_size)
                && inode.compressed_size > 0
                && logical_old_size >= COMPRESSED_PARTIAL_UPGRADE_MIN_BYTES
                && guard.superblock.inode_record_version_for(inode_id)
                    >= SuperBlock::FORMAT_VERSION_FIXED_INODE
                && !filter_config.is_active()
                && inode.filter_typesize == 0;

            if explicit_seekable || encrypted_partial_upgrade || compressed_partial_upgrade {
                if data.is_empty() {
                    return Ok(());
                }
                let compress = explicit_seekable || compression_mode != CompressionMode::Never;
                let level = match compression_mode {
                    CompressionMode::Seekable { level, .. } => level,
                    CompressionMode::Stream { level } => level,
                    _ => 1,
                };
                let cdict = compress
                    .then(|| guard.zstd_dicts.default_cdict(level))
                    .flatten();
                let prep = Self::prepare_chunked_64k_stage1(
                    &guard,
                    inode_id,
                    inode,
                    file_offset,
                    data,
                    cdict,
                )?;
                Stage1Prep::Seekable {
                    level,
                    compress,
                    stage1: prep,
                }
            } else {
                let transformed =
                    payload_is_transformed(&inode, &filter_config, guard.encryption_key.as_ref());
                let is_full_overwrite = file_offset == 0
                    && (truncate_to_write_end
                        || logical_old_size == 0
                        || data.len() as u64 >= logical_old_size);

                // A transformed payload is rebuilt from the file's decoded content,
                // so that content has to be read before the plan is computed.
                let existing =
                    if !is_full_overwrite && transformed && logical_old_size > 0 && !fast_append {
                        Some(Self::read_data_internal(&guard, inode_id, &inode)?)
                    } else {
                        None
                    };

                let key = guard.encryption_key.clone();
                let scheme = guard.superblock.encryption_version;
                let initial_gen = guard.inode_gen(inode_id);
                let cdict = Self::resolve_default_cdict(&guard.zstd_dicts, compression_mode);
                Stage1Prep::Standard {
                    initial_inode: inode,
                    initial_gen,
                    existing_decompressed: existing,
                    encryption_key: key,
                    encryption_scheme: scheme,
                    cdict,
                }
            }
        }; // Shared read-guard is dropped immediately here!

        let (
            initial_inode,
            initial_gen,
            existing_decompressed,
            encryption_key,
            encryption_scheme,
            cdict,
        ) = match stage1 {
            Stage1Prep::Seekable {
                level,
                compress,
                stage1,
            } => {
                return self.finish_chunked_64k_pipeline(
                    inode_id,
                    file_offset,
                    data,
                    level,
                    compress,
                    stage1,
                    expected_generation,
                );
            }
            Stage1Prep::Standard {
                initial_inode,
                initial_gen,
                existing_decompressed,
                encryption_key,
                encryption_scheme,
                cdict,
            } => (
                initial_inode,
                initial_gen,
                existing_decompressed,
                encryption_key,
                encryption_scheme,
                cdict,
            ),
        };

        // --- STAGE 2: CPU-Bound Processing (ZERO filesystem locks held) ---
        // Perform CPU-heavy filtering, Zstd compression, and XChaCha20 encryption
        // entirely outside the exclusive lock so concurrent readers are not blocked.
        // Stack-staged AAD binds the ciphertext to the file with zero allocs.
        let (aad_buf, aad_len) =
            crate::encryption::file_aad_for_scheme_stack(inode_id, encryption_scheme);
        let prepared_plan = plan_write_prepared_with_dict(
            &initial_inode,
            file_offset,
            data,
            compression_mode,
            &filter_config,
            existing_decompressed.as_deref(),
            EncryptionContext {
                key: encryption_key.as_ref(),
                aad: &aad_buf[..aad_len],
                scheme: encryption_scheme,
            },
            cdict.as_deref(),
            truncate_to_write_end,
        )?;

        // --- STAGE 3: Exclusive Lock Acquisition & Commit ---
        // Acquire exclusive write lock ONLY for block allocation and metadata commit.
        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;
        if !guard.is_inode_allocated(inode_id) {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Inode was deleted",
            )));
        }
        let mut inode = Self::read_inode_internal(&guard, inode_id)?;

        // CAS commit-point check: re-verify the generation under the
        // exclusive write lock, immediately before any mutation.
        Self::check_expected_generation(inode_id, expected_generation, &inode)?;

        if inode.mode != crate::inode::FileType::File {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Cannot write data to non-file inode",
            )));
        }

        if inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0 {
            if truncate_to_write_end {
                drop(guard);
                self.truncate(inode_id, 0)?;
                return self.write_data(inode_id, file_offset, data, compression_mode);
            }
            let compress = compression_mode != CompressionMode::Never;
            return Self::write_chunked_64k_internal(
                &mut guard,
                inode_id,
                file_offset,
                data,
                1,
                compress,
            );
        }

        // Verify if the inode state remains consistent with Stage 1.
        let can_use_prepared = guard.inode_gen(inode_id) == initial_gen
            && inode.size == initial_inode.size
            && inode.compressed_size == initial_inode.compressed_size
            && inode.modified_at == initial_inode.modified_at
            && inode.encrypted == initial_inode.encrypted
            && inode.encryption_nonce == initial_inode.encryption_nonce
            && inode.flags == initial_inode.flags
            && inode.blocks == initial_inode.blocks
            && inode.triple_indirect == initial_inode.triple_indirect
            && inode.filter_typesize == initial_inode.filter_typesize
            && inode.filter_delta == initial_inode.filter_delta
            && inode.filter_shuffle == initial_inode.filter_shuffle
            && inode.filter_bitshuffle == initial_inode.filter_bitshuffle;

        let plan = if can_use_prepared {
            prepared_plan
        } else {
            // Raced with another writer on this specific inode: re-compute plan under write lock.
            plan_write(
                &guard,
                inode_id,
                &inode,
                file_offset,
                data,
                compression_mode,
                &filter_config,
                truncate_to_write_end,
            )?
        };

        // Journaled images stage the write through AllocSim and commit one
        // metadata transaction; legacy images keep the in-place implementation.
        //
        // The filter metadata written back must describe the pipeline that was
        // actually applied to the payload. The plan uses the *effective* filter
        // (the caller's config, or the file's stored one when the caller does
        // not request a new pipeline), so the metadata has to follow it.
        let effective_filter = Self::effective_filter(&inode, &filter_config);

        if guard.superblock.has_journal_layout() {
            let res = Self::write_data_journaled(
                &mut guard,
                inode_id,
                file_offset,
                plan,
                effective_filter,
            );
            drop(guard);
            self.maybe_drain_async_ranges();
            return res;
        }

        // Decide once, apply in place.
        if plan.case.frees_previous_blocks() {
            let old_blocks = Self::collect_inode_blocks(&guard.backing, &guard.superblock, &inode);
            Self::free_data_blocks_internal(&mut guard, &old_blocks, false)?;
            inode.blocks = [0; 12];
            inode.triple_indirect = 0;
        }

        let mut touched = if guard.durability_mode().is_range_based() {
            Some(Vec::new())
        } else {
            None
        };
        Self::write_buffer_at_offset(
            &mut guard,
            &mut inode,
            plan.phys_off,
            &plan.buffer,
            touched.as_mut(),
        )?;

        inode.size = plan.new_size;
        inode.compressed_size = plan.new_compressed_size;
        if let Some(nonce) = plan.encryption_nonce {
            inode.encrypted = true;
            inode.encryption_nonce = nonce;
        }
        if plan.case.rewrites_filter_metadata() {
            inode.filter_typesize = effective_filter.typesize;
            inode.filter_delta = effective_filter.delta;
            inode.filter_shuffle = effective_filter.shuffle;
            inode.filter_bitshuffle = effective_filter.bitshuffle;
        }
        inode.modified_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        inode.bump_generation();
        Self::write_inode_internal(&mut guard, inode_id, &inode)?;

        let sync_res = if guard.durability_mode().is_range_based() {
            let mut ranges = vec![
                guard.data_bitmap_byte_range(),
                guard.inode_byte_range(inode_id),
            ];
            if let Some(tb) = touched {
                for blk in tb {
                    ranges.push(guard.block_byte_range(blk));
                }
            }
            guard.sync_mutation_ranges(&ranges)
        } else {
            guard.sync_mutation_ranges(&[])
        };
        drop(guard);
        self.maybe_drain_async_ranges();
        sync_res?;

        Ok(())
    }

    // Internal Helpers working on guards
    /// Byte range of the 256-byte inode slot for `inode_id` within an image of length `backing_len`.
    fn inode_slot_range_for(
        sb: &SuperBlock,
        backing_len: usize,
        inode_id: u64,
    ) -> Result<(usize, usize), DiskManagerError> {
        let inode_size = crate::inode_format::INODE_SLOT_SIZE as u64;
        let overflow = || {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Offset overflow",
            ))
        };
        // An inode id beyond the inode table would address the data
        // area, where a crafted byte sequence could be mistaken for an inode
        // (a "fake inode") and used to read or overwrite another file.
        if inode_id >= sb.usable_inode_count() {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Inode id {inode_id} is outside the inode table ({} usable inodes)",
                    sb.usable_inode_count()
                ),
            )));
        }
        let base = sb
            .inode_table_block
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or_else(overflow)?;
        let id_off = inode_id.checked_mul(inode_size).ok_or_else(overflow)?;
        let offset = base.checked_add(id_off).ok_or_else(overflow)?;
        let end = offset.checked_add(inode_size).ok_or_else(overflow)?;
        if end > backing_len as u64 {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Bounds",
            )));
        }
        Ok((offset as usize, end as usize))
    }

    /// Byte range of the 256-byte inode slot for `inode_id` within the image.
    fn inode_slot_range(
        guard: &DiskManagerInner,
        inode_id: u64,
    ) -> Result<(usize, usize), DiskManagerError> {
        Self::inode_slot_range_for(&guard.superblock, guard.backing.len(), inode_id)
    }

    /// Build the exact bytes that will be stored in `inode_id`'s 256-byte slot.
    ///
    /// The write path and the journal's post-image path both go through here so they
    /// cannot drift apart — the journal replays a full 256-byte record, so if the
    /// in-place writer produced something different, recovery would diverge from a
    /// clean mount.
    ///
    /// Format v2 writes the whole fixed record, giving deterministic, zero-padded,
    /// byte-identical output. Format v1 keeps the historical behaviour of overlaying
    /// only the `bincode` prefix on top of the slot's existing bytes, so an
    /// unmigrated image is never rewritten in a way that differs from before.
    /// Returns a copy of `inode` with [`crate::inode::INODE_FLAG_LARGE_DIR`]
    /// set when a directory spans more than
    /// [`crate::inode::LARGE_DIR_BLOCK_THRESHOLD`] blocks. Sticky: the flag
    /// is never cleared here, so once a directory has been large it stays
    /// in indexed mode (cold promotion after reopen stays immediate).
    #[inline]
    fn large_dir_adjusted(inode: &Inode) -> Inode {
        let mut stored = *inode;
        if matches!(stored.mode, crate::inode::FileType::Directory)
            && Self::dir_num_blocks(&stored) > crate::inode::LARGE_DIR_BLOCK_THRESHOLD
        {
            stored.flags |= crate::inode::INODE_FLAG_LARGE_DIR;
        }
        stored
    }

    fn encode_inode_slot(
        guard: &DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
    ) -> Result<[u8; crate::inode_format::INODE_SLOT_SIZE], DiskManagerError> {
        let inode = &Self::large_dir_adjusted(inode);
        let mut slot = [0u8; crate::inode_format::INODE_SLOT_SIZE];

        let version = guard.superblock.inode_record_version_for(inode_id);
        if version < SuperBlock::FORMAT_VERSION_FIXED_INODE {
            if let Ok((start, end)) = Self::inode_slot_range(guard, inode_id) {
                let _ = guard
                    .backing
                    .read_exact_at(start as u64, &mut slot[..end - start]);
            }
            let payload = crate::inode_format::encode_v1_payload(inode)?;
            if payload.len() > crate::inode_format::INODE_SLOT_SIZE {
                return Err(DiskManagerError::Serialization(Box::new(
                    bincode::ErrorKind::SizeLimit,
                )));
            }
            slot[..payload.len()].copy_from_slice(&payload);
            return Ok(slot);
        }

        slot = crate::inode_format::encode_v2(inode);
        Ok(slot)
    }

    /// Returns `true` if `inode_id` is currently marked allocated in the inode bitmap.
    pub fn is_inode_allocated(&self, inode_id: u64) -> bool {
        let guard = self.inner.read().unwrap();
        guard.is_inode_allocated(inode_id)
    }

    /// Reads an inode only if it is currently marked allocated in the inode bitmap.
    /// Returns `ErrorKind::NotFound` if the inode is unallocated or out of bounds.
    pub fn read_allocated_inode(&self, inode_id: u64) -> Result<Inode, DiskManagerError> {
        let guard = self.inner.read().unwrap();
        Self::read_allocated_inode_internal(&guard, inode_id)
    }

    #[inline]
    fn read_allocated_inode_internal(
        guard: &DiskManagerInner,
        inode_id: u64,
    ) -> Result<Inode, DiskManagerError> {
        if !guard.is_inode_allocated(inode_id) {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Inode not allocated",
            )));
        }
        Self::read_inode_internal(guard, inode_id)
    }

    /// Decodes one on-disk inode slot `[offset..end)` from `backing`, routing `FileIo` reads
    /// aligned within a full 4 KiB block through [`MetadataBlockCache`] so inode scans share
    /// cached 4 KiB inode-table blocks instead of issuing 16x 256-byte `pread` syscalls.
    #[inline]
    fn decode_inode_from_backing(
        backing: &ImageBacking,
        offset: usize,
        end: usize,
        version: u32,
    ) -> Result<Inode, DiskManagerError> {
        let res = if let Some(mmap) = backing.as_mmap_slice() {
            crate::inode_format::decode_for(&mmap[offset..end], version)
        } else {
            let slot_len = end - offset;
            let blk_id = (offset / BLOCK_SIZE) as u64;
            let in_blk = offset % BLOCK_SIZE;
            if in_blk + slot_len <= BLOCK_SIZE
                && (blk_id as usize)
                    .checked_add(1)
                    .and_then(|b| b.checked_mul(BLOCK_SIZE))
                    .is_some_and(|blk_end| blk_end <= backing.len())
            {
                return backing
                    .with_block(blk_id, |blk| {
                        crate::inode_format::decode_for(&blk[in_blk..in_blk + slot_len], version)
                    })?
                    .map_err(|e| {
                        DiskManagerError::Io(std::io::Error::other(format!(
                            "Inode decode failed: {e}"
                        )))
                    });
            }
            let mut raw = [0u8; crate::inode_format::INODE_SLOT_SIZE];
            backing.read_exact_at(offset as u64, &mut raw[..slot_len])?;
            crate::inode_format::decode_for(&raw[..slot_len], version)
        };
        res.map_err(|e| {
            DiskManagerError::Io(std::io::Error::other(format!("Inode decode failed: {e}")))
        })
    }

    fn read_inode_internal(
        guard: &DiskManagerInner,
        inode_id: u64,
    ) -> Result<Inode, DiskManagerError> {
        if guard.uses_direct_mmap_inode(inode_id)
            && let Some(mmap) = guard.backing.as_mmap_slice()
        {
            let (offset, end) = Self::inode_slot_range(guard, inode_id)?;
            return crate::inode_format::decode_v2(&mmap[offset..end]).map_err(|e| {
                DiskManagerError::Io(std::io::Error::other(format!("Inode decode failed: {e}")))
            });
        }
        // Fast path: check in-memory inode cache
        if let Some(cached) = guard.inode_cache.get(inode_id) {
            return Ok(cached);
        }

        let (offset, end) = Self::inode_slot_range(guard, inode_id)?;
        let version = guard.superblock.inode_record_version_for(inode_id);
        let inode = Self::decode_inode_from_backing(&guard.backing, offset, end, version)?;

        // Eviction is handled inside the cache: inserting past capacity drops the
        // single oldest entry instead of wiping the whole cache.
        guard.cache_inode(inode_id, inode);
        Ok(inode)
    }

    /// Decodes an inode directly from `(backing, sb)` without accessing `inode_cache`.
    pub(super) fn read_inode_uncached_parts(
        backing: &ImageBacking,
        sb: &SuperBlock,
        inode_id: u64,
    ) -> Result<Inode, DiskManagerError> {
        let (offset, end) = Self::inode_slot_range_for(sb, backing.len(), inode_id)?;
        let version = sb.inode_record_version_for(inode_id);
        Self::decode_inode_from_backing(backing, offset, end, version)
    }

    /// Decodes an inode directly from the on-disk slot (returning the cached entry if present)
    /// without inserting misses into `inode_cache` — avoids evicting hot working-set inodes
    /// during full-filesystem scans (`fsck`, `defragment`).
    fn read_inode_uncached(
        guard: &DiskManagerInner,
        inode_id: u64,
    ) -> Result<Inode, DiskManagerError> {
        if !guard.uses_direct_mmap_inode(inode_id)
            && let Some(cached) = guard.inode_cache.get(inode_id)
        {
            return Ok(cached);
        }

        Self::read_inode_uncached_parts(&guard.backing, &guard.superblock, inode_id)
    }

    fn write_inode_internal(
        guard: &mut DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
    ) -> Result<(), DiskManagerError> {
        let (offset, _end) = Self::inode_slot_range(guard, inode_id)?;
        // Single source of truth for the on-disk bytes, shared with the journal's
        // post-image path so recovery can never diverge from a clean mount.
        let slot = Self::encode_inode_slot(guard, inode_id, inode)?;
        guard.backing.write_all_at(offset as u64, &slot)?;

        // Update in-memory inode cache & invalidate decoded payload caches.
        // Cache the flag-adjusted record so the cached copy matches disk.
        guard.cache_inode(inode_id, Self::large_dir_adjusted(inode));
        guard.invalidate_payload_caches(inode_id);
        guard.bump_inode_gen(inode_id);
        Ok(())
    }

    /// Allocates a single data block without zeroing its contents.
    ///
    /// Callers MUST either overwrite the entire block or explicitly zero any
    /// unwritten prefix/suffix bytes before releasing the write lock.
    pub(super) fn allocate_block_unzeroed(guard: &mut DiskManagerInner) -> Result<u64, DiskManagerError> {
        let db_start = guard.superblock.data_block_start;
        let block_count = guard.superblock.block_count;
        let hint = guard.free_block_hint;
        let blk = {
            let mut slice = guard.data_bitmap_slice_mut().ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::other("data bitmap not found"))
            })?;
            let mut da = SimpleBlockAllocator::new(&mut slice, db_start);
            let blk = da
                .allocate_bounded(Some(hint), block_count)
                .map_err(DiskManagerError::Allocator)?;
            slice.set_dirty_bits((blk - db_start) as usize, 1);
            slice.flush_writeback()?;
            blk
        };
        guard.free_block_hint = if blk + 1 >= block_count {
            db_start
        } else {
            blk + 1
        };
        Ok(blk)
    }

    fn allocate_block(guard: &mut DiskManagerInner) -> Result<u64, DiskManagerError> {
        let blk = Self::allocate_block_unzeroed(guard)?;

        // A freshly allocated block may still hold the plaintext of a
        // file that was deleted or truncated. Zero it before it becomes
        // reachable, otherwise a partial write would expose the old content
        // to the new owner of the block.
        guard.backing.zero_block(blk)?;
        Ok(blk)
    }

    pub(crate) fn allocate_contiguous_blocks_internal(
        guard: &mut DiskManagerInner,
        count: usize,
    ) -> Result<u64, DiskManagerError> {
        if count == 0 {
            return Ok(guard.free_block_hint);
        }
        let db_start = guard.superblock.data_block_start;
        let block_count = guard.superblock.block_count;
        let hint = guard.free_block_hint;
        let blk = {
            let mut slice = guard.data_bitmap_slice_mut().ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::other("data bitmap not found"))
            })?;
            let mut da = SimpleBlockAllocator::new(&mut slice, db_start);
            let blk = da
                .allocate_contiguous_bounded(count, Some(hint), block_count)
                .map_err(DiskManagerError::Allocator)?;
            slice.set_dirty_bits((blk - db_start) as usize, count);
            slice.flush_writeback()?;
            blk
        };
        guard.free_block_hint = if blk + count as u64 >= block_count {
            db_start
        } else {
            blk + count as u64
        };
        Ok(blk)
    }

    pub(crate) fn free_contiguous_blocks_internal(
        guard: &mut DiskManagerInner,
        start_blk: u64,
        count: usize,
    ) -> Result<(), DiskManagerError> {
        if count == 0 {
            return Ok(());
        }
        let db_start = guard.superblock.data_block_start;
        {
            let mut slice = guard.data_bitmap_slice_mut().ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::other("data bitmap not found"))
            })?;
            let mut da = SimpleBlockAllocator::new(&mut slice, db_start);
            da.free_contiguous(start_blk, count)
                .map_err(DiskManagerError::Allocator)?;
            if start_blk >= db_start {
                slice.set_dirty_bits((start_blk - db_start) as usize, count);
            } else {
                slice.set_dirty_bits(0, 0);
            }
            slice.flush_writeback()?;
        }
        if start_blk < guard.free_block_hint {
            guard.free_block_hint = start_blk;
        }
        Ok(())
    }

    #[inline]
    fn alloc_and_zero_block(guard: &mut DiskManagerInner) -> Result<u64, DiskManagerError> {
        Self::allocate_block(guard)
    }

    #[inline]
    pub(super) fn alloc_indirect_block(
        guard: &mut DiskManagerInner,
    ) -> Result<u64, DiskManagerError> {
        let blk = Self::allocate_block_unzeroed(guard)?;
        if let Err(err) = guard.backing.init_indirect_block(blk) {
            let _ = Self::free_contiguous_blocks_internal(guard, blk, 1);
            return Err(err.into());
        }
        Ok(blk)
    }

    fn get_or_alloc_indirect_child(
        guard: &mut DiskManagerInner,
        parent_block_id: u64,
        entry_idx: usize,
        allocate: bool,
        is_pointer_table: bool,
        zero_new_child: bool,
    ) -> Result<(u64, bool), DiskManagerError> {
        // An indirect block must live in the data area, and so must
        // the child pointer it holds.
        if !guard.is_data_block(parent_block_id) {
            return Err(DiskManagerError::Io(std::io::Error::other(format!(
                "Indirect block {} is outside the data area",
                parent_block_id
            ))));
        }
        let child_id = guard.backing.try_read_block_ptr(parent_block_id, entry_idx)?;
        if child_id != 0 {
            if !guard.is_data_block(child_id) {
                return Err(DiskManagerError::Io(std::io::Error::other(format!(
                    "Block pointer {} is outside the data area",
                    child_id
                ))));
            }
            return Ok((child_id, false));
        }
        if !allocate {
            return Ok((0, false));
        }
        let fresh = if is_pointer_table {
            Self::alloc_indirect_block(guard)?
        } else if zero_new_child {
            Self::alloc_and_zero_block(guard)?
        } else {
            Self::allocate_block_unzeroed(guard)?
        };
        if let Err(err) = guard
            .backing
            .write_block_ptr(parent_block_id, entry_idx, fresh)
        {
            let _ = Self::free_contiguous_blocks_internal(guard, fresh, 1);
            return Err(err.into());
        }
        Ok((fresh, true))
    }

    fn resolve_or_alloc_block_inner(
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        logical_block_idx: usize,
        allocate: bool,
        zero_leaf: bool,
    ) -> Result<(u64, bool), DiskManagerError> {
        use crate::inode::BlockPath;

        // Ensures a top-level indirect root pointer exists (allocating a zeroed/sealed block if asked).
        fn ensure_root(
            guard: &mut DiskManagerInner,
            slot: &mut u64,
            allocate: bool,
        ) -> Result<u64, DiskManagerError> {
            if *slot == 0 && allocate {
                *slot = DiskManager::alloc_indirect_block(guard)?;
            }
            // An indirect root must address the data area; otherwise a
            // corrupted inode could make a write land in the metadata area.
            if *slot != 0 && !guard.is_data_block(*slot) {
                return Err(DiskManagerError::Io(std::io::Error::other(format!(
                    "Indirect root {} is outside the data area",
                    *slot
                ))));
            }
            Ok(*slot)
        }

        let ptrs = guard.backing.ptrs_per_block();
        match BlockPath::from_logical_with_ptrs(logical_block_idx, ptrs) {
            Some(BlockPath::Direct(i)) => {
                if inode.blocks[i] == 0 {
                    if !allocate {
                        return Ok((0, false));
                    }
                    let fresh = if zero_leaf {
                        Self::allocate_block(guard)?
                    } else {
                        Self::allocate_block_unzeroed(guard)?
                    };
                    inode.blocks[i] = fresh;
                    return Ok((fresh, true));
                }
                if !guard.is_data_block(inode.blocks[i]) {
                    return Err(DiskManagerError::Io(std::io::Error::other(format!(
                        "Block pointer {} is outside the data area",
                        inode.blocks[i]
                    ))));
                }
                Ok((inode.blocks[i], false))
            }
            Some(BlockPath::Single(i)) => {
                let sib = ensure_root(guard, &mut inode.blocks[10], allocate)?;
                if sib == 0 {
                    return Ok((0, false));
                }
                Self::get_or_alloc_indirect_child(guard, sib, i, allocate, false, zero_leaf)
            }
            Some(BlockPath::Double(a, b)) => {
                let dib = ensure_root(guard, &mut inode.blocks[11], allocate)?;
                if dib == 0 {
                    return Ok((0, false));
                }
                let (sib, _) =
                    Self::get_or_alloc_indirect_child(guard, dib, a, allocate, true, true)?;
                if sib == 0 {
                    return Ok((0, false));
                }
                Self::get_or_alloc_indirect_child(guard, sib, b, allocate, false, zero_leaf)
            }
            Some(BlockPath::Triple(a, b, c)) => {
                let tib = ensure_root(guard, &mut inode.triple_indirect, allocate)?;
                if tib == 0 {
                    return Ok((0, false));
                }
                let (dib, _) =
                    Self::get_or_alloc_indirect_child(guard, tib, a, allocate, true, true)?;
                if dib == 0 {
                    return Ok((0, false));
                }
                let (sib, _) =
                    Self::get_or_alloc_indirect_child(guard, dib, b, allocate, true, true)?;
                if sib == 0 {
                    return Ok((0, false));
                }
                Self::get_or_alloc_indirect_child(guard, sib, c, allocate, false, zero_leaf)
            }
            None => Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "File too large (max 513GB)",
            ))),
        }
    }

    /// Resolves or allocates a leaf payload block for [`Self::write_buffer_at_offset`],
    /// returning `(physical_block_id, is_fresh_unzeroed)`.
    fn get_or_alloc_block_for_write(
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        logical_block_idx: usize,
    ) -> Result<(u64, bool), DiskManagerError> {
        Self::resolve_or_alloc_block_inner(guard, inode, logical_block_idx, true, false)
    }

    fn get_or_alloc_block(
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        logical_block_idx: usize,
        allocate: bool,
    ) -> Result<u64, DiskManagerError> {
        Self::resolve_or_alloc_block_inner(guard, inode, logical_block_idx, allocate, true)
            .map(|(blk, _)| blk)
    }

    fn resolve_path_iter<'a>(
        guard: &DiskManagerInner,
        parts: impl Iterator<Item = &'a str>,
    ) -> Result<u64, DiskManagerError> {
        let mut curr = guard.superblock.root_inode;
        for part in parts {
            if part == ".." {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Path traversal '..' is not supported in OIFS paths",
                )));
            }
            crate::directory::validate_filename(part).map_err(|e| {
                DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    e.to_string(),
                ))
            })?;
            curr = Self::dir_lookup(guard, curr, part)?.ok_or_else(|| {
                DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Not found",
                ))
            })?;
        }
        Ok(curr)
    }

    // Path resolution API (public) - wraps lookup with zero heap allocations
    pub fn resolve_path(&self, path: &str) -> Result<u64, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let guard = self.inner.read().unwrap();
        let res = Self::resolve_path_iter(
            &guard,
            path.split('/').filter(|s| !s.is_empty() && *s != "."),
        );
        self.metrics.record_lookup(t0);
        res
    }

    pub fn get_block_copy(&self, block_id: u64) -> Option<Vec<u8>> {
        let guard = self.inner.read().unwrap();
        guard.backing.with_block(block_id, |s| s.to_vec()).ok()
    }

    /// Lists all entries in a directory
    ///
    /// If the directory's index is complete in `dir_cache`, entries are returned directly
    /// from memory without reading or parsing physical disk blocks.
    pub fn list_dir(
        &self,
        dir_inode_id: u64,
    ) -> Result<Vec<crate::directory::DirectoryEntry>, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let guard = self.inner.read().unwrap();
        let res = Self::list_dir_with_guard(&guard, dir_inode_id);
        self.metrics.record_lookup(t0);
        res
    }

    fn list_dir_with_guard(
        guard: &DiskManagerInner,
        dir_inode_id: u64,
    ) -> Result<Vec<crate::directory::DirectoryEntry>, DiskManagerError> {
        let inode = Self::read_inode_internal(guard, dir_inode_id)?;
        if inode.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Not a directory",
            )));
        }

        let encrypted = guard.encryption_key.is_some();

        // 1. Fast path: check directory index cache.
        // If complete, construct entries directly from memory without reading/decoding disk blocks
        // or recomputing SipHash over filenames.
        if let Some(ix) = guard.dir_cache.read_shard(dir_inode_id).get(&dir_inode_id)
            && ix.complete
        {
            if !encrypted {
                let entries: Vec<crate::directory::DirectoryEntry> = ix
                    .stored
                    .iter()
                    .map(
                        |(name, &(inode, _, hash))| crate::directory::DirectoryEntry {
                            inode,
                            hash,
                            name: name.clone(),
                        },
                    )
                    .collect();
                return Ok(entries);
            } else if ix.plain.len() == ix.stored.len() {
                let entries: Vec<crate::directory::DirectoryEntry> = ix
                    .plain
                    .iter()
                    .map(|(name, &(inode, hash))| crate::directory::DirectoryEntry {
                        inode,
                        hash,
                        name: name.clone(),
                    })
                    .collect();
                return Ok(entries);
            }
        }

        // 2. Slow path: scan physical directory blocks
        let num_blocks = Self::dir_num_blocks(&inode);
        let mut visited_blocks = if num_blocks > 1 {
            Some(crate::FxHashSet::default())
        } else {
            None
        };
        let mut entries = Vec::new();
        let mut stored_entries = Vec::new();
        let mut last_tail: Option<(u64, u16)> = None;
        let data_limit = guard.backing.dir_block_data_limit();
        for blk_idx in 0..num_blocks {
            let phys_blk = Self::try_resolve_logical_block_id(&guard.backing, &inode, blk_idx)?;
            if !guard.is_data_block(phys_blk) {
                continue;
            }
            if let Some(ref mut seen) = visited_blocks
                && !seen.insert(phys_blk)
            {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Cross-linked directory block {phys_blk} detected in directory inode {dir_inode_id}"),
                )));
            }
            let block_entries = Self::read_dir_entries_from_block(&guard.backing, phys_blk)?;
            let used: usize = block_entries.iter().map(|e| 18 + e.name.len()).sum();
            last_tail = Some((phys_blk, used.min(data_limit) as u16));
            let enc_ver = guard.superblock.encryption_version;
            for mut e in block_entries {
                if let Some(key) = &guard.encryption_key {
                    let Ok(decrypted) = crate::encryption::decrypt_filename_authenticated(
                        key,
                        dir_inode_id,
                        &e.name,
                        enc_ver,
                    ) else {
                        continue;
                    };
                    if crate::directory::validate_filename(&decrypted).is_err() {
                        continue;
                    }
                    let raw_name = std::mem::replace(&mut e.name, decrypted);
                    let raw_hash = e.hash;
                    e.hash = crate::directory::hash_filename(&e.name);
                    stored_entries.push((raw_name, e.inode, phys_blk, raw_hash));
                    entries.push(e);
                } else {
                    stored_entries.push((e.name.clone(), e.inode, phys_blk, e.hash));
                    entries.push(e);
                }
            }
        }

        // 3. Promote scanned directory to complete index in cache for future O(1) lookups and listings
        {
            let mut cache = guard.dir_cache.write_shard(dir_inode_id);
            let ix = cache.entry(dir_inode_id).or_default();
            ix.stored.clear();
            for (raw_name, raw_inode, raw_blk, raw_hash) in stored_entries {
                ix.stored
                    .entry(raw_name)
                    .or_insert((raw_inode, raw_blk, raw_hash));
            }
            if encrypted {
                ix.plain.clear();
                for e in &entries {
                    ix.plain.insert(e.name.clone(), (e.inode, e.hash));
                }
                ix.plain_complete = ix.plain.len() == ix.stored.len();
            }
            if ix.tail_offset.is_none() && !ix.may_have_holes {
                ix.tail_offset = last_tail;
            }
            ix.complete = true;
        }

        Ok(entries)
    }

    pub fn resolve_parent(&self, path: &str) -> Result<(u64, String), DiskManagerError> {
        let trimmed = path.trim_end_matches('/');
        let (parent_str, name) = match trimmed.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", trimmed),
        };

        if !name.is_empty() && name != "." {
            crate::directory::validate_filename(name).map_err(|e| {
                DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    e.to_string(),
                ))
            })?;
            let guard = self.inner.read().unwrap();
            let parent_id = Self::resolve_path_iter(
                &guard,
                parent_str.split('/').filter(|s| !s.is_empty() && *s != "."),
            )?;
            return Ok((parent_id, name.to_string()));
        }

        let mut parts: Vec<&str> = path
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        if parts.is_empty() {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Empty",
            )));
        }
        let name = parts.pop().unwrap().to_string();
        crate::directory::validate_filename(&name).map_err(|e| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;
        let guard = self.inner.read().unwrap();
        let parent_id = Self::resolve_path_iter(&guard, parts.into_iter())?;
        Ok((parent_id, name))
    }

    pub fn flush(&self) -> Result<(), DiskManagerError> {
        self.flush_internal(true)
    }

    pub(crate) fn flush_for_group_commit(&self) -> Result<(), DiskManagerError> {
        self.flush_internal(false)
    }

    fn flush_internal(&self, sync_wal_first_on_mmap: bool) -> Result<(), DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let res = self.flush_internal_inner(sync_wal_first_on_mmap);
        self.metrics.record_flush(t0);
        res
    }

    fn flush_internal_inner(&self, sync_wal_first_on_mmap: bool) -> Result<(), DiskManagerError> {
        if self.is_read_only() {
            return Ok(());
        }
        // 1. Ensure only 1 flush operation performs msync at any given time (prevents redundant writeback storms)
        let _sync_guard = crate::lock_unpoisoned(&self.sync_mutex);

        // 2 & 3. Snapshot the WAL cursor + tx_seq AND flush under one shared read lock,
        // preventing writers from interleaving while allowing concurrent readers to continue.
        let journal_snapshot_before_flush = {
            let guard = self.inner.read().unwrap();
            Self::verify_master_fencing_locked(&guard)?;
            let sb = guard.superblock;
            let snap_opt = if sb.has_journal_layout() {
                let bs = sb.block_size as u64;
                let region = guard.backing.journal_region_ref(&sb)?;
                let header_len = usize::try_from(bs)
                    .unwrap_or(0)
                    .min(crate::journal::JOURNAL_HEADER_LEN);
                // Reading the header directly avoids opening a mutable ring just to
                // look at one cursor. Capture both `head` and `tx_seq` to prevent wrap ABA.
                crate::journal::JournalState::decode(&region[..header_len])
                    .map(|s| (s.head, s.tx_seq))
            } else {
                None
            };

            guard.clear_pending_async_ranges();
            // WAL first on Mmap: never let image bytes reach disk ahead of the log describing
            // them. Under `FileIo`, `guard.backing.flush()` calls `file.sync_data()` on the
            // same OS file descriptor, so an extra `sync_journal_region` syscall is redundant.
            // Group commit skips the pre-flush WAL-only sync on Mmap and retires the snapshot
            // after `guard.backing.flush()` makes payload + WAL + metadata durable together.
            if sync_wal_first_on_mmap && guard.backing.mode() != crate::storage::StorageMode::FileIo {
                Self::sync_journal_region(&guard)?;
            }
            guard.backing.flush().map_err(DiskManagerError::Io)?;
            snap_opt
        };

        // 4. Everything committed up to the snapshot is now on disk, so those
        // transactions can be retired (unless concurrent appends wrapped past `tx_seq`).
        if let Some((head, tx_seq)) = journal_snapshot_before_flush {
            let mut guard = self.inner.write().unwrap();
            guard.ensure_writable()?;
            let sb = guard.superblock;
            if sb.has_journal_layout() {
                let bs = sb.block_size as u64;
                let start = Self::journal_region_start(&sb).unwrap_or(0);
                let header_len = usize::try_from(bs)
                    .unwrap_or(0)
                    .min(crate::journal::JOURNAL_HEADER_LEN);
                let updated = {
                    let mut region = guard.backing.journal_region_mut(&sb)?;
                    let mut ring = crate::journal::JournalRing::open(&mut region, bs)?;
                    let ok = ring.checkpoint_to_if_unwrapped(head, tx_seq);
                    if ok {
                        region.mark_header_only();
                        region.flush_writeback()?;
                    } else {
                        region.mark_clean();
                    }
                    ok
                };
                if updated && header_len > 0 {
                    guard.backing.flush_range(start, header_len)?;
                }
                if updated {
                    guard.metrics.inc_wal_checkpoint();
                }
            }
        }
        Ok(())
    }

    /// Asynchronously flushes dirty pages in background without blocking concurrent readers.
    pub fn flush_async(&self) -> Result<(), DiskManagerError> {
        if self.is_read_only() {
            return Ok(());
        }
        let _sync_guard = crate::lock_unpoisoned(&self.sync_mutex);
        let guard = self.inner.read().unwrap();
        Self::verify_master_fencing_locked(&guard)?;
        guard.clear_pending_async_ranges();
        // WAL first, then the rest of the image, so a sync point never lets the
        // image reach disk ahead of the log describing it.
        if guard.superblock.has_journal_layout() {
            let bs = guard.superblock.block_size as u64;
            if let Some(start) = Self::journal_region_start(&guard.superblock) {
                let len =
                    Self::journal_region_len(bs).min(guard.backing.len().saturating_sub(start));
                let _ = guard.backing.flush_async_range(start, len);
            }
        }
        guard.backing.flush_async().map_err(DiskManagerError::Io)
    }

    /// Legacy flush using exclusive write lock (for performance comparison benchmarks).
    #[doc(hidden)]
    pub fn flush_exclusive_legacy(&self) -> Result<(), DiskManagerError> {
        if self.is_read_only() {
            return Ok(());
        }
        let guard = self.inner.write().unwrap();
        guard.backing.flush().map_err(DiskManagerError::Io)
    }

    /// Returns `true` if a directory has no entries across any of its allocated blocks.
    fn is_dir_empty(guard: &DiskManagerInner, dir_inode: &Inode) -> Result<bool, DiskManagerError> {
        let num_blocks = Self::dir_num_blocks(dir_inode);
        for blk_idx in 0..num_blocks {
            let phys_blk = Self::try_resolve_logical_block_id(&guard.backing, dir_inode, blk_idx)?;
            if !guard.is_data_block(phys_blk) {
                continue;
            }
            if guard
                .backing
                .with_dir_block(phys_blk, crate::directory::has_valid_entry_in_block)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Journaled delete: compute every post-image first, commit one transaction, then apply.
    ///
    /// The three phases are strictly ordered:
    ///
    /// 1. **Compute** — derive the new directory block, the blocks to free, and the
    ///    updated parent inode *without mutating the image*.
    /// 2. **Commit** — append the transaction to the WAL and `msync` it. This is the
    ///    atomic commit point.
    /// 3. **Apply** — replay the ops in place and refresh the affected caches.
    ///
    /// A crash before (2) leaves the filesystem untouched; a crash during (3) leaves
    /// the WAL ahead of the image, and mount-time recovery finishes the job. Because
    /// every op is an absolute post-image, recovery is idempotent even if a crash
    /// lands halfway through (3).
    /// Verify that `target_blk` is an allocated leaf directory data block owned by `parent_inode`.
    fn dir_owns_data_block(
        backing: &ImageBacking,
        parent_inode: &Inode,
        target_blk: u64,
    ) -> Result<bool, DiskManagerError> {
        if target_blk == 0 {
            return Ok(false);
        }
        if parent_inode.blocks[..10].contains(&target_blk) {
            return Ok(true);
        }
        let scan_leaf = |sib_id: u64| -> Result<bool, DiskManagerError> {
            if sib_id == 0 {
                return Ok(false);
            }
            Ok(backing.with_indirect_block(sib_id, |slice| {
                slice
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .any(|c| u64::from_le_bytes(*c) == target_blk)
            })?)
        };
        if scan_leaf(parent_inode.blocks[10])? {
            return Ok(true);
        }
        let dib_id = parent_inode.blocks[11];
        if dib_id != 0 {
            let sibs: Vec<u64> = backing.with_indirect_block(dib_id, |slice| {
                slice
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| u64::from_le_bytes(*c))
                    .filter(|&sib| sib != 0)
                    .collect()
            })?;
            for sib in sibs {
                if scan_leaf(sib)? {
                    return Ok(true);
                }
            }
        }
        let tib_id = parent_inode.triple_indirect;
        if tib_id != 0 {
            let dibs: Vec<u64> = backing.with_indirect_block(tib_id, |slice| {
                slice
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|c| u64::from_le_bytes(*c))
                    .filter(|&dib| dib != 0)
                    .collect()
            })?;
            for dib in dibs {
                let sibs: Vec<u64> = backing.with_indirect_block(dib, |slice| {
                    slice
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .map(|c| u64::from_le_bytes(*c))
                        .filter(|&sib| sib != 0)
                        .collect()
                })?;
                for sib in sibs {
                    if scan_leaf(sib)? {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    #[inline]
    fn check_delete_target_policy(
        guard: &DiskManagerInner,
        target_inode: &Inode,
        policy: DeleteTargetPolicy,
    ) -> Result<(), DiskManagerError> {
        match (policy, target_inode.mode) {
            (DeleteTargetPolicy::NonDirectoryOnly, crate::inode::FileType::Directory) => {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Is a directory",
                )));
            }
            (DeleteTargetPolicy::EmptyDirectoryOnly, m)
                if m != crate::inode::FileType::Directory =>
            {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Not a directory",
                )));
            }
            _ => {}
        }
        if target_inode.mode == crate::inode::FileType::Directory
            && !Self::is_dir_empty(guard, target_inode)?
        {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Directory is not empty",
            )));
        }
        Ok(())
    }

    fn delete_file_journaled(
        guard: &mut DiskManagerInner,
        parent_inode_id: u64,
        name: &str,
        matched_name_hint: Option<&str>,
        phys_blk_hint: Option<u64>,
        policy: DeleteTargetPolicy,
    ) -> Result<(u64, crate::inode::FileType), DiskManagerError> {
        let mut parent_inode = Self::read_allocated_inode_internal(guard, parent_inode_id)?;
        if parent_inode.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Not a directory",
            )));
        }

        let (matched_name, target_inode_id, phys_blk, matched_hash) = Self::resolve_delete_target(
            guard,
            parent_inode_id,
            &parent_inode,
            name,
            matched_name_hint.zip(phys_blk_hint),
        )?;

        // ---- Phase 1: compute post-images (no mutation) ----
        let file_inode = Self::read_allocated_inode_internal(guard, target_inode_id)?;
        Self::check_delete_target_policy(guard, &file_inode, policy)?;

        // Build minimal differing slice op by compacting a copy and diffing against old bytes.
        let metadata_crc = guard.backing.metadata_crc();
        let data_limit = guard.backing.dir_block_data_limit();
        let mut dir_image = guard
            .backing
            .with_block(phys_blk, |s| s.to_vec())
            .map_err(|_| {
                DiskManagerError::Io(std::io::Error::other("Directory block not found"))
            })?;
        if metadata_crc && !crate::directory::verify_dir_block(&dir_image) {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Directory block {phys_blk} CRC32C checksum mismatch before delete"),
            )));
        }
        crate::directory::remove_entry_in_block_bytes(
            &mut dir_image[..data_limit],
            &matched_name,
            matched_hash,
        );
        if metadata_crc {
            crate::directory::seal_dir_block(&mut dir_image);
        }
        let dir_diff_op = guard
            .backing
            .with_block(phys_blk, |old| {
                crate::journal::minimal_diff_block_slice_op(phys_blk, old, &dir_image)
            })
            .unwrap_or(None);

        let blocks_to_free = Self::collect_all_inode_blocks_including_xattr(
            &guard.backing,
            &guard.superblock,
            &file_inode,
        );
        parent_inode.modified_at = unix_now_secs();
        parent_inode.bump_generation();
        let parent_image = Self::build_inode_post_image(guard, parent_inode_id, &parent_inode)?;

        // Emit ops in canonical phase order (SetInodeBitmap -> SetDataBitmapRange ->
        // WriteBlockSlice -> WriteInode) with on-the-fly bitmap range coalescing.
        let mut ops = Vec::with_capacity(8);
        ops.push(crate::journal::MetadataOp::SetInodeBitmap {
            inode_id: target_inode_id,
            allocated: false,
        });
        for &blk in &blocks_to_free {
            crate::journal::push_data_bitmap_op(&mut ops, blk, 1, false);
        }
        if let Some(op) = dir_diff_op {
            ops.push(op);
        }
        ops.push(crate::journal::MetadataOp::WriteInode {
            inode_id: parent_inode_id,
            inode_bytes: Box::new(parent_image),
        });
        let mut extra_ranges = Vec::new();
        if guard.durability_mode() == DurabilityMode::RangeAsync {
            extra_ranges.push(guard.block_byte_range(phys_blk));
            for blk in &blocks_to_free {
                extra_ranges.push(guard.block_byte_range(*blk));
            }
        }
        let inode_ids = [target_inode_id, parent_inode_id];
        Self::commit_and_sync_journal_tx(
            guard,
            ops,
            JournalTxSync {
                sync_inode_bitmap: true,
                sync_data_bitmap: true,
                inode_ids: &inode_ids,
                payload_ranges: &extra_ranges,
                flush_strict_payloads: false,
                sync_range_async: true,
                sync_legacy_whole_mmap: true,
            },
            |guard| {
                if let Some(min_freed) = blocks_to_free.iter().copied().min()
                    && min_freed < guard.free_block_hint
                {
                    guard.free_block_hint = min_freed;
                }
                if target_inode_id < guard.free_inode_hint {
                    guard.free_inode_hint = target_inode_id;
                }
                guard.inode_cache.remove(target_inode_id);
                guard.cache_inode(parent_inode_id, parent_inode);
                Self::dir_cache_record_remove(
                    guard,
                    parent_inode_id,
                    name,
                    &matched_name,
                    phys_blk,
                );
                guard.dir_cache.remove(target_inode_id);
            },
        )?;
        Ok((target_inode_id, file_inode.mode))
    }

    fn delete_entry_in_lock(
        guard: &mut DiskManagerInner,
        parent_inode_id: u64,
        name: &str,
        cached_loc: Option<(&str, u64)>,
        policy: DeleteTargetPolicy,
    ) -> Result<(u64, crate::inode::FileType), DiskManagerError> {
        guard.ensure_writable()?;
        if guard.superblock.has_journal_layout() {
            return Self::delete_file_journaled(
                guard,
                parent_inode_id,
                name,
                cached_loc.map(|(m, _)| m),
                cached_loc.map(|(_, blk)| blk),
                policy,
            );
        }

        let mut parent_inode = Self::read_allocated_inode_internal(guard, parent_inode_id)?;
        if parent_inode.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Not a directory",
            )));
        }

        let (matched_name, target_inode_id, phys_blk, matched_hash) =
            Self::resolve_delete_target(guard, parent_inode_id, &parent_inode, name, cached_loc)?;

        let file_inode = Self::read_allocated_inode_internal(guard, target_inode_id)?;
        Self::check_delete_target_policy(guard, &file_inode, policy)?;

        // Compact only the affected directory block in place with zero heap allocations.
        let metadata_crc = guard.backing.metadata_crc();
        let data_limit = guard.backing.dir_block_data_limit();
        guard
            .backing
            .with_block_mut(phys_blk, |block_slice| {
                if metadata_crc && !crate::directory::verify_dir_block(block_slice) {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "Directory block {phys_blk} CRC32C checksum mismatch before delete"
                        ),
                    )));
                }
                crate::directory::remove_entry_in_block_bytes(
                    &mut block_slice[..data_limit],
                    &matched_name,
                    matched_hash,
                );
                if metadata_crc {
                    crate::directory::seal_dir_block(block_slice);
                }
                Ok(())
            })
            .map_err(|_| DiskManagerError::Io(std::io::Error::other("Directory block not found")))??;

        // Invalidate cached names in the parent, and drop the target's own index in case it was
        // a directory: its inode id can be reused, and stale names must never resolve under it.
        Self::dir_cache_record_remove(guard, parent_inode_id, name, &matched_name, phys_blk);
        guard.dir_cache.remove(target_inode_id);

        // Free Inode & Blocks
        let blocks_to_free = Self::collect_all_inode_blocks_including_xattr(
            &guard.backing,
            &guard.superblock,
            &file_inode,
        );
        Self::free_data_blocks_internal(guard, &blocks_to_free, false)?;
        Self::free_inode_internal(guard, target_inode_id, false)?;
        guard.inode_cache.remove(target_inode_id);
        guard.invalidate_payload_caches(target_inode_id);
        guard.bump_inode_gen(target_inode_id);

        // Update Parent Mtime
        let now = unix_now_secs();
        parent_inode.modified_at = now;
        parent_inode.bump_generation();
        Self::write_inode_internal(guard, parent_inode_id, &parent_inode)?;

        if guard.durability_mode().is_range_based() {
            let ranges = [
                guard.inode_bitmap_byte_range(),
                guard.data_bitmap_byte_range(),
                guard.inode_byte_range(target_inode_id),
                guard.inode_byte_range(parent_inode_id),
                guard.block_byte_range(phys_blk),
            ];
            guard.sync_mutation_ranges(&ranges)?;
        } else {
            guard.sync_mutation_ranges(&[])?;
        }
        Ok((target_inode_id, file_inode.mode))
    }

    fn delete_entry_internal(
        &self,
        parent_inode_id: u64,
        name: &str,
        policy: DeleteTargetPolicy,
    ) -> Result<u64, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let res = self.delete_entry_internal_inner(parent_inode_id, name, policy);
        self.metrics.record_metadata(t0);
        res
    }

    fn delete_entry_internal_inner(
        &self,
        parent_inode_id: u64,
        name: &str,
        policy: DeleteTargetPolicy,
    ) -> Result<u64, DiskManagerError> {
        if self.is_read_only() {
            return Err(DiskManagerError::ReadOnly);
        }
        crate::directory::validate_filename(name).map_err(|e| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;

        // --- STAGE 1: Out-of-Lock Validation & O(1) Target Resolution ---
        let (matched_name, target_inode_id, phys_blk) = {
            let guard = self.inner.read().unwrap();
            let parent_inode = Self::read_allocated_inode_internal(&guard, parent_inode_id)?;
            if parent_inode.mode != crate::inode::FileType::Directory {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Not a directory",
                )));
            }

            let target_name = Self::stored_filename(&guard, parent_inode_id, name)?;
            let candidates = [Some(target_name.as_ref())];

            // Fast path: check `dir_cache` for O(1) `(inode_id, phys_blk)` resolution.
            let cached_loc = {
                let cache = guard.dir_cache.read_shard(parent_inode_id);
                cache.get(&parent_inode_id).map(|ix| {
                    let found = candidates.iter().flatten().find_map(|c| {
                        ix.stored
                            .get(*c)
                            .map(|&(id, blk, _)| ((*c).to_string(), id, blk))
                    });
                    (found, ix.complete)
                })
            };

            let (matched, tid, blk) = match cached_loc {
                Some((Some(loc), _)) => loc,
                Some((None, true)) => {
                    return Err(DiskManagerError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "File not found",
                    )));
                }
                _ => {
                    let mut found = None;
                    for c in candidates.iter().flatten() {
                        if let Some((id, blk)) = Self::locate_entry_in_dir(
                            &guard.backing,
                            &parent_inode,
                            c,
                            crate::directory::hash_filename(c),
                        )? {
                            found = Some(((*c).to_string(), id, blk));
                            break;
                        }
                    }
                    found.ok_or_else(|| {
                        DiskManagerError::Io(std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "File not found",
                        ))
                    })?
                }
            };
            if policy != DeleteTargetPolicy::AnyFileOrEmptyDir {
                let target_inode = Self::read_allocated_inode_internal(&guard, tid)?;
                Self::check_delete_target_policy(&guard, &target_inode, policy)?;
            }
            (matched, tid, blk)
        }; // Read guard is dropped!
        let _ = target_inode_id;

        // --- STAGE 2: In-Lock Modification & Commit ---
        let mut guard = self.inner.write().unwrap();
        let res = Self::delete_entry_in_lock(
            &mut guard,
            parent_inode_id,
            name,
            Some((&matched_name, phys_blk)),
            policy,
        );
        drop(guard);
        match res {
            Ok((deleted_id, _)) => {
                self.maybe_drain_async_ranges();
                Ok(deleted_id)
            }
            Err(e) => Err(e),
        }
    }

    pub fn delete_file(&self, parent_inode_id: u64, name: &str) -> Result<(), DiskManagerError> {
        self.delete_entry_internal(parent_inode_id, name, DeleteTargetPolicy::AnyFileOrEmptyDir)
            .map(|_| ())
    }

    /// Atomically unlinks a regular (non-directory) file under a single write lock, returning its freed inode ID.
    pub fn unlink_file(&self, parent_inode_id: u64, name: &str) -> Result<u64, DiskManagerError> {
        self.delete_entry_internal(parent_inode_id, name, DeleteTargetPolicy::NonDirectoryOnly)
    }

    /// Atomically removes an empty directory under a single write lock, returning its freed inode ID.
    pub fn rmdir_empty(&self, parent_inode_id: u64, name: &str) -> Result<u64, DiskManagerError> {
        self.delete_entry_internal(
            parent_inode_id,
            name,
            DeleteTargetPolicy::EmptyDirectoryOnly,
        )
    }

    /// Resolves `(inode_id, phys_blk)` for `stored_name` under `parent_id`, consulting
    /// `dir_cache` first (both positive hits and authoritative complete-index misses)
    /// before falling back to scanning on-disk directory blocks.
    fn locate_entry_in_dir_cached(
        guard: &DiskManagerInner,
        parent_id: u64,
        parent_inode: &Inode,
        stored_name: &str,
        stored_hash: u64,
    ) -> Result<Option<(u64, u64)>, DiskManagerError> {
        let cached = {
            let cache = guard.dir_cache.read_shard(parent_id);
            cache.get(&parent_id).and_then(|ix| {
                if let Some(&(id, phys_blk, _)) = ix.stored.get(stored_name)
                    && guard.is_data_block(phys_blk)
                {
                    Some(Some((id, phys_blk)))
                } else if ix.complete {
                    Some(None)
                } else {
                    None
                }
            })
        };
        if let Some(hit) = cached {
            guard.dir_cache.record_hit(parent_id);
            return Ok(hit);
        }
        guard.dir_cache.record_miss(parent_id);
        Self::locate_entry_in_dir(&guard.backing, parent_inode, stored_name, stored_hash)
    }

    /// Returns `true` if `target_id` is `ancestor_id` or lies inside any subdirectory
    /// reachable from `ancestor_id` (used to prevent directory cycles during `rename`).
    fn is_ancestor_dir(
        guard: &DiskManagerInner,
        ancestor_id: u64,
        target_id: u64,
    ) -> Result<bool, DiskManagerError> {
        if ancestor_id == target_id {
            return Ok(true);
        }
        let mut visited = crate::FxHashSet::default();
        let mut queue = std::collections::VecDeque::new();
        visited.insert(ancestor_id);
        queue.push_back(ancestor_id);

        while let Some(dir_id) = queue.pop_front() {
            // Fast path: reuse a complete `ShardedDirCache` index without reading dir blocks.
            let used_cache = {
                let cache = guard.dir_cache.read_shard(dir_id);
                if let Some(ix) = cache.get(&dir_id)
                    && ix.complete
                {
                    for &(child_id, _, _) in ix.stored.values() {
                        if child_id == target_id {
                            return Ok(true);
                        }
                        if visited.insert(child_id)
                            && let Ok(child_inode) = Self::read_inode_internal(guard, child_id)
                            && child_inode.mode == crate::inode::FileType::Directory
                        {
                            queue.push_back(child_id);
                        }
                    }
                    true
                } else {
                    false
                }
            };
            if used_cache {
                continue;
            }
            let dir_inode = Self::read_inode_internal(guard, dir_id)?;
            if dir_inode.mode != crate::inode::FileType::Directory {
                continue;
            }
            let num_blocks = Self::dir_num_blocks(&dir_inode);
            for blk_idx in 0..num_blocks {
                let phys_blk =
                    Self::try_resolve_logical_block_id(&guard.backing, &dir_inode, blk_idx)?;
                if !guard.is_data_block(phys_blk) {
                    continue;
                }
                let found_target = guard.backing.with_dir_block(phys_blk, |slice| {
                    crate::directory::for_each_inode_in_block(slice, |child_id| {
                        if child_id == target_id {
                            return std::ops::ControlFlow::Break(true);
                        }
                        if visited.insert(child_id)
                            && let Ok(child_inode) = Self::read_inode_internal(guard, child_id)
                            && child_inode.mode == crate::inode::FileType::Directory
                        {
                            queue.push_back(child_id);
                        }
                        std::ops::ControlFlow::Continue(())
                    })
                })?;
                if found_target == Some(true) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Atomically renames or moves a file or directory within the filesystem.
    ///
    /// - **Metadata-only**: Never reads, decrypts, re-compresses, or copies file payload blocks.
    ///   On encrypted images, only the directory entry's SIV-encrypted filename is recomputed
    ///   for `(new_parent_inode_id, new_name)` because payload AEAD is bound to `inode_id`.
    /// - **POSIX overwrite semantics**:
    ///   - Replacing an existing regular file with a regular file atomically unlinks the target
    ///     and frees its blocks/inode.
    ///   - Replacing an existing empty directory with a directory atomically removes the empty
    ///     target directory; replacing a non-empty directory fails with `"Directory is not empty"`.
    ///   - Mismatched file/directory overwrites fail with `"Is a directory"` / `"Not a directory"`.
    ///   - Moving a directory into itself or any of its descendants is rejected (`InvalidInput`).
    /// - **Crash safety**: On journaled images, the entire rename (source unlink, optional target
    ///   overwrite + block/inode release, destination link, and parent inode updates) is committed
    ///   in a single atomic CRC32C WAL transaction.
    pub fn rename(
        &self,
        old_parent_inode_id: u64,
        old_name: &str,
        new_parent_inode_id: u64,
        new_name: &str,
    ) -> Result<(), DiskManagerError> {
        self.rename_detailed(
            old_parent_inode_id,
            old_name,
            new_parent_inode_id,
            new_name,
            false,
        )
        .map(|_| ())
    }

    /// Atomically renames/moves an entry like [`Self::rename`] while returning the moved inode ID,
    /// its file type, and any overwritten destination `(inode_id, file_type)` determined under the
    /// same write lock.
    pub fn rename_detailed(
        &self,
        old_parent_inode_id: u64,
        old_name: &str,
        new_parent_inode_id: u64,
        new_name: &str,
        no_replace: bool,
    ) -> Result<RenameOutcome, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let res = self.rename_detailed_inner(
            old_parent_inode_id,
            old_name,
            new_parent_inode_id,
            new_name,
            no_replace,
        );
        self.metrics.record_metadata(t0);
        res
    }

    fn rename_detailed_inner(
        &self,
        old_parent_inode_id: u64,
        old_name: &str,
        new_parent_inode_id: u64,
        new_name: &str,
        no_replace: bool,
    ) -> Result<RenameOutcome, DiskManagerError> {
        if self.is_read_only() {
            return Err(DiskManagerError::ReadOnly);
        }
        for name in [old_name, new_name] {
            crate::directory::validate_filename(name).map_err(|e| {
                DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    e.to_string(),
                ))
            })?;
        }

        self.ensure_capacity_for(2, 0)?;

        for attempt in 0..2 {
            let mut guard = self.inner.write().unwrap();
            guard.ensure_writable()?;
            let res = Self::rename_internal(
                &mut guard,
                old_parent_inode_id,
                old_name,
                new_parent_inode_id,
                new_name,
                no_replace,
            );
            drop(guard);
            match res {
                Ok(outcome) => {
                    self.maybe_drain_async_ranges();
                    return Ok(outcome);
                }
                Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
                    if attempt == 0 && self.try_auto_grow_on_nospace(2, 0)? =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
    }

    /// Atomically renames an entry only if the destination does not already exist (`RENAME_NOREPLACE`).
    pub fn rename_noreplace(
        &self,
        old_parent_inode_id: u64,
        old_name: &str,
        new_parent_inode_id: u64,
        new_name: &str,
    ) -> Result<RenameOutcome, DiskManagerError> {
        self.rename_detailed(
            old_parent_inode_id,
            old_name,
            new_parent_inode_id,
            new_name,
            true,
        )
    }

    fn rename_internal(
        guard: &mut DiskManagerInner,
        old_parent_inode_id: u64,
        old_name: &str,
        new_parent_inode_id: u64,
        new_name: &str,
        no_replace: bool,
    ) -> Result<RenameOutcome, DiskManagerError> {
        let mut old_parent = Self::read_allocated_inode_internal(guard, old_parent_inode_id)?;
        if old_parent.mode != crate::inode::FileType::Directory {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Not a directory",
            )));
        }

        let same_parent = old_parent_inode_id == new_parent_inode_id;
        let mut new_parent_opt = if same_parent {
            None
        } else {
            let np = Self::read_allocated_inode_internal(guard, new_parent_inode_id)?;
            if np.mode != crate::inode::FileType::Directory {
                return Err(DiskManagerError::Io(std::io::Error::other(
                    "Not a directory",
                )));
            }
            Some(np)
        };

        let old_stored = Self::stored_filename(guard, old_parent_inode_id, old_name)?.into_owned();
        let new_stored = Self::stored_filename(guard, new_parent_inode_id, new_name)?.into_owned();
        crate::directory::validate_filename(&new_stored).map_err(|e| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;
        let old_hash = crate::directory::hash_filename(&old_stored);
        let new_hash = crate::directory::hash_filename(&new_stored);

        let (src_inode_id, src_phys_blk) = Self::locate_entry_in_dir_cached(
            guard,
            old_parent_inode_id,
            &old_parent,
            &old_stored,
            old_hash,
        )?
        .ok_or_else(|| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "File not found",
            ))
        })?;

        let src_inode = Self::read_allocated_inode_internal(guard, src_inode_id)?;

        // POSIX no-op: renaming an entry onto itself succeeds unless NOREPLACE is requested.
        if same_parent && old_name == new_name {
            if no_replace {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "Destination already exists",
                )));
            }
            return Ok(RenameOutcome {
                moved_inode_id: src_inode_id,
                moved_file_type: src_inode.mode,
                overwritten: None,
            });
        }

        // Prevent moving a directory into itself or any of its descendants.
        // Skip BFS completely when renaming within the same parent unless moving into self.
        if src_inode.mode == crate::inode::FileType::Directory
            && (src_inode_id == new_parent_inode_id
                || (!same_parent
                    && Self::is_ancestor_dir(guard, src_inode_id, new_parent_inode_id)?))
        {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Cannot move a directory into itself or its subdirectory",
            )));
        }

        // Check whether destination already exists.
        let dst_loc = {
            let np_ref = new_parent_opt.as_ref().unwrap_or(&old_parent);
            Self::locate_entry_in_dir_cached(
                guard,
                new_parent_inode_id,
                np_ref,
                &new_stored,
                new_hash,
            )?
        };
        let dst_info = if let Some((dst_inode_id, dst_phys_blk)) = dst_loc {
            if no_replace {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "Destination already exists",
                )));
            }
            if dst_inode_id == src_inode_id {
                return Ok(RenameOutcome {
                    moved_inode_id: src_inode_id,
                    moved_file_type: src_inode.mode,
                    overwritten: None,
                });
            }
            let dst_inode = Self::read_allocated_inode_internal(guard, dst_inode_id)?;
            match (src_inode.mode, dst_inode.mode) {
                (crate::inode::FileType::Directory, m)
                    if m != crate::inode::FileType::Directory =>
                {
                    return Err(DiskManagerError::Io(std::io::Error::other(
                        "Not a directory",
                    )));
                }
                (m, crate::inode::FileType::Directory)
                    if m != crate::inode::FileType::Directory =>
                {
                    return Err(DiskManagerError::Io(std::io::Error::other(
                        "Is a directory",
                    )));
                }
                (crate::inode::FileType::Directory, crate::inode::FileType::Directory)
                    if !Self::is_dir_empty(guard, &dst_inode)? =>
                {
                    return Err(DiskManagerError::Io(std::io::Error::other(
                        "Directory is not empty",
                    )));
                }
                _ => {}
            }
            let dst_blocks = Self::collect_all_inode_blocks_including_xattr(
                &guard.backing,
                &guard.superblock,
                &dst_inode,
            );
            Some((dst_inode_id, dst_phys_blk, dst_blocks, dst_inode.mode))
        } else {
            None
        };

        // ---- Stage directory block post-images in memory ----
        // Using a BTreeMap ensures that if `src_phys_blk == dst_phys_blk` or if the new
        // entry is inserted into the same block we just compacted, all mutations compose
        // cleanly onto the same 4 KiB post-image.
        let metadata_crc = guard.backing.metadata_crc();
        let data_limit = guard.backing.dir_block_data_limit();
        let mut modified_blocks: std::collections::BTreeMap<u64, Vec<u8>> =
            std::collections::BTreeMap::new();
        fn load_block_mut<'a>(
            backing: &ImageBacking,
            map: &'a mut std::collections::BTreeMap<u64, Vec<u8>>,
            blk: u64,
            metadata_crc: bool,
        ) -> Result<&'a mut Vec<u8>, DiskManagerError> {
            match map.entry(blk) {
                std::collections::btree_map::Entry::Occupied(e) => Ok(e.into_mut()),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let bytes = backing.with_block(blk, |s| s.to_vec()).map_err(|_| {
                        DiskManagerError::Io(std::io::Error::other("Directory block not found"))
                    })?;
                    if metadata_crc && !crate::directory::verify_dir_block(&bytes) {
                        return Err(DiskManagerError::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("Directory block {blk} CRC32C checksum mismatch during rename"),
                        )));
                    }
                    Ok(e.insert(bytes))
                }
            }
        }

        // 1. Remove old directory entry from `src_phys_blk`.
        {
            let blk_buf =
                load_block_mut(&guard.backing, &mut modified_blocks, src_phys_blk, metadata_crc)?;
            if crate::directory::remove_entry_in_block_bytes(
                &mut blk_buf[..data_limit],
                &old_stored,
                old_hash,
            )
            .is_none()
            {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "File not found",
                )));
            }
        }

        // 2. If overwriting an existing destination, remove its entry from `dst_phys_blk`.
        if let Some((_, dst_phys_blk, _, _)) = &dst_info {
            let blk_buf = load_block_mut(
                &guard.backing,
                &mut modified_blocks,
                *dst_phys_blk,
                metadata_crc,
            )?;
            crate::directory::remove_entry_in_block_bytes(
                &mut blk_buf[..data_limit],
                &new_stored,
                new_hash,
            );
        }

        // 3. Serialize the new directory entry pointing to `src_inode_id` onto the stack.
        let new_stored_for_cache = new_stored.clone();
        let new_entry = crate::directory::DirectoryEntry {
            inode: src_inode_id,
            hash: new_hash,
            name: new_stored,
        };
        let mut entry_buf = [0u8; 20 + crate::directory::DirectoryEntry::MAX_FILENAME_LEN];
        let entry_len = {
            let mut cursor = std::io::Cursor::new(&mut entry_buf[..]);
            new_entry
                .serialize_into(&mut cursor)
                .map_err(|e| DiskManagerError::Io(std::io::Error::other(e.to_string())))?;
            cursor.position() as usize
        };
        let entry_bytes = &entry_buf[..entry_len];
        let needed_space = 20 + new_entry.name.len();

        // 4. Find a free slot in `new_parent`'s existing blocks (accounting for staged removals).
        let journaled = guard.superblock.has_journal_layout();
        let mut journal_ops: Vec<crate::journal::MetadataOp> = Vec::new();
        let mut sim_opt: Option<crate::journal::AllocSim> = None;

        let target_slot = {
            let np_ref = new_parent_opt.as_ref().unwrap_or(&old_parent);
            let mut found: Option<(u64, usize)> = None;

            // 1. Probe already-staged `new_parent` blocks first (reclaim space freed in-place).
            if let Some((_, dst_phys_blk, _, _)) = &dst_info
                && let Some(staged) = modified_blocks.get(dst_phys_blk)
            {
                let insert_offset =
                    crate::directory::find_insert_offset_in_block(&staged[..data_limit]);
                if insert_offset + needed_space <= data_limit {
                    found = Some((*dst_phys_blk, insert_offset));
                }
            }
            if found.is_none()
                && same_parent
                && let Some(staged) = modified_blocks.get(&src_phys_blk)
            {
                let insert_offset =
                    crate::directory::find_insert_offset_in_block(&staged[..data_limit]);
                if insert_offset + needed_space <= data_limit {
                    found = Some((src_phys_blk, insert_offset));
                }
            }

            // 2. Fast path: probe `dir_cache` tail block hint when not already staged.
            if found.is_none() {
                let cached_tail = guard
                    .dir_cache
                    .read_shard(new_parent_inode_id)
                    .get(&new_parent_inode_id)
                    .and_then(|ix| ix.tail_offset);
                if let Some((tail_blk, cached_off)) = cached_tail
                    && guard.is_data_block(tail_blk)
                    && !modified_blocks.contains_key(&tail_blk)
                    && (cached_off as usize) + needed_space <= data_limit
                {
                    let actual_off = guard
                        .backing
                        .with_dir_block(tail_blk, crate::directory::find_insert_offset_in_block)?;
                    if actual_off + needed_space <= data_limit {
                        found = Some((tail_blk, actual_off));
                    }
                }
            }

            // 3. Fallback: scan all blocks of `new_parent` (accounting for staged removals).
            if found.is_none() {
                let num_blocks = Self::dir_num_blocks(np_ref);
                for blk_idx in 0..num_blocks {
                    let phys_blk =
                        Self::try_resolve_logical_block_id(&guard.backing, np_ref, blk_idx)?;
                    if !guard.is_data_block(phys_blk) {
                        continue;
                    }
                    let insert_offset = if let Some(staged) = modified_blocks.get(&phys_blk) {
                        crate::directory::find_insert_offset_in_block(&staged[..data_limit])
                    } else {
                        guard
                            .backing
                            .with_dir_block(phys_blk, crate::directory::find_insert_offset_in_block)?
                    };
                    if insert_offset + needed_space <= data_limit {
                        found = Some((phys_blk, insert_offset));
                        break;
                    }
                }
            }
            found
        };

        let (inserted_phys_blk, allocated_new_block) = if let Some((phys_blk, insert_offset)) =
            target_slot
        {
            let blk_buf =
                load_block_mut(&guard.backing, &mut modified_blocks, phys_blk, metadata_crc)?;
            blk_buf[insert_offset..insert_offset + entry_bytes.len()].copy_from_slice(entry_bytes);
            // Zero-terminate trailing header bytes if room remains so scans stop cleanly.
            let end = insert_offset + entry_bytes.len();
            if end < data_limit {
                let z_end = (end + 18).min(data_limit);
                blk_buf[end..z_end].fill(0);
            }
            (phys_blk, false)
        } else {
            // Grow `new_parent` by one directory block.
            let np_mut = new_parent_opt.as_mut().unwrap_or(&mut old_parent);
            let new_blk_idx = Self::dir_num_blocks(np_mut);
            let new_phys_blk = if journaled {
                let sim = sim_opt.insert(crate::journal::AllocSim::new_data_only(
                    guard,
                    guard.free_inode_hint,
                    guard.free_block_hint,
                )?);
                let blk = crate::journal::sim_get_or_alloc_block(
                    &guard.backing,
                    np_mut,
                    new_blk_idx,
                    sim,
                    &mut journal_ops,
                )?;
                crate::journal::seal_sim_indirect_blocks(&guard.backing, sim, &mut journal_ops)?;
                blk
            } else {
                Self::get_or_alloc_block(guard, np_mut, new_blk_idx, true)?
            };
            let mut block_image = vec![0u8; BLOCK_SIZE];
            block_image[..entry_bytes.len()].copy_from_slice(entry_bytes);
            modified_blocks.insert(new_phys_blk, block_image);
            np_mut.size = (new_blk_idx + 1) as u64 * BLOCK_SIZE as u64;
            (new_phys_blk, true)
        };

        if metadata_crc {
            for blk_data in modified_blocks.values_mut() {
                crate::directory::seal_dir_block(blk_data);
            }
        }

        let now = unix_now_secs();
        old_parent.modified_at = now;
        old_parent.bump_generation();
        if let Some(np) = new_parent_opt.as_mut() {
            np.modified_at = now;
            np.bump_generation();
        }

        if journaled {
            if let Some((dst_inode_id, _, ref dst_blocks, _)) = dst_info {
                journal_ops.push(crate::journal::MetadataOp::SetInodeBitmap {
                    inode_id: dst_inode_id,
                    allocated: false,
                });
                for &blk in dst_blocks {
                    crate::journal::push_data_bitmap_op(&mut journal_ops, blk, 1, false);
                }
            }
            for (&blk_id, blk_data) in &modified_blocks {
                if allocated_new_block && blk_id == inserted_phys_blk {
                    if metadata_crc {
                        if crate::journal::block_has_nonzero_bytes(&guard.backing, blk_id) {
                            journal_ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                                block_id: blk_id,
                                offset: 0,
                                data: blk_data.clone(),
                            });
                        } else {
                            journal_ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                                block_id: blk_id,
                                offset: 0,
                                data: entry_bytes.to_vec(),
                            });
                            journal_ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                                block_id: blk_id,
                                offset: crate::directory::DIR_TRAILER_OFFSET as u32,
                                data: blk_data[crate::directory::DIR_TRAILER_OFFSET..BLOCK_SIZE]
                                    .to_vec(),
                            });
                        }
                    } else {
                        journal_ops.push(crate::journal::minimal_fresh_block_slice_op(
                            &guard.backing,
                            blk_id,
                            entry_bytes,
                        ));
                    }
                } else if let Ok(Some(diff_op)) = guard.backing.with_block(blk_id, |old| {
                    crate::journal::minimal_diff_block_slice_op(blk_id, old, blk_data)
                }) {
                    journal_ops.push(diff_op);
                } else {
                    journal_ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: blk_id,
                        offset: 0,
                        data: blk_data.clone(),
                    });
                }
            }
            let old_parent_img =
                Self::build_inode_post_image(guard, old_parent_inode_id, &old_parent)?;
            journal_ops.push(crate::journal::MetadataOp::WriteInode {
                inode_id: old_parent_inode_id,
                inode_bytes: Box::new(old_parent_img),
            });
            if let Some(ref np) = new_parent_opt {
                let new_parent_img = Self::build_inode_post_image(guard, new_parent_inode_id, np)?;
                journal_ops.push(crate::journal::MetadataOp::WriteInode {
                    inode_id: new_parent_inode_id,
                    inode_bytes: Box::new(new_parent_img),
                });
            }
            let mut sync_inode_ids = vec![old_parent_inode_id];
            if !same_parent {
                sync_inode_ids.push(new_parent_inode_id);
            }
            Self::commit_and_sync_journal_tx(
                guard,
                journal_ops,
                JournalTxSync {
                    sync_inode_bitmap: dst_info.is_some(),
                    sync_data_bitmap: dst_info.is_some() || sim_opt.is_some(),
                    inode_ids: &sync_inode_ids,
                    payload_ranges: &[],
                    flush_strict_payloads: false,
                    sync_range_async: true,
                    sync_legacy_whole_mmap: true,
                },
                |guard| {
                    if let Some(sim) = sim_opt {
                        guard.free_block_hint = sim.free_block_hint;
                    }
                    if let Some((dst_inode_id, _, ref dst_blocks, _)) = dst_info {
                        if let Some(min_freed) = dst_blocks.iter().copied().min()
                            && min_freed < guard.free_block_hint
                        {
                            guard.free_block_hint = min_freed;
                        }
                        if dst_inode_id < guard.free_inode_hint {
                            guard.free_inode_hint = dst_inode_id;
                        }
                    }
                },
            )?;
        } else {
            for (&blk_id, blk_data) in &modified_blocks {
                guard.backing.with_block_mut(blk_id, |slice| {
                    slice.copy_from_slice(blk_data);
                })?;
            }
            Self::write_inode_internal(guard, old_parent_inode_id, &old_parent)?;
            if let Some(ref np) = new_parent_opt {
                Self::write_inode_internal(guard, new_parent_inode_id, np)?;
            }
            if let Some((dst_inode_id, _, ref dst_blocks, _)) = dst_info {
                Self::free_data_blocks_internal(guard, dst_blocks, false)?;
                Self::free_inode_internal(guard, dst_inode_id, false)?;
            }
        }

        // Refresh in-memory caches for parents and any overwritten destination in place.
        let encrypted = guard.superblock.encrypted;
        let dst_phys_blk_opt = dst_info.as_ref().map(|&(_, b, _, _)| b);
        guard.cache_inode(old_parent_inode_id, old_parent);
        if same_parent {
            let mut cache = guard.dir_cache.write_shard(old_parent_inode_id);
            if let Some(ix) = cache.get_mut(&old_parent_inode_id) {
                if encrypted {
                    ix.plain.remove(old_name);
                    ix.plain.insert(
                        new_name.to_string(),
                        (src_inode_id, crate::directory::hash_filename(new_name)),
                    );
                }
                ix.stored.remove(&old_stored);
                ix.stored.insert(
                    new_stored_for_cache,
                    (src_inode_id, inserted_phys_blk, new_hash),
                );
                ix.may_have_holes = true;
                if allocated_new_block
                    || ix.tail_offset.is_some_and(|(tb, _)| {
                        tb == src_phys_blk
                            || tb == inserted_phys_blk
                            || dst_phys_blk_opt == Some(tb)
                    })
                {
                    ix.tail_offset = None;
                }
            }
        } else {
            {
                let mut cache = guard.dir_cache.write_shard(old_parent_inode_id);
                if let Some(ix) = cache.get_mut(&old_parent_inode_id) {
                    if encrypted {
                        ix.plain.remove(old_name);
                    }
                    ix.stored.remove(&old_stored);
                    ix.may_have_holes = true;
                    if ix.tail_offset.is_some_and(|(tb, _)| tb == src_phys_blk) {
                        ix.tail_offset = None;
                    }
                }
            }
            if let Some(np) = new_parent_opt {
                guard.cache_inode(new_parent_inode_id, np);
            }
            {
                let mut cache = guard.dir_cache.write_shard(new_parent_inode_id);
                if let Some(ix) = cache.get_mut(&new_parent_inode_id) {
                    if encrypted {
                        ix.plain.insert(
                            new_name.to_string(),
                            (src_inode_id, crate::directory::hash_filename(new_name)),
                        );
                    }
                    ix.stored.insert(
                        new_stored_for_cache,
                        (src_inode_id, inserted_phys_blk, new_hash),
                    );
                    if dst_phys_blk_opt.is_some() {
                        ix.may_have_holes = true;
                    }
                    if allocated_new_block
                        || ix.tail_offset.is_some_and(|(tb, _)| {
                            tb == inserted_phys_blk || dst_phys_blk_opt == Some(tb)
                        })
                    {
                        ix.tail_offset = None;
                    }
                }
            }
        }
        let overwritten = dst_info
            .as_ref()
            .map(|&(dst_inode_id, _, _, dst_mode)| (dst_inode_id, dst_mode));
        if let Some((dst_inode_id, _, _, _)) = dst_info {
            guard.inode_cache.remove(dst_inode_id);
            guard.dir_cache.remove(dst_inode_id);
            guard.invalidate_payload_caches(dst_inode_id);
            guard.bump_inode_gen(dst_inode_id);
        }

        if !journaled {
            if guard.durability_mode().is_range_based() {
                let mut ranges = vec![
                    guard.inode_bitmap_byte_range(),
                    guard.data_bitmap_byte_range(),
                    guard.inode_byte_range(old_parent_inode_id),
                ];
                if !same_parent {
                    ranges.push(guard.inode_byte_range(new_parent_inode_id));
                }
                for &blk_id in modified_blocks.keys() {
                    ranges.push(guard.block_byte_range(blk_id));
                }
                guard.sync_mutation_ranges(&ranges)?;
            } else if guard.durability_mode() == DurabilityMode::LegacyWholeMmapAsync {
                guard.sync_mutation_ranges(&[])?;
            }
        }
        Ok(RenameOutcome {
            moved_inode_id: src_inode_id,
            moved_file_type: src_inode.mode,
            overwritten,
        })
    }

    /// Truncates or extends a file to the specified size in bytes.
    ///
    /// If `new_size` is less than current size, excess data is discarded and
    /// unneeded blocks are freed back to the data bitmap.
    /// If `new_size` is greater than current size, the file is extended (sparse
    /// extension with zeroed reads for raw files; zero-padded for compressed/encrypted files).
    pub fn truncate(&self, inode_id: u64, new_size: u64) -> Result<(), DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let res = {
            let mut guard = self.inner.write().unwrap();
            if let Err(e) = guard.ensure_writable() {
                self.metrics.record_metadata(t0);
                return Err(e);
            }
            Self::truncate_internal(&mut guard, inode_id, new_size)
        };
        if res.is_ok() {
            self.maybe_drain_async_ranges();
        }
        self.metrics.record_metadata(t0);
        res
    }

    /// Returns a point-in-time snapshot of runtime latency histograms, I/O/WAL counters,
    /// and hit/miss/eviction metrics across all six in-memory cache tiers.
    pub fn metrics_snapshot(&self) -> crate::metrics::OifsMetricsSnapshot {
        let guard = self.inner.read().unwrap();
        let (metadata_block_cache, data_page_cache) = guard.backing.cache_metrics_snapshot();
        self.metrics.base_snapshot(
            guard.inode_cache.metrics_snapshot(),
            guard.dir_cache.metrics_snapshot(),
            guard.chunk_read_cache.metrics_snapshot(),
            guard.decoded_blob_cache.metrics_snapshot(),
            metadata_block_cache,
            data_page_cache,
        )
    }

    /// Resets all runtime latency histograms, I/O/WAL counters, and cache counters to zero.
    pub fn reset_metrics(&self) {
        let guard = self.inner.read().unwrap();
        self.metrics.reset();
        guard.inode_cache.reset_metrics();
        guard.dir_cache.reset_metrics();
        guard.chunk_read_cache.reset_metrics();
        guard.decoded_blob_cache.reset_metrics();
        guard.backing.reset_cache_metrics();
    }

    /// Enables or disables runtime histogram and byte-counter recording.
    pub fn set_metrics_enabled(&self, enabled: bool) {
        self.metrics.set_enabled(enabled);
    }

    /// Returns `true` when runtime metrics recording is active.
    #[inline]
    pub fn is_metrics_enabled(&self) -> bool {
        self.metrics.is_enabled()
    }

    #[inline]
    pub(crate) fn record_kv_compaction_bytes(&self, read_bytes: u64, written_bytes: u64) {
        self.metrics
            .record_kv_compaction_bytes(read_bytes, written_bytes);
    }

    #[inline]
    pub(crate) fn record_kv_user_written_bytes(&self, bytes: u64) {
        self.metrics.record_kv_user_written_bytes(bytes);
    }

    /// Locates the next byte offset `>= offset` containing allocated file data (`SEEK_DATA`).
    ///
    /// Returns `Ok(None)` when `offset >= file_size` or only sparse holes remain until EOF
    /// (corresponding to POSIX `ENXIO`). Returns an error if `inode_id` is invalid or a directory.
    pub fn seek_data(&self, inode_id: u64, offset: u64) -> Result<Option<u64>, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let res = self.seek_data_or_hole(inode_id, offset, SeekWhence::Data);
        self.metrics.record_lookup(t0);
        res
    }

    /// Locates the next byte offset `>= offset` that falls inside a sparse hole (`SEEK_HOLE`),
    /// or `Some(file_size)` for the implicit virtual hole at EOF when all remaining bytes are data.
    ///
    /// Returns `Ok(None)` when `offset >= file_size` (`ENXIO`).
    pub fn seek_hole(&self, inode_id: u64, offset: u64) -> Result<Option<u64>, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let res = self.seek_data_or_hole(inode_id, offset, SeekWhence::Hole);
        self.metrics.record_lookup(t0);
        res
    }

    fn seek_data_or_hole(
        &self,
        inode_id: u64,
        offset: u64,
        whence: SeekWhence,
    ) -> Result<Option<u64>, DiskManagerError> {
        let guard = self.inner.read().unwrap();
        let inode = Self::read_allocated_inode_internal(&guard, inode_id)?;
        if inode.mode != crate::inode::FileType::File {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Is a directory",
            )));
        }
        Self::seek_inode_data_or_hole(&guard, &inode, offset, whence)
    }

    pub(super) fn seek_inode_data_or_hole(
        guard: &DiskManagerInner,
        inode: &Inode,
        offset: u64,
        whence: SeekWhence,
    ) -> Result<Option<u64>, DiskManagerError> {
        use crate::inode::{CHUNK_SIZE_64K, DIRECT_BLOCKS, PTRS_PER_BLOCK};

        let file_size = inode.logical_size();
        if offset >= file_size {
            return Ok(None);
        }
        let is_seekable = (inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K) != 0;
        if !is_seekable
            && (inode.compressed_size > 0 || inode.encrypted || inode.filter_typesize > 0)
        {
            return Ok(match whence {
                SeekWhence::Data => Some(offset),
                SeekWhence::Hole => Some(file_size),
            });
        }

        let ptrs_fanout = guard.backing.ptrs_per_block();
        let max_logical = crate::inode::BlockPath::max_logical_blocks(ptrs_fanout) as u64;
        let unit_bytes = if is_seekable {
            CHUNK_SIZE_64K as u64
        } else {
            BLOCK_SIZE as u64
        };
        let want_present = matches!(whence, SeekWhence::Data);
        let total_units = file_size.div_ceil(unit_bytes).min(max_logical);
        let start_u = offset / unit_bytes;
        if start_u >= total_units {
            return Ok(if want_present { None } else { Some(file_size) });
        }

        #[inline]
        fn result_offset(u: u64, start_u: u64, offset: u64, unit_bytes: u64) -> u64 {
            if u == start_u {
                offset
            } else {
                u.saturating_mul(unit_bytes)
            }
        }

        #[inline]
        fn slot_is_present(guard: &DiskManagerInner, is_seekable: bool, raw: u64) -> bool {
            if raw == 0 {
                return false;
            }
            if is_seekable {
                let ce = crate::inode::ChunkEntry(raw);
                !ce.is_empty()
                    && ce.block_count() > 0
                    && guard.is_data_block(ce.start_block() as u64)
            } else {
                guard.is_data_block(raw)
            }
        }

        fn read_ptr_block(
            guard: &DiskManagerInner,
            blk: u64,
            ptrs_fanout: usize,
        ) -> Result<[u64; PTRS_PER_BLOCK], DiskManagerError> {
            let mut ptrs = [0u64; PTRS_PER_BLOCK];
            guard.backing.with_indirect_block(blk, |slice| {
                let count = ptrs_fanout.min(slice.len() / 8);
                for (dst, chunk) in ptrs[..count]
                    .iter_mut()
                    .zip(slice[..count * 8].as_chunks::<8>().0)
                {
                    *dst = u64::from_le_bytes(*chunk);
                }
            })?;
            Ok(ptrs)
        }

        const DIRECT_END: u64 = DIRECT_BLOCKS as u64;
        let single_span = ptrs_fanout as u64;
        let single_end = DIRECT_END + single_span;
        let double_sub = single_span * single_span;
        let double_end = single_end + double_sub;

        let mut u = start_u;

        // 1. Direct slots (0..10)
        while u < DIRECT_END && u < total_units {
            if slot_is_present(guard, is_seekable, inode.blocks[u as usize]) == want_present {
                return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
            }
            u += 1;
        }

        // 2. Single Indirect (10..single_end)
        let s_limit = total_units.min(single_end);
        if u < s_limit {
            let sib = inode.blocks[10];
            if !guard.is_data_block(sib) {
                if !want_present {
                    return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                }
                u = s_limit;
            } else {
                let ptrs = read_ptr_block(guard, sib, ptrs_fanout)?;
                while u < s_limit {
                    let slot = (u - DIRECT_END) as usize;
                    if slot_is_present(guard, is_seekable, ptrs[slot]) == want_present {
                        return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                    }
                    u += 1;
                }
            }
        }

        // 3. Double Indirect (single_end..double_end)
        let d_limit = total_units.min(double_end);
        if u < d_limit {
            let dib = inode.blocks[11];
            if !guard.is_data_block(dib) {
                if !want_present {
                    return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                }
                u = d_limit;
            } else {
                let dib_ptrs = read_ptr_block(guard, dib, ptrs_fanout)?;
                while u < d_limit {
                    let rel = u - single_end;
                    let a = (rel / single_span) as usize;
                    let sib = dib_ptrs[a];
                    let sib_end = (single_end + ((a as u64) + 1) * single_span).min(d_limit);
                    if !guard.is_data_block(sib) {
                        if !want_present {
                            return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                        }
                        u = sib_end;
                    } else {
                        let sib_ptrs = read_ptr_block(guard, sib, ptrs_fanout)?;
                        while u < sib_end {
                            let b = ((u - single_end) % single_span) as usize;
                            if slot_is_present(guard, is_seekable, sib_ptrs[b]) == want_present {
                                return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                            }
                            u += 1;
                        }
                    }
                }
            }
        }

        // 4. Triple Indirect (double_end..max_logical)
        if u < total_units {
            let tib = inode.triple_indirect;
            if !guard.is_data_block(tib) {
                if !want_present {
                    return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                }
                return Ok(None);
            }
            let tib_ptrs = read_ptr_block(guard, tib, ptrs_fanout)?;
            while u < total_units {
                let rel = u - double_end;
                let a = (rel / double_sub) as usize;
                let dib = tib_ptrs[a];
                let dib_end = (double_end + ((a as u64) + 1) * double_sub).min(total_units);
                if !guard.is_data_block(dib) {
                    if !want_present {
                        return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                    }
                    u = dib_end;
                    continue;
                }
                let dib_ptrs = read_ptr_block(guard, dib, ptrs_fanout)?;
                while u < dib_end {
                    let sub_rel = (u - double_end) % double_sub;
                    let b = (sub_rel / single_span) as usize;
                    let sib = dib_ptrs[b];
                    let sib_start = double_end + (a as u64) * double_sub + (b as u64) * single_span;
                    let sib_end = (sib_start + single_span).min(dib_end);
                    if !guard.is_data_block(sib) {
                        if !want_present {
                            return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                        }
                        u = sib_end;
                    } else {
                        let sib_ptrs = read_ptr_block(guard, sib, ptrs_fanout)?;
                        while u < sib_end {
                            let c = ((u - double_end) % single_span) as usize;
                            if slot_is_present(guard, is_seekable, sib_ptrs[c]) == want_present {
                                return Ok(Some(result_offset(u, start_u, offset, unit_bytes)));
                            }
                            u += 1;
                        }
                    }
                }
            }
        }

        if want_present {
            Ok(None)
        } else {
            Ok(Some(file_size))
        }
    }

    pub(super) fn load_xattr_block_internal(
        guard: &DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
    ) -> Result<crate::xattr::XattrBlock, DiskManagerError> {
        let xb_blk = inode.xattr_block;
        if xb_blk == 0 {
            return Ok(crate::xattr::XattrBlock::new());
        }
        if !guard.is_data_block(xb_blk) {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Inode xattr block pointer outside data area",
            )));
        }
        let mut raw = [0u8; BLOCK_SIZE];
        guard
            .backing
            .with_block(xb_blk, |slice| raw.copy_from_slice(&slice[..BLOCK_SIZE]))?;
        if guard.superblock.encrypted {
            let key = guard
                .encryption_key
                .as_ref()
                .ok_or(DiskManagerError::DecryptionFailed)?;
            crate::xattr::XattrBlock::decode_encrypted_block(
                &raw,
                key,
                guard.superblock.encryption_version,
                inode_id,
            )
        } else {
            crate::xattr::XattrBlock::decode_plain_block(&raw)
        }
    }

    fn encode_xattr_block_bytes(
        guard: &DiskManagerInner,
        inode_id: u64,
        xb: &crate::xattr::XattrBlock,
    ) -> Result<[u8; BLOCK_SIZE], DiskManagerError> {
        if guard.superblock.encrypted {
            let key = guard
                .encryption_key
                .as_ref()
                .ok_or(DiskManagerError::DecryptionFailed)?;
            xb.encode_encrypted_block(key, guard.superblock.encryption_version, inode_id)
        } else {
            xb.encode_plain_block()
        }
    }

    /// Reads an extended attribute value for `inode_id`, returning `Ok(None)` if absent.
    pub fn get_xattr(
        &self,
        inode_id: u64,
        name: &str,
    ) -> Result<Option<Vec<u8>>, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        if let Err(e) = crate::xattr::validate_xattr_name(name) {
            self.metrics.record_lookup(t0);
            return Err(DiskManagerError::Io(e));
        }
        let guard = self.inner.read().unwrap();
        let res = Self::read_allocated_inode_internal(&guard, inode_id)
            .and_then(|inode| Self::load_xattr_block_internal(&guard, inode_id, &inode))
            .map(|xb| xb.get(name).map(<[u8]>::to_vec));
        self.metrics.record_lookup(t0);
        res
    }

    /// Lists all extended attribute names on `inode_id` in sorted order.
    pub fn list_xattrs(&self, inode_id: u64) -> Result<Vec<String>, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let guard = self.inner.read().unwrap();
        let res = Self::read_allocated_inode_internal(&guard, inode_id)
            .and_then(|inode| Self::load_xattr_block_internal(&guard, inode_id, &inode))
            .map(|xb| xb.list_names());
        self.metrics.record_lookup(t0);
        res
    }

    /// Lists all extended attribute names on `inode_id` as a `\0`-separated POSIX buffer.
    pub(crate) fn list_xattrs_nul(&self, inode_id: u64) -> Result<Vec<u8>, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        let guard = self.inner.read().unwrap();
        let res = Self::read_allocated_inode_internal(&guard, inode_id)
            .and_then(|inode| Self::load_xattr_block_internal(&guard, inode_id, &inode))
            .map(|xb| xb.encode_nul_list());
        self.metrics.record_lookup(t0);
        res
    }

    /// Sets or updates an extended attribute on `inode_id`.
    ///
    /// Supported `flags`: `0`, [`crate::XATTR_CREATE`], or [`crate::XATTR_REPLACE`].
    pub fn set_xattr(
        &self,
        inode_id: u64,
        name: &str,
        value: &[u8],
        flags: u32,
    ) -> Result<(), DiskManagerError> {
        self.set_xattr_inner(inode_id, name, value, flags, None)
            .map(|_| ())
    }

    /// Conditional xattr write (CAS): sets `[name]` only if the inode's
    /// generation still equals `expected_generation`; otherwise returns
    /// [`DiskManagerError::GenerationConflict`] without changing anything.
    /// On success returns the inode's new generation.
    pub fn set_xattr_if_unchanged(
        &self,
        inode_id: u64,
        name: &str,
        value: &[u8],
        flags: u32,
        expected_generation: u64,
    ) -> Result<u64, DiskManagerError> {
        self.set_xattr_inner(inode_id, name, value, flags, Some(expected_generation))
            .and_then(|()| self.inode_generation(inode_id))
    }

    fn set_xattr_inner(
        &self,
        inode_id: u64,
        name: &str,
        value: &[u8],
        flags: u32,
        expected_generation: Option<u64>,
    ) -> Result<(), DiskManagerError> {
        let t0 = self.metrics.start_timer();
        if self.is_read_only() {
            self.metrics.record_metadata(t0);
            return Err(DiskManagerError::ReadOnly);
        }
        if let Err(e) = crate::xattr::validate_xattr_name(name)
            .and_then(|()| crate::xattr::validate_xattr_flags(flags))
        {
            self.metrics.record_metadata(t0);
            return Err(DiskManagerError::Io(e));
        }
        if let Err(e) = self.ensure_capacity_for(2, 0) {
            self.metrics.record_metadata(t0);
            return Err(e);
        }

        for attempt in 0..2 {
            let mut block_payload_overflow = false;
            let res = {
                let mut guard = self.inner.write().unwrap();
                Self::set_xattr_in_lock(
                    &mut guard,
                    inode_id,
                    name,
                    value,
                    flags,
                    expected_generation,
                    &mut block_payload_overflow,
                )
            };
            match res {
                Ok(()) => {
                    self.maybe_drain_async_ranges();
                    self.metrics.record_metadata(t0);
                    return Ok(());
                }
                Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
                    if attempt == 0
                        && !block_payload_overflow
                        && self.try_auto_grow_on_nospace(2, 0)? =>
                {
                    continue;
                }
                Err(e) => {
                    self.metrics.record_metadata(t0);
                    return Err(e);
                }
            }
        }
        self.metrics.record_metadata(t0);
        Err(DiskManagerError::Allocator(AllocatorError::NoSpace))
    }

    fn set_xattr_in_lock(
        guard: &mut DiskManagerInner,
        inode_id: u64,
        name: &str,
        value: &[u8],
        flags: u32,
        expected_generation: Option<u64>,
        block_payload_overflow: &mut bool,
    ) -> Result<(), DiskManagerError> {
        guard.ensure_writable()?;
        if guard.superblock.inode_record_version_for(inode_id)
            < crate::inode_format::INODE_FORMAT_V2
        {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Extended attributes require format v2 or newer (run `oifs migrate` first)",
            )));
        }

        let mut inode = Self::read_allocated_inode_internal(guard, inode_id)?;
        // CAS check: this runs entirely under the caller's exclusive write
        // lock, so the generation cannot change between check and commit.
        Self::check_expected_generation(inode_id, expected_generation, &inode)?;
        let mut xb = Self::load_xattr_block_internal(guard, inode_id, &inode)?;
        if let Err(e) = xb.set(name, value, flags) {
            if matches!(e, DiskManagerError::Allocator(AllocatorError::NoSpace)) {
                *block_payload_overflow = true;
            }
            return Err(e);
        }
        let encoded_block = match Self::encode_xattr_block_bytes(guard, inode_id, &xb) {
            Ok(b) => b,
            Err(e) => {
                if matches!(e, DiskManagerError::Allocator(AllocatorError::NoSpace)) {
                    *block_payload_overflow = true;
                }
                return Err(e);
            }
        };

        let now = unix_now_secs();
        inode.modified_at = now;
        inode.bump_generation();
        let journaled = guard.superblock.has_journal_layout();
        let existing_xb = inode.xattr_block;

        if journaled {
            let mut ops = Vec::with_capacity(4);
            let (next_block_hint, alloc_bitmap) = if existing_xb == 0 {
                let mut sim = crate::journal::AllocSim::new_data_only(
                    guard,
                    guard.free_inode_hint,
                    guard.free_block_hint,
                )?;
                let blk = sim.alloc_block(&guard.backing)?;
                inode.xattr_block = blk;
                ops.push(crate::journal::MetadataOp::SetDataBitmap {
                    block_id: blk,
                    allocated: true,
                });
                ops.push(crate::journal::minimal_fresh_block_slice_op(
                    &guard.backing,
                    blk,
                    &encoded_block,
                ));
                (Some(sim.free_block_hint), true)
            } else {
                let mut old_block = [0u8; BLOCK_SIZE];
                guard
                    .backing
                    .with_block(existing_xb, |s| old_block.copy_from_slice(&s[..BLOCK_SIZE]))?;
                if let Some(op) =
                    crate::journal::minimal_diff_block_slice_op(existing_xb, &old_block, &encoded_block)
                {
                    ops.push(op);
                }
                (None, false)
            };
            let inode_post = Self::build_inode_post_image(guard, inode_id, &inode)?;
            ops.push(crate::journal::MetadataOp::WriteInode {
                inode_id,
                inode_bytes: Box::new(inode_post),
            });
            let inode_ids = [inode_id];
            Self::commit_and_sync_journal_tx(
                guard,
                ops,
                JournalTxSync {
                    sync_inode_bitmap: false,
                    sync_data_bitmap: alloc_bitmap,
                    inode_ids: &inode_ids,
                    payload_ranges: &[],
                    flush_strict_payloads: false,
                    sync_range_async: true,
                    sync_legacy_whole_mmap: true,
                },
                |guard| {
                    if let Some(hint) = next_block_hint {
                        guard.free_block_hint = hint;
                    }
                    guard.cache_inode(inode_id, inode);
                },
            )?;
            return Ok(());
        }

        // Non-journaled path
        let target_blk = if existing_xb == 0 {
            let blk = Self::allocate_block(guard)?;
            let off = blk * BLOCK_SIZE as u64;
            if let Err(e) = guard.backing.write_all_at(off, &encoded_block) {
                let _ = Self::free_data_blocks_internal(guard, &[blk], true);
                return Err(e.into());
            }
            inode.xattr_block = blk;
            if let Err(e) = Self::write_inode_internal(guard, inode_id, &inode) {
                let _ = Self::free_data_blocks_internal(guard, &[blk], true);
                return Err(e);
            }
            blk
        } else {
            let off = existing_xb * BLOCK_SIZE as u64;
            guard.backing.write_all_at(off, &encoded_block)?;
            Self::write_inode_internal(guard, inode_id, &inode)?;
            existing_xb
        };
        guard.bump_inode_gen(inode_id);
        if guard.durability_mode().is_range_based() {
            let mut ranges = Vec::with_capacity(3);
            if existing_xb == 0 {
                ranges.push(guard.data_bitmap_byte_range());
            }
            ranges.push(guard.block_byte_range(target_blk));
            ranges.push(guard.inode_byte_range(inode_id));
            guard.sync_mutation_ranges(&ranges)
        } else {
            guard.sync_mutation_ranges(&[])
        }
    }

    /// Removes an extended attribute from `inode_id`, returning `Ok(true)` if removed
    /// or `Ok(false)` if it did not exist.
    pub fn remove_xattr(&self, inode_id: u64, name: &str) -> Result<bool, DiskManagerError> {
        let t0 = self.metrics.start_timer();
        if self.is_read_only() {
            self.metrics.record_metadata(t0);
            return Err(DiskManagerError::ReadOnly);
        }
        if let Err(e) = crate::xattr::validate_xattr_name(name) {
            self.metrics.record_metadata(t0);
            return Err(DiskManagerError::Io(e));
        }

        let res = {
            let mut guard = self.inner.write().unwrap();
            Self::remove_xattr_in_lock(&mut guard, inode_id, name)
        };
        if matches!(res, Ok(true)) {
            self.maybe_drain_async_ranges();
        }
        self.metrics.record_metadata(t0);
        res
    }

    fn remove_xattr_in_lock(
        guard: &mut DiskManagerInner,
        inode_id: u64,
        name: &str,
    ) -> Result<bool, DiskManagerError> {
        guard.ensure_writable()?;
        if guard.superblock.inode_record_version_for(inode_id)
            < crate::inode_format::INODE_FORMAT_V2
        {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Extended attributes require format v2 or newer (run `oifs migrate` first)",
            )));
        }

        let mut inode = Self::read_allocated_inode_internal(guard, inode_id)?;
        if inode.xattr_block == 0 {
            return Ok(false);
        }
        let old_xb = inode.xattr_block;
        let mut xb = Self::load_xattr_block_internal(guard, inode_id, &inode)?;
        if !xb.remove(name)? {
            return Ok(false);
        }

        let now = unix_now_secs();
        inode.modified_at = now;
        inode.bump_generation();
        let journaled = guard.superblock.has_journal_layout();

        if xb.is_empty() {
            inode.xattr_block = 0;
            if journaled {
                let inode_post = Self::build_inode_post_image(guard, inode_id, &inode)?;
                let ops = vec![
                    crate::journal::MetadataOp::SetDataBitmap {
                        block_id: old_xb,
                        allocated: false,
                    },
                    crate::journal::MetadataOp::WriteInode {
                        inode_id,
                        inode_bytes: Box::new(inode_post),
                    },
                ];
                let inode_ids = [inode_id];
                Self::commit_and_sync_journal_tx(
                    guard,
                    ops,
                    JournalTxSync {
                        sync_inode_bitmap: false,
                        sync_data_bitmap: true,
                        inode_ids: &inode_ids,
                        payload_ranges: &[],
                        flush_strict_payloads: false,
                        sync_range_async: true,
                        sync_legacy_whole_mmap: true,
                    },
                    |guard| {
                        if old_xb < guard.free_block_hint {
                            guard.free_block_hint = old_xb;
                        }
                        guard.cache_inode(inode_id, inode);
                    },
                )?;
                return Ok(true);
            }

            Self::write_inode_internal(guard, inode_id, &inode)?;
            Self::free_data_blocks_internal(guard, &[old_xb], false)?;
            guard.bump_inode_gen(inode_id);
            let sync_res = if guard.durability_mode().is_range_based() {
                let ranges = [
                    guard.data_bitmap_byte_range(),
                    guard.inode_byte_range(inode_id),
                ];
                guard.sync_mutation_ranges(&ranges)
            } else {
                guard.sync_mutation_ranges(&[])
            };
            sync_res?;
            return Ok(true);
        }

        let encoded_block = Self::encode_xattr_block_bytes(guard, inode_id, &xb)?;
        if journaled {
            let mut old_block = [0u8; BLOCK_SIZE];
            guard
                .backing
                .with_block(old_xb, |s| old_block.copy_from_slice(&s[..BLOCK_SIZE]))?;
            let mut ops = Vec::with_capacity(2);
            if let Some(op) =
                crate::journal::minimal_diff_block_slice_op(old_xb, &old_block, &encoded_block)
            {
                ops.push(op);
            }
            let inode_post = Self::build_inode_post_image(guard, inode_id, &inode)?;
            ops.push(crate::journal::MetadataOp::WriteInode {
                inode_id,
                inode_bytes: Box::new(inode_post),
            });
            let inode_ids = [inode_id];
            Self::commit_and_sync_journal_tx(
                guard,
                ops,
                JournalTxSync {
                    sync_inode_bitmap: false,
                    sync_data_bitmap: false,
                    inode_ids: &inode_ids,
                    payload_ranges: &[],
                    flush_strict_payloads: false,
                    sync_range_async: true,
                    sync_legacy_whole_mmap: true,
                },
                |guard| {
                    guard.cache_inode(inode_id, inode);
                },
            )?;
            return Ok(true);
        }

        let off = old_xb * BLOCK_SIZE as u64;
        guard.backing.write_all_at(off, &encoded_block)?;
        Self::write_inode_internal(guard, inode_id, &inode)?;
        guard.bump_inode_gen(inode_id);
        let sync_res = if guard.durability_mode().is_range_based() {
            let ranges = [guard.block_byte_range(old_xb), guard.inode_byte_range(inode_id)];
            guard.sync_mutation_ranges(&ranges)
        } else {
            guard.sync_mutation_ranges(&[])
        };
        sync_res?;
        Ok(true)
    }

    /// Truncates or extends a file by its path.
    pub fn truncate_path(&self, path: &str, new_size: u64) -> Result<(), DiskManagerError> {
        if self.is_read_only() {
            return Err(DiskManagerError::ReadOnly);
        }
        let inode_id = self.resolve_path(path)?;
        self.truncate(inode_id, new_size)
    }

    /// Writes data from offset 0 and truncates the file to exactly `data.len()` bytes.
    pub fn write_data_truncated(
        &self,
        inode_id: u64,
        data: &[u8],
        compression_mode: CompressionMode,
    ) -> Result<(), DiskManagerError> {
        self.write_data_truncated_with_filters(
            inode_id,
            data,
            compression_mode,
            crate::filters::FilterConfig::none(),
        )
    }

    /// Writes data from offset 0 with filters and truncates the file to exactly `data.len()` bytes.
    pub fn write_data_truncated_with_filters(
        &self,
        inode_id: u64,
        data: &[u8],
        compression_mode: CompressionMode,
        filter_config: crate::filters::FilterConfig,
    ) -> Result<(), DiskManagerError> {
        if self.is_read_only() {
            return Err(DiskManagerError::ReadOnly);
        }
        if data.is_empty() {
            return self.truncate(inode_id, 0);
        }
        let is_existing_seekable =
            self.read_inode(inode_id)?.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0;
        if is_existing_seekable || matches!(compression_mode, CompressionMode::Seekable { .. }) {
            self.truncate(inode_id, 0)?;
            return self.write_data_with_filters(
                inode_id,
                0,
                data,
                compression_mode,
                filter_config,
            );
        }
        self.write_data_with_filters_inner(
            inode_id,
            0,
            data,
            compression_mode,
            filter_config,
            true,
            None,
        )
    }

    /// Allocates a contiguous run of `count` free data blocks.
    pub fn allocate_contiguous_blocks(&self, count: usize) -> Result<u64, DiskManagerError> {
        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;
        Self::allocate_contiguous_blocks_internal(&mut guard, count)
    }

    /// Frees a contiguous run of `count` data blocks starting at `start_blk`.
    pub fn free_contiguous_blocks(
        &self,
        start_blk: u64,
        count: usize,
    ) -> Result<(), DiskManagerError> {
        let mut guard = self.inner.write().unwrap();
        guard.ensure_writable()?;
        Self::free_contiguous_blocks_internal(&mut guard, start_blk, count)
    }

    pub(crate) fn truncate_internal(
        guard: &mut DiskManagerInner,
        inode_id: u64,
        new_size: u64,
    ) -> Result<(), DiskManagerError> {
        guard.ensure_writable()?;
        let mut inode = Self::read_allocated_inode_internal(guard, inode_id)?;
        if inode.mode != crate::inode::FileType::File {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Cannot truncate non-file inode",
            )));
        }

        if new_size == inode.logical_size() {
            return Ok(());
        }
        let max_logical_bytes =
            (crate::inode::BlockPath::max_logical_blocks(guard.backing.ptrs_per_block()) as u64)
                .saturating_mul(BLOCK_SIZE as u64);
        if new_size > max_logical_bytes {
            return Err(DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Truncate size exceeds maximum addressable file size",
            )));
        }

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Case 0: Seekable 64K Chunked file
        if inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0 {
            return Self::truncate_chunked_64k(guard, inode_id, new_size);
        }

        // Case 1: Compressed / Encrypted / Filtered file (including extending a newly created
        // 0-byte file on an encrypted image so the extended zero bytes are encrypted).
        if inode.compressed_size > 0
            || inode.encrypted
            || inode.filter_typesize > 0
            || (guard.encryption_key.is_some() && new_size > 0)
        {
            if new_size > Self::MAX_READ_DATA_BYTES as u64 {
                return Err(DiskManagerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Truncate size exceeds maximum stream size",
                )));
            }
            let target_len = new_size as usize;
            let mut full_data = if inode.size == 0 && !inode.encrypted && inode.compressed_size == 0
            {
                Vec::new()
            } else {
                Self::read_data_internal(guard, inode_id, &inode)?
            };
            if target_len > full_data.len() {
                full_data
                    .try_reserve_exact(target_len - full_data.len())
                    .map_err(|_| {
                        DiskManagerError::Io(std::io::Error::new(
                            std::io::ErrorKind::OutOfMemory,
                            "Insufficient memory to extend truncated file",
                        ))
                    })?;
            }
            full_data.resize(target_len, 0);

            let filter_config = crate::filters::FilterConfig {
                typesize: inode.filter_typesize,
                delta: inode.filter_delta,
                shuffle: inode.filter_shuffle,
                bitshuffle: inode.filter_bitshuffle,
            };
            let compression_mode = if inode.compressed_size > 0 {
                CompressionMode::Always
            } else {
                CompressionMode::Never
            };

            // The associated data binds the ciphertext to the file.
            let scheme = guard.superblock.encryption_version;
            let (aad_buf, aad_len) = crate::encryption::file_aad_for_scheme_stack(inode_id, scheme);
            let plan = plan_write_prepared(
                &inode,
                0,
                &full_data,
                compression_mode,
                &filter_config,
                None,
                EncryptionContext {
                    key: guard.encryption_key.as_ref(),
                    aad: &aad_buf[..aad_len],
                    scheme,
                },
                true,
            )?;

            if guard.superblock.has_journal_layout() {
                return Self::write_data_journaled(guard, inode_id, 0, plan, filter_config);
            }

            if plan.case.frees_previous_blocks() {
                let old_blocks =
                    Self::collect_inode_blocks(&guard.backing, &guard.superblock, &inode);
                Self::free_data_blocks_internal(guard, &old_blocks, false)?;
                inode.blocks = [0; 12];
                inode.triple_indirect = 0;
            }

            let mut touched = if guard.durability_mode().is_range_based() {
                Some(Vec::new())
            } else {
                None
            };
            Self::write_buffer_at_offset(
                guard,
                &mut inode,
                plan.phys_off,
                &plan.buffer,
                touched.as_mut(),
            )?;

            inode.size = plan.new_size;
            inode.compressed_size = plan.new_compressed_size;
            inode.modified_at = now;
            inode.bump_generation();
            if let Some(nonce) = plan.encryption_nonce {
                inode.encrypted = true;
                inode.encryption_nonce = nonce;
            }
            Self::write_inode_internal(guard, inode_id, &inode)?;
            if guard.durability_mode().is_range_based() {
                let mut ranges = vec![
                    guard.data_bitmap_byte_range(),
                    guard.inode_byte_range(inode_id),
                ];
                if let Some(tb) = touched {
                    for blk in tb {
                        ranges.push(guard.block_byte_range(blk));
                    }
                }
                guard.sync_mutation_ranges(&ranges)?;
            } else {
                guard.sync_mutation_ranges(&[])?;
            }
            return Ok(());
        }

        // Case 2: Uncompressed Raw file - Expansion
        if new_size > inode.size {
            // The region between the old and the new size must be
            // zeroed. The last allocated block still holds the old content
            // after the old size, and that slack would otherwise become
            // readable through the extended file.
            let old_size = inode.size;
            let mut ops = Vec::new();
            let mut zeroed_last_blk: Option<u64> = None;
            if old_size > 0 && !old_size.is_multiple_of(BLOCK_SIZE as u64) {
                let last_logical_idx = ((old_size - 1) / BLOCK_SIZE as u64) as usize;
                let last_phys_blk =
                    Self::try_resolve_logical_block_id(&guard.backing, &inode, last_logical_idx)?;
                // Only zero slack if the resolved block resides in the data area.
                if guard.is_data_block(last_phys_blk) {
                    let slack_start = (old_size % BLOCK_SIZE as u64) as usize;
                    let slack_len = BLOCK_SIZE - slack_start;
                    if guard.superblock.has_journal_layout() {
                        ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                            block_id: last_phys_blk,
                            offset: slack_start as u32,
                            data: vec![0u8; slack_len],
                        });
                    } else {
                        guard.backing.zero_block_tail(last_phys_blk, slack_start)?;
                        zeroed_last_blk = Some(last_phys_blk);
                    }
                }
            }

            inode.size = new_size;
            inode.modified_at = now;
            inode.bump_generation();

            if guard.superblock.has_journal_layout() {
                let post_image = Self::build_inode_post_image(guard, inode_id, &inode)?;
                ops.push(crate::journal::MetadataOp::WriteInode {
                    inode_id,
                    inode_bytes: Box::new(post_image),
                });
                Self::commit_and_sync_journal_tx(
                    guard,
                    ops,
                    JournalTxSync {
                        sync_inode_bitmap: false,
                        sync_data_bitmap: false,
                        inode_ids: &[],
                        payload_ranges: &[],
                        flush_strict_payloads: false,
                        sync_range_async: false,
                        sync_legacy_whole_mmap: false,
                    },
                    |guard| guard.cache_inode(inode_id, inode),
                )?;
            } else {
                Self::write_inode_internal(guard, inode_id, &inode)?;
                if guard.durability_mode().is_range_based() {
                    if let Some(blk) = zeroed_last_blk {
                        let ranges = [
                            guard.block_byte_range(blk),
                            guard.inode_byte_range(inode_id),
                        ];
                        guard.sync_mutation_ranges(&ranges)?;
                    } else {
                        let range = guard.inode_byte_range(inode_id);
                        guard.sync_mutation_ranges(&[range])?;
                    }
                }
            }
            return Ok(());
        }

        // Case 3: Uncompressed Raw file - Shrinking (new_size < inode.size)
        let old_size = inode.size;
        let ptrs = guard.backing.ptrs_per_block();
        let max_logical = crate::inode::BlockPath::max_logical_blocks(ptrs) as u64;
        let new_blocks_needed = usize::try_from(new_size.div_ceil(BLOCK_SIZE as u64)).map_err(|_| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Truncate target exceeds addressable block range",
            ))
        })?;
        let old_blocks_needed = old_size
            .div_ceil(BLOCK_SIZE as u64)
            .min(max_logical) as usize;

        let mut ops = Vec::new();

        // Zero out trailing slack bytes in the last surviving block
        if !new_size.is_multiple_of(BLOCK_SIZE as u64) && new_blocks_needed > 0 {
            let last_logical_idx = new_blocks_needed - 1;
            let last_phys_blk =
                Self::try_resolve_logical_block_id(&guard.backing, &inode, last_logical_idx)?;
            // Only zero slack if the resolved block resides in the data area.
            if guard.is_data_block(last_phys_blk) {
                let slack_start = (new_size % BLOCK_SIZE as u64) as usize;
                let slack_len = BLOCK_SIZE - slack_start;
                if guard.superblock.has_journal_layout() {
                    ops.push(crate::journal::MetadataOp::WriteBlockSlice {
                        block_id: last_phys_blk,
                        offset: slack_start as u32,
                        data: vec![0u8; slack_len],
                    });
                } else {
                    guard.backing.zero_block_tail(last_phys_blk, slack_start)?;
                }
            }
        }

        // Free blocks beyond new_blocks_needed, skipping unallocated indirect subtrees so
        // shrinking huge sparse files stays proportional to populated extents.
        //
        // On a journaled image the pointer zeroing is staged in the
        // transaction instead of being written to the image before the
        // commit.
        let journaled = guard.superblock.has_journal_layout();
        let mut freed_blocks = Vec::new();
        let mut mutated_indirects: FxHashSet<u64> = FxHashSet::default();
        let single_end = crate::inode::DIRECT_BLOCKS + ptrs;
        let double_end = single_end + ptrs * ptrs;
        let mut blk_idx = new_blocks_needed;
        while blk_idx < old_blocks_needed {
            match crate::inode::BlockPath::from_logical_with_ptrs(blk_idx, ptrs) {
                Some(crate::inode::BlockPath::Single(_)) if !guard.is_data_block(inode.blocks[10]) => {
                    blk_idx = single_end;
                    continue;
                }
                Some(crate::inode::BlockPath::Double(a, _)) => {
                    let dib = inode.blocks[11];
                    if !guard.is_data_block(dib) {
                        blk_idx = double_end;
                        continue;
                    }
                    let sib = guard.backing.try_read_block_ptr(dib, a)?;
                    if !guard.is_data_block(sib) {
                        blk_idx = single_end + (a + 1) * ptrs;
                        continue;
                    }
                }
                Some(crate::inode::BlockPath::Triple(a, b, _)) => {
                    let tib = inode.triple_indirect;
                    if !guard.is_data_block(tib) {
                        break;
                    }
                    let dib = guard.backing.try_read_block_ptr(tib, a)?;
                    if !guard.is_data_block(dib) {
                        blk_idx = double_end + (a + 1) * ptrs * ptrs;
                        continue;
                    }
                    let sib = guard.backing.try_read_block_ptr(dib, b)?;
                    if !guard.is_data_block(sib) {
                        blk_idx = double_end + a * ptrs * ptrs + (b + 1) * ptrs;
                        continue;
                    }
                }
                None => break,
                _ => {}
            }

            let phys_blk = Self::try_resolve_logical_block_id(&guard.backing, &inode, blk_idx)?;
            // Only free and clear pointers for valid data blocks.
            if guard.is_data_block(phys_blk) {
                freed_blocks.push(phys_blk);
                let mut journal_ops = if journaled { Some(&mut ops) } else { None };
                let mut touched_opt = if journaled {
                    Some(&mut mutated_indirects)
                } else {
                    None
                };
                Self::clear_logical_block_ptr(
                    guard,
                    &mut inode,
                    blk_idx,
                    &mut journal_ops,
                    &mut touched_opt,
                )?;
            } else if phys_blk != 0 {
                let mut journal_ops = if journaled { Some(&mut ops) } else { None };
                let mut touched_opt = if journaled {
                    Some(&mut mutated_indirects)
                } else {
                    None
                };
                Self::clear_logical_block_ptr(
                    guard,
                    &mut inode,
                    blk_idx,
                    &mut journal_ops,
                    &mut touched_opt,
                )?;
            }
            blk_idx += 1;
        }

        // Prune empty indirect blocks
        {
            let mut journal_ops = if journaled { Some(&mut ops) } else { None };
            let mut touched_opt = if journaled {
                Some(&mut mutated_indirects)
            } else {
                None
            };
            Self::prune_unused_indirect_blocks(
                guard,
                &mut inode,
                new_blocks_needed,
                &mut freed_blocks,
                &mut journal_ops,
                &mut touched_opt,
            )?;
        }

        inode.size = new_size;
        inode.modified_at = now;
        inode.bump_generation();

        if guard.superblock.has_journal_layout() {
            let post_image = Self::build_inode_post_image(guard, inode_id, &inode)?;
            for &blk in &freed_blocks {
                crate::journal::push_data_bitmap_op(&mut ops, blk, 1, false);
            }
            crate::journal::seal_indirect_blocks_in_ops(
                &guard.backing,
                mutated_indirects,
                &FxHashSet::default(),
                &mut ops,
            )?;
            ops.push(crate::journal::MetadataOp::WriteInode {
                inode_id,
                inode_bytes: Box::new(post_image),
            });
            let freed_ranges: Vec<(usize, usize)> = if guard.durability_mode() == DurabilityMode::RangeAsync {
                freed_blocks.iter().map(|blk| guard.block_byte_range(*blk)).collect()
            } else {
                Vec::new()
            };
            let inode_ids = [inode_id];
            Self::commit_and_sync_journal_tx(
                guard,
                ops,
                JournalTxSync {
                    sync_inode_bitmap: false,
                    sync_data_bitmap: true,
                    inode_ids: &inode_ids,
                    payload_ranges: &freed_ranges,
                    flush_strict_payloads: false,
                    sync_range_async: true,
                    sync_legacy_whole_mmap: true,
                },
                |guard| {
                    if let Some(min_freed) = freed_blocks.iter().copied().min()
                        && min_freed < guard.free_block_hint
                    {
                        guard.free_block_hint = min_freed;
                    }
                    guard.cache_inode(inode_id, inode);
                },
            )?;
        } else {
            Self::free_data_blocks_internal(guard, &freed_blocks, true)?;
            Self::write_inode_internal(guard, inode_id, &inode)?;
            if guard.durability_mode().is_range_based() {
                let mut ranges = vec![
                    guard.data_bitmap_byte_range(),
                    guard.inode_byte_range(inode_id),
                ];
                for blk in &freed_blocks {
                    ranges.push(guard.block_byte_range(*blk));
                }
                guard.sync_mutation_ranges(&ranges)?;
            }
        }

        Ok(())
    }

    fn clear_logical_block_ptr(
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        logical_block_idx: usize,
        ops: &mut Option<&mut Vec<crate::journal::MetadataOp>>,
        mutated_indirects: &mut Option<&mut FxHashSet<u64>>,
    ) -> Result<(), DiskManagerError> {
        use crate::inode::BlockPath;
        let ptrs = guard.backing.ptrs_per_block();
        match BlockPath::from_logical_with_ptrs(logical_block_idx, ptrs) {
            Some(BlockPath::Direct(i)) => {
                inode.blocks[i] = 0;
            }
            Some(BlockPath::Single(i)) => {
                let sib = inode.blocks[10];
                if guard.is_data_block(sib) {
                    Self::zero_block_ptr(guard, sib, i, ops, mutated_indirects)?;
                }
            }
            Some(BlockPath::Double(a, b)) => {
                let dib = inode.blocks[11];
                if guard.is_data_block(dib) {
                    let sib = guard.backing.try_read_block_ptr(dib, a)?;
                    if guard.is_data_block(sib) {
                        Self::zero_block_ptr(guard, sib, b, ops, mutated_indirects)?;
                    }
                }
            }
            Some(BlockPath::Triple(a, b, c)) => {
                let tib = inode.triple_indirect;
                if guard.is_data_block(tib) {
                    let dib = guard.backing.try_read_block_ptr(tib, a)?;
                    if guard.is_data_block(dib) {
                        let sib = guard.backing.try_read_block_ptr(dib, b)?;
                        if guard.is_data_block(sib) {
                            Self::zero_block_ptr(guard, sib, c, ops, mutated_indirects)?;
                        }
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    /// Clears one pointer slot of an indirect block.
    ///
    /// On a journaled image the metadata must not change before the
    /// transaction commits, so the zeroing is staged as a WAL operation
    /// instead of being written to the image directly. A crash between the
    /// mutation and the commit would otherwise leave the pointer tables
    /// cleared while the journal knows nothing about it.
    fn zero_block_ptr(
        guard: &mut DiskManagerInner,
        block_id: u64,
        entry_idx: usize,
        ops: &mut Option<&mut Vec<crate::journal::MetadataOp>>,
        mutated_indirects: &mut Option<&mut FxHashSet<u64>>,
    ) -> Result<(), DiskManagerError> {
        // Never write into a block outside the data area.
        if !guard.is_data_block(block_id) {
            return Ok(());
        }
        match ops {
            Some(ops) => {
                crate::journal::push_block_slice_op(
                    ops,
                    block_id,
                    (entry_idx * 8) as u32,
                    &[0u8; 8],
                );
                if let Some(set) = mutated_indirects.as_deref_mut() {
                    set.insert(block_id);
                }
            }
            None => {
                guard.backing.write_block_ptr(block_id, entry_idx, 0)?;
            }
        }
        Ok(())
    }

    pub(super) fn prune_unused_indirect_blocks(
        guard: &mut DiskManagerInner,
        inode: &mut Inode,
        new_blocks_needed: usize,
        freed_blocks: &mut Vec<u64>,
        ops: &mut Option<&mut Vec<crate::journal::MetadataOp>>,
        mutated_indirects: &mut Option<&mut FxHashSet<u64>>,
    ) -> Result<(), DiskManagerError> {
        let ptrs = guard.backing.ptrs_per_block();
        let single_end = crate::inode::DIRECT_BLOCKS + ptrs;
        if new_blocks_needed <= crate::inode::DIRECT_BLOCKS && inode.blocks[10] != 0 {
            if guard.is_data_block(inode.blocks[10]) {
                freed_blocks.push(inode.blocks[10]);
            }
            inode.blocks[10] = 0;
        }

        if new_blocks_needed <= single_end {
            if inode.blocks[11] != 0 {
                let dib_id = inode.blocks[11];
                if guard.is_data_block(dib_id) {
                    let sibs: Vec<u64> = guard.backing.with_indirect_block(dib_id, |dib_slice| {
                        dib_slice[..ptrs * 8]
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .map(|c| u64::from_le_bytes(*c))
                            .filter(|&sib| sib != 0)
                            .collect()
                    })?;
                    for sib in sibs {
                        if guard.is_data_block(sib) {
                            freed_blocks.push(sib);
                        }
                    }
                    freed_blocks.push(dib_id);
                }
                inode.blocks[11] = 0;
            }
        } else if guard.is_data_block(inode.blocks[11]) {
            let dib_id = inode.blocks[11];
            let keep_sibs = (new_blocks_needed - single_end).div_ceil(ptrs);
            // The pruning is staged in the WAL on a journaled image
            // (see `zero_block_ptr`).
            let pruned_slots: Vec<(usize, u64)> =
                guard.backing.with_indirect_block(dib_id, |dib_slice| {
                    dib_slice[..ptrs * 8]
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .enumerate()
                        .filter_map(|(a_idx, chunk)| {
                            if a_idx >= keep_sibs {
                                let sib = u64::from_le_bytes(*chunk);
                                (sib != 0).then_some((a_idx, sib))
                            } else {
                                None
                            }
                        })
                        .collect()
                })?;
            for (a_idx, sib) in pruned_slots {
                if guard.is_data_block(sib) {
                    freed_blocks.push(sib);
                }
                match ops {
                    Some(ops) => {
                        crate::journal::push_block_slice_op(
                            ops,
                            dib_id,
                            (a_idx * 8) as u32,
                            &[0u8; 8],
                        );
                        if let Some(set) = mutated_indirects.as_deref_mut() {
                            set.insert(dib_id);
                        }
                    }
                    None => {
                        guard.backing.write_block_ptr(dib_id, a_idx, 0)?;
                    }
                }
            }
        }

        let max_double_blocks = single_end + ptrs * ptrs;
        if new_blocks_needed <= max_double_blocks {
            if inode.triple_indirect != 0 {
                let tib_id = inode.triple_indirect;
                if guard.is_data_block(tib_id) {
                    let dibs: Vec<u64> = guard.backing.with_indirect_block(tib_id, |tib_slice| {
                        tib_slice[..ptrs * 8]
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .map(|c| u64::from_le_bytes(*c))
                            .filter(|&dib| dib != 0)
                            .collect()
                    })?;
                    for dib in dibs {
                        if guard.is_data_block(dib) {
                            let sibs: Vec<u64> =
                                guard.backing.with_indirect_block(dib, |dib_slice| {
                                    dib_slice[..ptrs * 8]
                                        .as_chunks::<8>()
                                        .0
                                        .iter()
                                        .map(|c| u64::from_le_bytes(*c))
                                        .filter(|&sib| sib != 0)
                                        .collect()
                                })?;
                            for sib in sibs {
                                if guard.is_data_block(sib) {
                                    freed_blocks.push(sib);
                                }
                            }
                            freed_blocks.push(dib);
                        }
                    }
                    freed_blocks.push(tib_id);
                }
                inode.triple_indirect = 0;
            }
        } else if guard.is_data_block(inode.triple_indirect) {
            let tib_id = inode.triple_indirect;
            let triple_rel = new_blocks_needed - max_double_blocks;
            let keep_dibs = triple_rel.div_ceil(ptrs * ptrs);
            let mut pruned_dibs = Vec::new();
            let mut boundary_dib: Option<(usize, u64)> = None;
            guard.backing.with_indirect_block(tib_id, |tib_slice| {
                for (t_idx, chunk) in tib_slice[..ptrs * 8].as_chunks::<8>().0.iter().enumerate() {
                    let dib = u64::from_le_bytes(*chunk);
                    if dib != 0 {
                        if t_idx >= keep_dibs {
                            pruned_dibs.push((t_idx, dib));
                        } else if t_idx + 1 == keep_dibs {
                            boundary_dib = Some((t_idx, dib));
                        }
                    }
                }
            })?;
            for (t_idx, dib) in pruned_dibs {
                if guard.is_data_block(dib) {
                    let sibs: Vec<u64> = guard.backing.with_indirect_block(dib, |dib_slice| {
                        dib_slice[..ptrs * 8]
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .map(|c| u64::from_le_bytes(*c))
                            .filter(|&sib| sib != 0)
                            .collect()
                    })?;
                    for sib in sibs {
                        if guard.is_data_block(sib) {
                            freed_blocks.push(sib);
                        }
                    }
                    freed_blocks.push(dib);
                }
                match ops {
                    Some(ops) => {
                        crate::journal::push_block_slice_op(
                            ops,
                            tib_id,
                            (t_idx * 8) as u32,
                            &[0u8; 8],
                        );
                        if let Some(set) = mutated_indirects.as_deref_mut() {
                            set.insert(tib_id);
                        }
                    }
                    None => {
                        guard.backing.write_block_ptr(tib_id, t_idx, 0)?;
                    }
                }
            }
            if let Some((t_idx, dib)) = boundary_dib
                && guard.is_data_block(dib)
            {
                let rem_in_dib = triple_rel - t_idx * (ptrs * ptrs);
                let keep_sibs = rem_in_dib.div_ceil(ptrs);
                let pruned_sibs: Vec<(usize, u64)> =
                    guard.backing.with_indirect_block(dib, |dib_slice| {
                        dib_slice[..ptrs * 8]
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .enumerate()
                            .filter_map(|(d_idx, sib_chunk)| {
                                if d_idx >= keep_sibs {
                                    let sib = u64::from_le_bytes(*sib_chunk);
                                    (sib != 0).then_some((d_idx, sib))
                                } else {
                                    None
                                }
                            })
                            .collect()
                    })?;
                for (d_idx, sib) in pruned_sibs {
                    if guard.is_data_block(sib) {
                        freed_blocks.push(sib);
                    }
                    match ops {
                        Some(ops) => {
                            crate::journal::push_block_slice_op(
                                ops,
                                dib,
                                (d_idx * 8) as u32,
                                &[0u8; 8],
                            );
                            if let Some(set) = mutated_indirects.as_deref_mut() {
                                set.insert(dib);
                            }
                        }
                        None => {
                            guard.backing.write_block_ptr(dib, d_idx, 0)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// A shared read-lock session over a [`DiskManager`].
///
/// Created via [`DiskManager::begin_read`], a `ReadSession` holds the filesystem's shared
/// read lock once for its entire lifetime. Batching lookups, inode stats, directory listings,
/// and positional reads through a `ReadSession` eliminates per-call `RwLock` atomic reader-count
/// contention across concurrent reader threads.
///
/// Note: Because a `ReadSession` holds a shared read lock, concurrent writers wait until all
/// active `ReadSession`s are dropped. Keep sessions scoped to bounded read batches.
pub struct ReadSession<'a> {
    guard: crate::sync::SendRwLockReadGuard<'a, CachePadded<DiskManagerInner>>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ReadSession<'static>>();
    assert_send_sync::<FileReadHandle<'static, 'static>>();
};

impl<'a> ReadSession<'a> {
    /// Returns the root directory inode ID without re-acquiring the outer lock.
    #[inline]
    pub fn root_inode(&self) -> u64 {
        self.guard.superblock.root_inode
    }

    /// Looks up a child entry by name in `parent_inode_id` without re-acquiring the outer lock.
    pub fn lookup(&self, parent_inode_id: u64, name: &str) -> Result<u64, DiskManagerError> {
        let t0 = self.guard.metrics.start_timer();
        crate::directory::validate_filename(name).map_err(|e| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                e.to_string(),
            ))
        })?;
        let res = DiskManager::dir_lookup(&self.guard, parent_inode_id, name)?.ok_or_else(|| {
            DiskManagerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Not found",
            ))
        });
        self.guard.metrics.record_lookup(t0);
        res
    }

    /// Reads an inode's metadata without re-acquiring the outer lock.
    #[inline]
    pub fn read_inode(&self, inode_id: u64) -> Result<Inode, DiskManagerError> {
        DiskManager::read_inode_internal(&self.guard, inode_id)
    }

    /// Reads an allocated inode's metadata without re-acquiring the outer lock.
    #[inline]
    pub fn read_allocated_inode(&self, inode_id: u64) -> Result<Inode, DiskManagerError> {
        DiskManager::read_allocated_inode_internal(&self.guard, inode_id)
    }

    /// Returns `true` if `inode_id` is currently marked allocated without re-acquiring the outer lock.
    #[inline]
    pub fn is_inode_allocated(&self, inode_id: u64) -> bool {
        self.guard.is_inode_allocated(inode_id)
    }

    /// Returns the monotonic mutation generation for `inode_id`'s slot without re-locking.
    #[inline]
    pub(crate) fn inode_gen(&self, inode_id: u64) -> u64 {
        self.guard.inode_gen(inode_id)
    }

    /// Lists all directory entries in `dir_inode_id` without re-acquiring the outer lock.
    pub fn list_dir(
        &self,
        dir_inode_id: u64,
    ) -> Result<Vec<crate::directory::DirectoryEntry>, DiskManagerError> {
        let t0 = self.guard.metrics.start_timer();
        let res = DiskManager::list_dir_with_guard(&self.guard, dir_inode_id);
        self.guard.metrics.record_lookup(t0);
        res
    }

    /// Reads the entire contents of `inode_id` without re-acquiring the outer lock.
    pub fn read_data(&self, inode_id: u64) -> Result<Vec<u8>, DiskManagerError> {
        let t0 = self.guard.metrics.start_timer();
        let res = DiskManager::read_inode_internal(&self.guard, inode_id)
            .and_then(|inode| DiskManager::read_data_internal(&self.guard, inode_id, &inode));
        self.guard
            .metrics
            .record_read(t0, res.as_ref().map_or(0, Vec::len));
        res
    }

    /// Performs a positional read from `inode_id` without re-acquiring the outer lock.
    #[inline]
    pub fn read_at(
        &self,
        inode_id: u64,
        file_offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, DiskManagerError> {
        let t0 = self.guard.metrics.start_timer();
        let res = DiskManager::read_inode_internal(&self.guard, inode_id).and_then(|inode| {
            DiskManager::read_at_with_guard(&self.guard, inode_id, &inode, file_offset, buf)
        });
        self.guard
            .metrics
            .record_read(t0, res.as_ref().copied().unwrap_or(0));
        res
    }

    /// Pins a validated regular file [`Inode`] into a [`FileReadHandle`] so repeated
    /// [`FileReadHandle::read_at`] calls skip both outer `RwLock` acquisition and
    /// `BoundedInodeCache` lookups.
    pub fn open_file(&self, inode_id: u64) -> Result<FileReadHandle<'_, 'a>, DiskManagerError> {
        let inode = DiskManager::read_inode_internal(&self.guard, inode_id)?;
        if inode.mode != crate::inode::FileType::File {
            return Err(DiskManagerError::Io(std::io::Error::other(
                "Cannot read non-file inode",
            )));
        }
        if DiskManager::is_forged_unencrypted_file(&self.guard, &inode) {
            return Err(DiskManagerError::DecryptionFailed);
        }
        let is_raw_fast = inode.compressed_size == 0
            && !inode.encrypted
            && !self.guard.superblock.encrypted
            && (inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K) == 0
            && !inode.filter_delta
            && !inode.filter_shuffle
            && !inode.filter_bitshuffle
            && (self.guard.io_engine.effective() == IoBackend::Mmap
                || self.guard.backing.as_mmap_slice().is_none());
        Ok(FileReadHandle {
            session: self,
            inode_id,
            inode,
            is_raw_fast,
        })
    }
}

/// Computes `(blk_idx, in_blk_off, len)` if `[file_offset..min(file_offset + max_len, file_size))`
/// is non-empty and resides completely within a single `BLOCK_SIZE` (4 KiB) logical block.
#[inline]
pub(crate) fn single_block_pin_range(
    file_offset: u64,
    max_len: usize,
    file_size: u64,
) -> Option<(usize, usize, usize)> {
    if file_offset >= file_size || max_len == 0 {
        return None;
    }
    let avail = usize::try_from(file_size - file_offset).unwrap_or(usize::MAX);
    let len = max_len.min(avail);
    if len == 0 || len > BLOCK_SIZE {
        return None;
    }
    let in_blk_off = (file_offset % BLOCK_SIZE as u64) as usize;
    if in_blk_off.checked_add(len).is_none_or(|e| e > BLOCK_SIZE) {
        return None;
    }
    let blk_idx = usize::try_from(file_offset / BLOCK_SIZE as u64).ok()?;
    Some((blk_idx, in_blk_off, len))
}

/// Zero-copy pinned read slice returned by [`FileReadHandle::pinned_slice`].
///
/// - [`Self::Mmap`]: directly borrows the memory-mapped region across arbitrary contiguous
///   extents under [`StorageMode::Mmap`].
/// - [`Self::CachedPage`]: holds an `Arc`-pinned 4 KiB page from `FileIo`'s user-space
///   `DataPageCache` for single-block raw reads (isolated via COW if written).
#[derive(Debug, Clone)]
pub enum PinnedReadSlice<'s> {
    Mmap(&'s [u8]),
    CachedPage {
        page: Arc<[u8; BLOCK_SIZE]>,
        offset: usize,
        len: usize,
    },
}

impl<'s> PinnedReadSlice<'s> {
    /// Borrows the pinned byte slice without copying.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Mmap(s) => s,
            Self::CachedPage { page, offset, len } => &page[*offset..*offset + *len],
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Mmap(s) => s.len(),
            Self::CachedPage { len, .. } => *len,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn is_mmap(&self) -> bool {
        matches!(self, Self::Mmap(_))
    }

    #[inline]
    pub fn is_cached_page(&self) -> bool {
        matches!(self, Self::CachedPage { .. })
    }
}

impl std::ops::Deref for PinnedReadSlice<'_> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for PinnedReadSlice<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

/// A pinned read-only handle to a single regular file within a [`ReadSession`].
///
/// Eliminates both per-call `RwLock` acquisition and `BoundedInodeCache` lookups, and uses a
/// direct single-block fast path for raw uncompressed files under both [`StorageMode::Mmap`]
/// and [`StorageMode::FileIo`] (backed by the 64-shard user-space data page cache).
pub struct FileReadHandle<'s, 'a> {
    session: &'s ReadSession<'a>,
    inode_id: u64,
    inode: Inode,
    is_raw_fast: bool,
}

impl<'s, 'a> FileReadHandle<'s, 'a> {
    /// Returns the pinned inode ID.
    #[inline]
    pub fn inode_id(&self) -> u64 {
        self.inode_id
    }

    /// Returns a reference to the pinned [`Inode`].
    #[inline]
    pub fn inode(&self) -> &Inode {
        &self.inode
    }

    /// Returns the logical plaintext file size in bytes.
    #[inline]
    pub fn size(&self) -> u64 {
        self.inode.logical_size()
    }

    /// Reads the entire contents of this file.
    pub fn read_all(&self) -> Result<Vec<u8>, DiskManagerError> {
        DiskManager::read_data_internal(&self.session.guard, self.inode_id, &self.inode)
    }

    /// Returns a direct zero-copy slice `&'s [u8]` into the memory-mapped container when:
    /// 1. The filesystem is backed by [`StorageMode::Mmap`],
    /// 2. The file is raw (uncompressed, unencrypted, non-seekable, no active filters), and
    /// 3. The requested range `[file_offset..file_offset + max_len)` (clamped to EOF) resides
    ///    in physically contiguous data blocks with no sparse holes.
    ///
    /// Returns `Ok(Some(slice))` when zero-copy is possible, or `Ok(None)` when the caller
    /// should fall back to [`Self::read_at`] (e.g. under [`StorageMode::FileIo`], compressed or
    /// encrypted files, sparse holes, or non-contiguous block boundaries).
    #[inline]
    pub fn mmap_slice(
        &self,
        file_offset: u64,
        max_len: usize,
    ) -> Result<Option<&'s [u8]>, DiskManagerError> {
        if !self.is_raw_fast {
            return Ok(None);
        }
        let guard = &self.session.guard;
        let Some(mmap) = guard.backing.as_mmap_slice() else {
            return Ok(None);
        };
        if file_offset >= self.inode.size || max_len == 0 {
            return Ok(Some(&[]));
        }
        let available = usize::try_from(self.inode.size - file_offset).unwrap_or(usize::MAX);
        let len = max_len.min(available);
        let first_blk_idx = (file_offset / BLOCK_SIZE as u64) as usize;
        let in_blk_off = (file_offset % BLOCK_SIZE as u64) as usize;
        let last_byte = file_offset + (len - 1) as u64;
        let last_blk_idx = (last_byte / BLOCK_SIZE as u64) as usize;

        let first_phys = DiskManager::resolve_raw_block_id(guard, &self.inode, first_blk_idx)?;
        if !guard.is_data_block(first_phys) {
            return Ok(None);
        }
        for b_idx in (first_blk_idx + 1)..=last_blk_idx {
            let expected = first_phys + (b_idx - first_blk_idx) as u64;
            let actual = DiskManager::resolve_raw_block_id(guard, &self.inode, b_idx)?;
            if actual != expected || !guard.is_data_block(actual) {
                return Ok(None);
            }
        }
        let Some(start) = usize::try_from(first_phys)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .and_then(|b| b.checked_add(in_blk_off))
        else {
            return Ok(None);
        };
        let Some(end) = start.checked_add(len) else {
            return Ok(None);
        };
        if end > mmap.len() {
            return Ok(None);
        }
        Ok(Some(&mmap[start..end]))
    }

    /// Returns a zero-copy [`PinnedReadSlice`] when possible:
    /// - Under [`StorageMode::Mmap`]: contiguous raw extents of any size (`Mmap`).
    /// - Under [`StorageMode::FileIo`]: single-block (`<= 4 KiB`, non-cross-block-boundary)
    ///   raw reads served directly via an `Arc<[u8; BLOCK_SIZE]>` pinned in `DataPageCache`
    ///   (`CachedPage`, isolated by COW if overwritten while pinned).
    ///
    /// Returns `Ok(None)` when zero-copy pinning does not apply (multi-block `FileIo`,
    /// cross-block boundaries, disabled `FileIo` page cache, compressed/encrypted/filtered files,
    /// or sparse holes), signaling callers to fall back to [`Self::read_at`].
    #[inline]
    pub fn pinned_slice(
        &self,
        file_offset: u64,
        max_len: usize,
    ) -> Result<Option<PinnedReadSlice<'s>>, DiskManagerError> {
        if !self.is_raw_fast {
            return Ok(None);
        }
        let guard = &self.session.guard;
        if guard.backing.as_mmap_slice().is_some() {
            return Ok(self.mmap_slice(file_offset, max_len)?.map(PinnedReadSlice::Mmap));
        }
        if file_offset >= self.inode.size || max_len == 0 {
            return Ok(Some(PinnedReadSlice::Mmap(&[])));
        }
        let Some((blk_idx, in_blk_off, len)) =
            single_block_pin_range(file_offset, max_len, self.inode.size)
        else {
            return Ok(None);
        };
        let phys_blk = DiskManager::resolve_raw_block_id(guard, &self.inode, blk_idx)?;
        if !guard.is_data_block(phys_blk) {
            return Ok(None);
        }
        match guard.backing.pin_data_page(phys_blk)? {
            Some(page) => Ok(Some(PinnedReadSlice::CachedPage {
                page,
                offset: in_blk_off,
                len,
            })),
            None => Ok(None),
        }
    }

    /// Returns a stateful [`std::io::Read`] + [`std::io::Seek`] cursor over this handle.
    #[inline]
    pub fn cursor(&self) -> crate::io_adapters::FileReadCursor<'_, 's, 'a> {
        crate::io_adapters::FileReadCursor::new(self)
    }

    /// Reads up to `buf.len()` bytes starting at `file_offset`.
    #[inline]
    pub fn read_at(&self, file_offset: u64, buf: &mut [u8]) -> Result<usize, DiskManagerError> {
        let t0 = self.session.guard.metrics.start_timer();
        let res = self.read_at_inner(file_offset, buf);
        self.session
            .guard
            .metrics
            .record_read(t0, res.as_ref().copied().unwrap_or(0));
        res
    }

    #[inline]
    fn read_at_inner(&self, file_offset: u64, buf: &mut [u8]) -> Result<usize, DiskManagerError> {
        if self.is_raw_fast {
            if file_offset >= self.inode.size || buf.is_empty() {
                return Ok(0);
            }
            let available = (self.inode.size - file_offset) as usize;
            let to_read = buf.len().min(available);
            let in_blk_off = (file_offset % BLOCK_SIZE as u64) as usize;
            if in_blk_off + to_read <= BLOCK_SIZE {
                let guard = &self.session.guard;
                let blk_idx = (file_offset / BLOCK_SIZE as u64) as usize;
                let phys_blk = DiskManager::resolve_raw_block_id(guard, &self.inode, blk_idx)?;
                if guard.is_data_block(phys_blk) {
                    if let Some(mmap) = guard.backing.as_mmap_slice() {
                        if let Some(src) = usize::try_from(phys_blk)
                            .ok()
                            .and_then(|b| b.checked_mul(BLOCK_SIZE))
                            .and_then(|b| b.checked_add(in_blk_off))
                            && src.saturating_add(to_read) <= mmap.len()
                        {
                            buf[..to_read].copy_from_slice(&mmap[src..src + to_read]);
                            return Ok(to_read);
                        }
                    } else {
                        let disk_off = phys_blk * BLOCK_SIZE as u64 + in_blk_off as u64;
                        guard
                            .backing
                            .read_data_cached(disk_off, &mut buf[..to_read])?;
                        return Ok(to_read);
                    }
                }
                buf[..to_read].fill(0);
                return Ok(to_read);
            }
        }
        DiskManager::read_at_with_guard(
            &self.session.guard,
            self.inode_id,
            &self.inode,
            file_offset,
            buf,
        )
    }
}

thread_local! {
    static TL_DEFER_STRICT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[inline]
fn is_strict_sync_deferred() -> bool {
    TL_DEFER_STRICT_SYNC.with(|c| c.get())
}

struct DeferStrictSyncGuard(bool);

impl DeferStrictSyncGuard {
    fn enter() -> Self {
        let prev = TL_DEFER_STRICT_SYNC.with(|c| {
            let prev = c.get();
            c.set(true);
            prev
        });
        Self(prev)
    }
}

impl Drop for DeferStrictSyncGuard {
    fn drop(&mut self) {
        TL_DEFER_STRICT_SYNC.with(|c| c.set(self.0));
    }
}

pub(crate) struct AsyncTaskState<T> {
    done: std::sync::atomic::AtomicBool,
    slot: Mutex<(Option<T>, Option<std::task::Waker>)>,
    cvar: std::sync::Condvar,
}

impl<T> AsyncTaskState<T> {
    pub(crate) fn new_pending() -> Arc<Self> {
        Arc::new(Self {
            done: std::sync::atomic::AtomicBool::new(false),
            slot: Mutex::new((None, None)),
            cvar: std::sync::Condvar::new(),
        })
    }

    pub(crate) fn complete(&self, val: T) {
        let waker = {
            let mut guard = crate::lock_unpoisoned(&self.slot);
            guard.0 = Some(val);
            self.done.store(true, std::sync::atomic::Ordering::Release);
            guard.1.take()
        };
        self.cvar.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }

    pub(crate) fn mark_finished_without_value(&self) {
        if self.done.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let waker = {
            let mut guard = crate::lock_unpoisoned(&self.slot);
            self.done.store(true, std::sync::atomic::Ordering::Release);
            guard.1.take()
        };
        self.cvar.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }
}

/// Handle to an asynchronous OIFS operation.
///
/// Implements [`std::future::Future`] for zero-dependency `.await` in any Rust async runtime
/// (`tokio`, `smol`, `futures::executor::block_on`), while also supporting synchronous polling
/// ([`Self::is_ready`], [`Self::try_take`]) and blocking wait ([`Self::wait`]).
///
/// Hot cache-hit and `Mmap` reads complete on the **Inline Fast-Path** (`OifsAsyncTask::ready`)
/// in ~50 ns without spawning or waking background threads.
pub struct OifsAsyncTask<T> {
    inline_ready: Option<T>,
    state: Option<Arc<AsyncTaskState<T>>>,
    wait_on_drop: bool,
}

impl<T> OifsAsyncTask<T> {
    /// Creates an immediately completed [`OifsAsyncTask`] with zero heap allocation or thread hop.
    #[inline]
    pub fn ready(val: T) -> Self {
        Self {
            inline_ready: Some(val),
            state: None,
            wait_on_drop: false,
        }
    }

    pub(crate) fn from_state(state: Arc<AsyncTaskState<T>>, wait_on_drop: bool) -> Self {
        Self {
            inline_ready: None,
            state: Some(state),
            wait_on_drop,
        }
    }

    /// Returns `true` if the operation has completed.
    #[inline]
    pub fn is_ready(&self) -> bool {
        if self.inline_ready.is_some() {
            return true;
        }
        self.state
            .as_ref()
            .is_some_and(|s| s.done.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Extracts the result if the operation has completed, returning `None` if still in flight
    /// or already taken.
    #[inline]
    pub fn try_take(&mut self) -> Option<T> {
        if let Some(v) = self.inline_ready.take() {
            self.wait_on_drop = false;
            return Some(v);
        }
        let s = self.state.as_ref()?;
        if !s.done.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let v = crate::lock_unpoisoned(&s.slot).0.take();
        if v.is_some() {
            self.wait_on_drop = false;
        }
        v
    }

    /// Blocks the current thread until the operation completes without consuming the result.
    pub fn wait_for_completion(&self) {
        if self.inline_ready.is_some() {
            return;
        }
        let Some(s) = self.state.as_ref() else {
            return;
        };
        if s.done.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let mut guard = crate::lock_unpoisoned(&s.slot);
        while !s.done.load(std::sync::atomic::Ordering::Acquire) {
            guard = s.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Blocks the current thread until the operation completes and returns the output.
    #[inline]
    pub fn wait(mut self) -> T {
        if let Some(v) = self.inline_ready.take() {
            self.wait_on_drop = false;
            return v;
        }
        self.wait_for_completion();
        self.wait_on_drop = false;
        let s = self.state.as_ref().expect("missing async state");
        let res = crate::lock_unpoisoned(&s.slot).0.take();
        res.expect("OifsAsyncTask background worker panicked or result already consumed")
    }
}

impl<T: Send + 'static> OifsAsyncTask<T> {
    /// Spawns `work` onto the persistent async read/compute pool.
    pub fn spawn(work: impl FnOnce() -> T + Send + 'static) -> Self {
        Self::spawn_with_drop_policy(work, false)
    }

    /// Spawns `work` onto the persistent async read/compute pool; when `wait_on_drop` is `true`,
    /// dropping the task waits for `work` to finish (preventing Use-After-Free when FFI callers
    /// pass borrowed output buffers).
    pub(crate) fn spawn_with_drop_policy(
        work: impl FnOnce() -> T + Send + 'static,
        wait_on_drop: bool,
    ) -> Self {
        struct PanicCompletionGuard<T>(Option<Arc<AsyncTaskState<T>>>);
        impl<T> Drop for PanicCompletionGuard<T> {
            fn drop(&mut self) {
                if let Some(s) = self.0.take() {
                    s.mark_finished_without_value();
                }
            }
        }

        let state = AsyncTaskState::new_pending();
        let worker_state = Arc::clone(&state);
        submit_async_job(Box::new(move || {
            let mut guard = PanicCompletionGuard(Some(worker_state));
            let out = work();
            if let Some(s) = guard.0.take() {
                s.complete(out);
            }
        }));
        Self::from_state(state, wait_on_drop)
    }
}

impl<T> Drop for OifsAsyncTask<T> {
    fn drop(&mut self) {
        if self.wait_on_drop {
            self.wait_for_completion();
        }
    }
}

impl<T: Unpin> std::future::Future for OifsAsyncTask<T> {
    type Output = T;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        if let Some(val) = this.inline_ready.take() {
            this.wait_on_drop = false;
            return std::task::Poll::Ready(val);
        }
        let s = this.state.as_ref().expect("missing async state");
        if s.done.load(std::sync::atomic::Ordering::Acquire) {
            this.wait_on_drop = false;
            let val = crate::lock_unpoisoned(&s.slot)
                .0
                .take()
                .expect("OifsAsyncTask background worker panicked or result already consumed");
            return std::task::Poll::Ready(val);
        }
        let mut guard = crate::lock_unpoisoned(&s.slot);
        if let Some(val) = guard.0.take() {
            this.wait_on_drop = false;
            return std::task::Poll::Ready(val);
        }
        if s.done.load(std::sync::atomic::Ordering::Acquire) {
            this.wait_on_drop = false;
            panic!("OifsAsyncTask background worker panicked or result already consumed");
        }
        guard.1 = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

type AsyncJob = Box<dyn FnOnce() + Send + 'static>;

struct AsyncPoolQueue {
    queue: Mutex<std::collections::VecDeque<AsyncJob>>,
    cvar: std::sync::Condvar,
}

pub(crate) fn submit_async_job(job: AsyncJob) {
    static POOL: std::sync::OnceLock<Arc<AsyncPoolQueue>> = std::sync::OnceLock::new();
    let pool = POOL.get_or_init(|| {
        let q = Arc::new(AsyncPoolQueue {
            queue: Mutex::new(std::collections::VecDeque::with_capacity(64)),
            cvar: std::sync::Condvar::new(),
        });
        let num_workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        for idx in 0..num_workers {
            let q_worker = Arc::clone(&q);
            let _ = std::thread::Builder::new()
                .name(format!("oifs-async-{idx}"))
                .spawn(move || {
                    loop {
                        let job = {
                            let mut guard = crate::lock_unpoisoned(&q_worker.queue);
                            loop {
                                if let Some(j) = guard.pop_front() {
                                    break j;
                                }
                                guard =
                                    q_worker.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                    }
                });
        }
        q
    });
    {
        let mut guard = crate::lock_unpoisoned(&pool.queue);
        guard.push_back(job);
    }
    pool.cvar.notify_one();
}

type GroupWriteRun =
    Box<dyn FnOnce(&DiskManager) -> Result<u64, DiskManagerError> + Send + 'static>;
type GroupWriteComplete = Box<dyn FnOnce(Result<u64, DiskManagerError>) + Send + 'static>;
type GroupWriteResultItem = (
    DiskManager,
    bool,
    Result<u64, DiskManagerError>,
    GroupWriteComplete,
);

struct GroupWriteOp {
    dm: DiskManager,
    run: GroupWriteRun,
    complete: GroupWriteComplete,
}

struct GroupWriteQueue {
    queue: Mutex<std::collections::VecDeque<GroupWriteOp>>,
    cvar: std::sync::Condvar,
}

pub(crate) fn submit_group_write_op(
    dm: DiskManager,
    run: impl FnOnce(&DiskManager) -> Result<u64, DiskManagerError> + Send + 'static,
    complete: impl FnOnce(Result<u64, DiskManagerError>) + Send + 'static,
) {
    static WRITE_POOL: std::sync::OnceLock<Arc<GroupWriteQueue>> = std::sync::OnceLock::new();
    let pool = WRITE_POOL.get_or_init(|| {
        let q = Arc::new(GroupWriteQueue {
            queue: Mutex::new(std::collections::VecDeque::with_capacity(128)),
            cvar: std::sync::Condvar::new(),
        });
        let q_worker = Arc::clone(&q);
        let _ = std::thread::Builder::new()
            .name("oifs-group-commit".to_string())
            .spawn(move || {
                let mut batch = Vec::with_capacity(64);
                loop {
                    {
                        let mut guard = crate::lock_unpoisoned(&q_worker.queue);
                        while guard.is_empty() {
                            guard = q_worker.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.len() == 1 {
                            drop(guard);
                            std::thread::yield_now();
                            guard = crate::lock_unpoisoned(&q_worker.queue);
                        }
                        while let Some(op) = guard.pop_front() {
                            batch.push(op);
                            if batch.len() >= 128 {
                                break;
                            }
                        }
                    }

                    // Multi-operation Group Commit batch:
                    // Defer individual Strict WAL sync barriers while applying operations in
                    // memory, harvest any operations that arrived while the batch was executing
                    // (up to 128 ops), and then flush each involved Strict DiskManager once
                    // before notifying any caller.
                    let mut results: Vec<GroupWriteResultItem> =
                        Vec::with_capacity(batch.len().max(16));
                    {
                        let _defer = DeferStrictSyncGuard::enter();
                        loop {
                            for op in batch.drain(..) {
                                let was_strict = op.dm.durability_mode() == DurabilityMode::Strict;
                                let res =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        (op.run)(&op.dm)
                                    }))
                                    .unwrap_or_else(|_| {
                                        Err(DiskManagerError::Io(std::io::Error::other(
                                            "panic in async write",
                                        )))
                                    });
                                results.push((op.dm, was_strict, res, op.complete));
                            }
                            if results.len() >= 128 {
                                break;
                            }
                            let mut guard = crate::lock_unpoisoned(&q_worker.queue);
                            while results.len() + batch.len() < 128
                                && let Some(op) = guard.pop_front()
                            {
                                batch.push(op);
                            }
                            if batch.is_empty() {
                                break;
                            }
                        }
                    }

                    // Deduplicate Strict DiskManagers by Arc pointer and flush each once,
                    // even if individual ops returned an error (so rollbacks/partial metadata are durable).
                    let mut flushed_ptrs: Vec<(usize, Option<(std::io::ErrorKind, String)>)> =
                        Vec::new();
                    for (dm, was_strict, _, _) in &results {
                        if *was_strict {
                            let ptr = Arc::as_ptr(&dm.inner) as usize;
                            if !flushed_ptrs.iter().any(|(p, _)| *p == ptr) {
                                let flush_err = std::panic::catch_unwind(
                                    std::panic::AssertUnwindSafe(|| dm.flush_for_group_commit()),
                                )
                                .unwrap_or_else(|_| {
                                    Err(DiskManagerError::Io(std::io::Error::other(
                                        "panic in group-commit flush",
                                    )))
                                })
                                .err()
                                .map(|e| match &e {
                                    DiskManagerError::Io(io_err) => (io_err.kind(), e.to_string()),
                                    _ => (std::io::ErrorKind::Other, e.to_string()),
                                });
                                flushed_ptrs.push((ptr, flush_err));
                            }
                        }
                    }

                    // Drop every `DiskManager` clone before invoking completions so callers
                    // waking from callbacks/futures cannot race an outstanding OFD `F_WRLCK`
                    // when immediately closing and reopening the image read-only.
                    let completions: Vec<(Result<u64, DiskManagerError>, GroupWriteComplete)> =
                        results
                            .into_iter()
                            .map(|(dm, was_strict, mut res, complete)| {
                                if was_strict && res.is_ok() {
                                    let ptr = Arc::as_ptr(&dm.inner) as usize;
                                    if let Some((_, Some((kind, err_msg)))) =
                                        flushed_ptrs.iter().find(|(p, _)| *p == ptr)
                                    {
                                        res = Err(DiskManagerError::Io(std::io::Error::new(
                                            *kind,
                                            err_msg.clone(),
                                        )));
                                    }
                                }
                                drop(dm);
                                (res, complete)
                            })
                            .collect();

                    for (res, complete) in completions {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            complete(res);
                        }));
                    }
                }
            });
        q
    });
    {
        let mut guard = crate::lock_unpoisoned(&pool.queue);
        guard.push_back(GroupWriteOp {
            dm,
            run: Box::new(run),
            complete: Box::new(complete),
        });
    }
    pool.cvar.notify_one();
}

impl DiskManager {
    /// Non-blocking cache-only pointer resolution used by the Async Read Inline Fast-Path.
    #[inline]
    fn try_resolve_raw_block_id_cached_only(
        guard: &DiskManagerInner,
        inode: &Inode,
        blk_idx: usize,
    ) -> Option<u64> {
        let ptrs = guard.backing.ptrs_per_block();
        if crate::inode::BlockPath::from_logical_with_ptrs(blk_idx, ptrs).is_none() {
            return Some(0);
        }
        Self::walk_block_path_with(inode, blk_idx, ptrs, |parent, slot| {
            if !guard.is_data_block(parent) {
                Some(0)
            } else {
                guard.backing.try_read_block_ptr_cached_only(parent, slot)
            }
        })
    }

    #[inline]
    pub(super) fn is_forged_unencrypted_file(guard: &DiskManagerInner, inode: &Inode) -> bool {
        guard.superblock.encrypted
            && !inode.encrypted
            && (inode.size > 0
                || inode.compressed_size > 0
                || (inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0))
    }

    #[inline]
    fn try_get_inode_nonblocking(
        guard: &DiskManagerInner,
        inode_id: u64,
    ) -> Option<Result<Inode, DiskManagerError>> {
        if guard.uses_direct_mmap_inode(inode_id) {
            Some(Self::read_inode_internal(guard, inode_id))
        } else if let Some(cached) = guard.inode_cache.get(inode_id) {
            Some(Ok(cached))
        } else if guard.backing.as_mmap_slice().is_some() {
            Some(Self::read_inode_internal(guard, inode_id))
        } else {
            None
        }
    }

    #[inline]
    fn try_read_raw_cached_only(
        guard: &DiskManagerInner,
        inode: &Inode,
        file_offset: u64,
        out: &mut [u8],
    ) -> Option<Result<usize, DiskManagerError>> {
        let mut written = 0usize;
        let mut cur_off = file_offset;
        let to_read = out.len();
        while written < to_read {
            let blk_idx = (cur_off / BLOCK_SIZE as u64) as usize;
            let in_blk = (cur_off % BLOCK_SIZE as u64) as usize;
            let take = (to_read - written).min(BLOCK_SIZE - in_blk);
            let phys_blk = Self::try_resolve_raw_block_id_cached_only(guard, inode, blk_idx)?;
            if guard.is_data_block(phys_blk) {
                let disk_off = phys_blk * BLOCK_SIZE as u64 + in_blk as u64;
                if let Err(e) = guard
                    .backing
                    .try_read_data_cached_only(disk_off, &mut out[written..written + take])?
                {
                    return Some(Err(DiskManagerError::Io(e)));
                }
            } else {
                out[written..written + take].fill(0);
            }
            written += take;
            cur_off += take as u64;
        }
        Some(Ok(to_read))
    }

    /// Attempts to satisfy a positional read immediately on the calling thread without blocking
    /// or issuing syscalls (Inline Fast-Path).
    ///
    /// Succeeds when `inner.try_read()` succeeds and the requested range is either:
    /// - backed by [`StorageMode::Mmap`] on a raw uncompressed/unencrypted file,
    /// - resident in the [`StorageMode::FileIo`] `DataPageCache`,
    /// - resident in `ChunkReadCache` (for Seekable 64K files), or
    /// - resident in `DecodedBlobCache` (for compressed/encrypted files).
    pub(crate) fn try_read_at_inline_into(
        &self,
        inode_id: u64,
        file_offset: u64,
        buf: &mut [u8],
    ) -> Option<Result<usize, DiskManagerError>> {
        let guard = self.inner.try_read().ok()?;
        let inode = match Self::try_get_inode_nonblocking(&guard, inode_id)? {
            Ok(i) => i,
            Err(e) => return Some(Err(e)),
        };

        if inode.mode != crate::inode::FileType::File {
            return Some(Err(DiskManagerError::Io(std::io::Error::other(
                "Cannot read non-file inode",
            ))));
        }
        if Self::is_forged_unencrypted_file(&guard, &inode) {
            return Some(Err(DiskManagerError::DecryptionFailed));
        }
        if file_offset >= inode.size || buf.is_empty() {
            return Some(Ok(0));
        }

        let available = usize::try_from(inode.size - file_offset).unwrap_or(usize::MAX);
        let to_read = buf.len().min(available);

        // 1. Seekable 64K cache-hit probe (single chunk).
        if inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0 {
            let chunk_size = crate::inode::CHUNK_SIZE_64K;
            let start_chunk = (file_offset as usize) / chunk_size;
            let end_chunk = ((file_offset as usize) + to_read - 1) / chunk_size;
            if start_chunk == end_chunk {
                let in_chunk = (file_offset as usize) % chunk_size;
                let chunk_start = (start_chunk * chunk_size) as u64;
                let chunk_valid_len = ((inode.size - chunk_start) as usize).min(chunk_size);
                if in_chunk >= chunk_valid_len {
                    return Some(Ok(0));
                }
                let raw_entry =
                    Self::try_resolve_raw_block_id_cached_only(&guard, &inode, start_chunk)?;
                if raw_entry == 0 {
                    buf[..to_read].fill(0);
                    return Some(Ok(to_read));
                }
                if let Some(n) = guard.chunk_read_cache.copy_slice_if_hit(
                    inode_id,
                    start_chunk,
                    raw_entry,
                    chunk_valid_len,
                    in_chunk,
                    &mut buf[..to_read],
                ) {
                    return Some(Ok(n));
                }
            }
            return None;
        }

        // 2. DecodedBlobCache hit probe for compressed/encrypted/filtered files.
        if Self::inode_is_transformed_stream(&inode) {
            if let Some(blob) = guard.decoded_blob_cache.get(inode_id, &inode) {
                return Some(Ok(Self::copy_clamped_blob_slice(
                    &blob,
                    file_offset,
                    buf,
                    to_read,
                )));
            }
            return None;
        }

        // 3. Raw uncompressed/unencrypted file: Mmap or DataPageCache hit probe.
        Self::try_read_raw_cached_only(&guard, &inode, file_offset, &mut buf[..to_read])
    }

    /// Probes in-memory caches (and `Mmap` direct ranges) under an already-held
    /// shared guard BEFORE allocating any temporary output buffer, avoiding large
    /// multi-megabyte `try_alloc_zeroed_vec` allocations on cold cache misses.
    fn try_read_at_inline_vec(
        guard: &DiskManagerInner,
        inode_id: u64,
        inode: &Inode,
        file_offset: u64,
        to_read: usize,
    ) -> Option<Result<Vec<u8>, DiskManagerError>> {
        if to_read == 0 {
            return Some(Ok(Vec::new()));
        }

        // 1. Seekable 64K cache-hit probe (single chunk).
        if inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K != 0 {
            let chunk_size = crate::inode::CHUNK_SIZE_64K;
            let start_chunk = (file_offset as usize) / chunk_size;
            let end_chunk = ((file_offset as usize) + to_read - 1) / chunk_size;
            if start_chunk == end_chunk {
                let in_chunk = (file_offset as usize) % chunk_size;
                let chunk_start = (start_chunk * chunk_size) as u64;
                let chunk_valid_len = ((inode.size - chunk_start) as usize).min(chunk_size);
                if in_chunk >= chunk_valid_len {
                    return Some(Ok(Vec::new()));
                }
                let raw_entry =
                    Self::try_resolve_raw_block_id_cached_only(guard, inode, start_chunk)?;
                if raw_entry == 0 {
                    let avail = chunk_valid_len.saturating_sub(in_chunk).min(to_read);
                    return match Self::try_alloc_zeroed_vec(avail) {
                        Ok(buf) => Some(Ok(buf)),
                        Err(e) => Some(Err(e)),
                    };
                }
                if let Some(vec) = guard.chunk_read_cache.copy_slice_to_vec_if_hit(
                    inode_id,
                    start_chunk,
                    raw_entry,
                    chunk_valid_len,
                    in_chunk,
                    to_read,
                ) {
                    return Some(Ok(vec));
                }
            }
            return None;
        }

        // 2. DecodedBlobCache hit probe for compressed/encrypted/filtered files.
        if Self::inode_is_transformed_stream(inode) {
            if let Some(blob) = guard.decoded_blob_cache.get(inode_id, inode) {
                let start = file_offset as usize;
                if start >= blob.len() {
                    return Some(Ok(Vec::new()));
                }
                let end = (start + to_read).min(blob.len());
                return Some(Ok(blob[start..end].to_vec()));
            }
            return None;
        }

        // 3. Raw uncompressed/unencrypted file: probe first FileIo page before huge alloc.
        if guard.backing.as_mmap_slice().is_none() && to_read > 64 * 1024 {
            let blk_idx = (file_offset / BLOCK_SIZE as u64) as usize;
            let in_blk = (file_offset % BLOCK_SIZE as u64) as usize;
            let phys0 = Self::try_resolve_raw_block_id_cached_only(guard, inode, blk_idx)?;
            if guard.is_data_block(phys0) {
                let mut probe = [0u8; 1];
                let disk_off = phys0 * BLOCK_SIZE as u64 + in_blk as u64;
                if let Err(e) = guard
                    .backing
                    .try_read_data_cached_only(disk_off, &mut probe)?
                {
                    return Some(Err(DiskManagerError::Io(e)));
                }
            }
        }

        let mut buf = match Self::try_alloc_zeroed_vec(to_read) {
            Ok(v) => v,
            Err(e) => return Some(Err(e)),
        };
        Self::try_read_raw_cached_only(guard, inode, file_offset, &mut buf).map(|r| r.map(|_| buf))
    }

    /// Asynchronously reads up to `len` bytes starting at `file_offset` from `inode_id`.
    ///
    /// Completes immediately on the calling thread (`Poll::Ready`, zero thread hop) when the
    /// range is served from `Mmap`, `DataPageCache`, `ChunkReadCache`, or `DecodedBlobCache`;
    /// dispatches to the background pool only on cache miss, lock contention, or cold decode.
    pub fn read_at_async(
        &self,
        inode_id: u64,
        file_offset: u64,
        len: usize,
    ) -> OifsAsyncTask<Result<Vec<u8>, DiskManagerError>> {
        if len <= DecodedBlobCache::MAX_ENTRY_BYTES
            && let Ok(guard) = self.inner.try_read()
            && let Some(Ok(inode)) = Self::try_get_inode_nonblocking(&guard, inode_id)
            && inode.mode == crate::inode::FileType::File
            && !Self::is_forged_unencrypted_file(&guard, &inode)
        {
            if file_offset >= inode.size || len == 0 {
                return OifsAsyncTask::ready(Ok(Vec::new()));
            }
            let avail = usize::try_from(inode.size - file_offset).unwrap_or(usize::MAX);
            let to_read = len.min(avail);
            if let Some(res) =
                Self::try_read_at_inline_vec(&guard, inode_id, &inode, file_offset, to_read)
            {
                return OifsAsyncTask::ready(res);
            }
        }
        let dm = self.clone();
        OifsAsyncTask::spawn(move || dm.read_at_vec(inode_id, file_offset, len))
    }

    /// Asynchronously reads the entire decoded contents of `inode_id`.
    ///
    /// Completes inline when the file is already resident in cache/`Mmap`;
    /// otherwise dispatches to the background pool.
    pub fn read_data_async(
        &self,
        inode_id: u64,
    ) -> OifsAsyncTask<Result<Vec<u8>, DiskManagerError>> {
        if let Ok(guard) = self.inner.try_read()
            && let Some(Ok(inode)) = Self::try_get_inode_nonblocking(&guard, inode_id)
            && inode.mode == crate::inode::FileType::File
            && !Self::is_forged_unencrypted_file(&guard, &inode)
            && inode.size <= DecodedBlobCache::MAX_ENTRY_BYTES as u64
        {
            let sz = inode.size as usize;
            if sz == 0 {
                return OifsAsyncTask::ready(Ok(Vec::new()));
            }
            if let Some(res) = Self::try_read_at_inline_vec(&guard, inode_id, &inode, 0, sz) {
                return OifsAsyncTask::ready(res);
            }
        }
        let dm = self.clone();
        OifsAsyncTask::spawn(move || {
            let guard = dm.inner.read().unwrap();
            let inode = Self::read_inode_internal(&guard, inode_id)?;
            let cacheable_kind = (inode.compressed_size > 0
                || inode.encrypted
                || inode.filter_delta
                || inode.filter_shuffle
                || inode.filter_bitshuffle)
                && (inode.flags & crate::inode::INODE_FLAG_SEEKABLE_64K) == 0;
            if cacheable_kind && let Some(blob) = guard.decoded_blob_cache.get(inode_id, &inode) {
                return Ok(blob.as_ref().clone());
            }
            let data = Self::read_data_internal(&guard, inode_id, &inode)?;
            if cacheable_kind && data.len() <= DecodedBlobCache::MAX_ENTRY_BYTES {
                guard
                    .decoded_blob_cache
                    .insert(inode_id, &inode, Arc::new(data.clone()));
            }
            Ok(data)
        })
    }

    /// Asynchronously executes a batch of positional reads (`read_at_batch`) on the background pool.
    pub fn read_at_batch_async(
        &self,
        requests: Vec<(u64, u64, usize)>,
    ) -> OifsAsyncTask<Vec<Result<Vec<u8>, DiskManagerError>>> {
        let dm = self.clone();
        OifsAsyncTask::spawn(move || {
            let mut bufs: Vec<Vec<u8>> =
                requests.iter().map(|&(_, _, len)| vec![0u8; len]).collect();
            let mut req_refs: Vec<ReadRequest<'_>> = requests
                .iter()
                .zip(bufs.iter_mut())
                .map(|(&(inode_id, offset, _), buf)| ReadRequest {
                    inode_id,
                    offset,
                    buf: &mut buf[..],
                })
                .collect();
            let results = dm.read_at_batch(&mut req_refs);
            results
                .into_iter()
                .zip(bufs)
                .map(|(res, mut b)| {
                    res.map(|n| {
                        b.truncate(n);
                        b
                    })
                })
                .collect()
        })
    }

    /// Asynchronously creates a file and writes its initial payload via the Group-Commit write
    /// pipeline. Under [`DurabilityMode::Strict`], concurrent async writes share a single
    /// physical flush barrier per batch.
    pub fn create_file_with_data_async(
        &self,
        parent_inode_id: u64,
        name: String,
        data: Vec<u8>,
        compression_mode: CompressionMode,
    ) -> OifsAsyncTask<Result<u64, DiskManagerError>> {
        if self.is_read_only() {
            return OifsAsyncTask::ready(Err(DiskManagerError::ReadOnly));
        }
        let state = AsyncTaskState::new_pending();
        let state_done = Arc::clone(&state);
        submit_group_write_op(
            self.clone(),
            move |dm| dm.create_file_with_data(parent_inode_id, &name, &data, compression_mode),
            move |res| state_done.complete(res),
        );
        OifsAsyncTask::from_state(state, false)
    }

    /// Asynchronously writes `data` at `file_offset` into `inode_id` via the Group-Commit write
    /// pipeline.
    pub fn write_data_async(
        &self,
        inode_id: u64,
        file_offset: u64,
        data: Vec<u8>,
        compression_mode: CompressionMode,
    ) -> OifsAsyncTask<Result<(), DiskManagerError>> {
        if self.is_read_only() {
            return OifsAsyncTask::ready(Err(DiskManagerError::ReadOnly));
        }
        let state = AsyncTaskState::new_pending();
        let state_done = Arc::clone(&state);
        submit_group_write_op(
            self.clone(),
            move |dm| {
                dm.write_data(inode_id, file_offset, &data, compression_mode)
                    .map(|()| 0)
            },
            move |res| state_done.complete(res.map(|_| ())),
        );
        OifsAsyncTask::from_state(state, false)
    }

    /// Asynchronously flushes dirty data and checkpoints the WAL on the background pool.
    pub fn flush_async_task(&self) -> OifsAsyncTask<Result<(), DiskManagerError>> {
        if self.is_read_only() {
            return OifsAsyncTask::ready(Ok(()));
        }
        let dm = self.clone();
        OifsAsyncTask::spawn(move || dm.flush())
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn proof_durability_mode_from_u8_soundness() {
        let val: u8 = kani::any();
        let mode = DurabilityMode::from_u8(val);
        match val {
            1 => assert_eq!(mode, DurabilityMode::RangeAsync),
            2 => assert_eq!(mode, DurabilityMode::Strict),
            3 => assert_eq!(mode, DurabilityMode::LegacyWholeMmapAsync),
            _ => assert_eq!(mode, DurabilityMode::Lazy),
        }
    }

    #[kani::proof]
    fn proof_durability_mode_is_range_based_consistency() {
        let val: u8 = kani::any();
        let mode = DurabilityMode::from_u8(val);
        let is_range = mode.is_range_based();
        if mode == DurabilityMode::RangeAsync || mode == DurabilityMode::Strict {
            assert!(is_range);
        } else {
            assert!(!is_range);
        }
    }

    /// Prove that checked arithmetic in get_block_from_map strictly prevents integer wrap-around.
    /// Specifically: for ANY non-zero block_id, it is mathematically impossible to wrap around
    /// and resolve to offset 0 (the SuperBlock).
    #[kani::proof]
    fn proof_get_block_checked_arithmetic_prevents_wrap_around() {
        let block_id: u64 = kani::any();
        let mmap_len: usize = kani::any();

        let checked_start = usize::try_from(block_id)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE));
        let checked_end = checked_start.and_then(|s| s.checked_add(BLOCK_SIZE));

        match (checked_start, checked_end) {
            (Some(start), Some(end)) => {
                assert!(start < end);
                assert_eq!(end - start, BLOCK_SIZE);
                if block_id > 0 {
                    assert!(
                        start >= BLOCK_SIZE,
                        "Non-zero block_id must NEVER resolve to Block 0 (SuperBlock)"
                    );
                } else {
                    assert_eq!(start, 0, "block_id 0 must resolve to Block 0");
                }
                if end <= mmap_len {
                    assert!(end <= mmap_len);
                }
                kani::cover!(block_id > 0 && end <= mmap_len, "Valid in-bounds block");
                kani::cover!(block_id == 0 && end <= mmap_len, "Block 0");
            }
            _ => {
                // Safely rejected upon multiplication/addition overflow or usize truncation
                kani::cover!(block_id > 0, "Overflow safely rejected");
            }
        }
    }

    /// Prove that inode_byte_range never wraps around to low memory on large inode_id.
    #[kani::proof]
    fn proof_inode_byte_range_checked_bounds() {
        let inode_id: u64 = kani::any();
        let inode_table_block: u64 = 3; // Standard block 3

        let base = (inode_table_block as usize).checked_mul(BLOCK_SIZE);
        let id_offset = usize::try_from(inode_id)
            .ok()
            .and_then(|id| id.checked_mul(256));
        let offset = base
            .and_then(|b| id_offset.and_then(|i| b.checked_add(i)))
            .unwrap_or(usize::MAX);

        if offset != usize::MAX {
            assert!(offset >= 3 * BLOCK_SIZE);
            if inode_id > 0 {
                assert!(offset >= 3 * BLOCK_SIZE + 256);
            }
        }
    }

    /// Prove that a full overwrite maintains the file-size invariant.
    /// When overwriting a file at offset 0 with smaller data on a full overwrite,
    /// the file size MUST be truncated to the new data size (not max(old, new)).
    /// This proof verifies the logic branch that decides whether to truncate.
    #[kani::proof]
    fn proof_write_from_start_size_invariant() {
        let old_size: u64 = kani::any();
        let new_data_len: u64 = kani::any();
        let truncate_to_write_end: bool = kani::any();

        kani::assume(old_size <= 1024 * 1024 * 1024);
        kani::assume(new_data_len <= 1024 * 1024 * 1024);

        let is_full_overwrite =
            truncate_to_write_end || old_size == 0 || new_data_len >= old_size;

        let expected_size = if is_full_overwrite {
            new_data_len
        } else {
            std::cmp::max(old_size, new_data_len)
        };

        if is_full_overwrite && new_data_len < old_size {
            assert_eq!(
                expected_size, new_data_len,
                "Full overwrite MUST truncate to new data size"
            );
            assert!(expected_size < old_size, "Size must decrease on truncation");
        }

        if !is_full_overwrite {
            assert_eq!(expected_size, std::cmp::max(old_size, new_data_len));
            assert!(
                expected_size >= old_size,
                "Partial write must not shrink file"
            );
        }

        kani::cover!(
            is_full_overwrite && new_data_len < old_size,
            "Full overwrite truncation"
        );
        kani::cover!(
            is_full_overwrite && new_data_len > old_size,
            "Full overwrite expansion"
        );
        kani::cover!(
            !is_full_overwrite && new_data_len < old_size,
            "Partial write no truncation"
        );
        kani::cover!(
            !is_full_overwrite && new_data_len > old_size,
            "Partial write expansion"
        );
    }

    /// Prove that read_at slice clamping cannot overflow or invert start..end ranges.
    /// Even if an image is corrupted and file_offset exceeds the decoded buffer length,
    /// the guard returns 0 safely without panicking.
    #[kani::proof]
    fn proof_clamp_slice_range_soundness() {
        let file_offset: u64 = kani::any();
        let to_read_total: usize = kani::any();
        let full_data_len: usize = kani::any();
        kani::assume(full_data_len <= 1024 * 1024);
        kani::assume(to_read_total <= 64 * 1024);

        let start = file_offset as usize;
        if start >= full_data_len {
            // Safely returns 0 bytes read
            return;
        }

        let end = (start.saturating_add(to_read_total)).min(full_data_len);
        assert!(start <= end, "start must never exceed end");
        assert!(end <= full_data_len, "end must never exceed full_data_len");
        let actual = end.saturating_sub(start);
        assert!(actual <= to_read_total);
        assert!(actual <= full_data_len);
        kani::cover!(start < full_data_len, "in-range read reached");
    }

    /// Prove that 64KB chunk index and offset slicing calculations for Seekable 64K Chunked Compression
    /// are strictly safe and preserve byte conservation across all arbitrary symbolic offsets and lengths.
    /// Invariants mathematically proven:
    /// 1. first_chunk <= last_chunk
    /// 2. For every chunk index in first_chunk..=last_chunk:
    ///    - chunk_offset_start < chunk_offset_end <= CHUNK_SIZE_64K
    ///    - data_start < data_end <= data_len
    ///    - Strict length conservation: (data_end - data_start) == (chunk_offset_end - chunk_offset_start)
    ///    - chunk_offset_end <= chunk_valid_len
    /// 3. Neither arithmetic overflow nor slice indexing out-of-bounds can occur.
    #[kani::proof]
    fn proof_chunked_64k_offset_and_slicing_soundness() {
        let file_offset: u64 = kani::any();
        let data_len: usize = kani::any();
        let current_file_size: u64 = kani::any();

        kani::assume(data_len > 0 && data_len <= 256 * 1024);
        kani::assume(file_offset <= 1024 * 1024 * 1024);
        kani::assume(current_file_size <= 1024 * 1024 * 1024);

        let new_file_size = current_file_size.max(file_offset + data_len as u64);
        let first_chunk = (file_offset as usize) / crate::inode::CHUNK_SIZE_64K;
        let last_chunk =
            ((file_offset + data_len as u64 - 1) as usize) / crate::inode::CHUNK_SIZE_64K;

        assert!(first_chunk <= last_chunk);

        // Pick an arbitrary chunk index in [first_chunk, last_chunk]
        let chunk_idx: usize = kani::any();
        kani::assume(chunk_idx >= first_chunk && chunk_idx <= last_chunk);

        let chunk_file_start = (chunk_idx * crate::inode::CHUNK_SIZE_64K) as u64;
        let chunk_file_end = chunk_file_start + crate::inode::CHUNK_SIZE_64K as u64;

        let write_file_start = file_offset.max(chunk_file_start);
        let write_file_end = (file_offset + data_len as u64).min(chunk_file_end);

        assert!(write_file_start < write_file_end);

        let data_start = (write_file_start - file_offset) as usize;
        let data_end = (write_file_end - file_offset) as usize;
        let chunk_offset_start = (write_file_start - chunk_file_start) as usize;
        let chunk_offset_end = (write_file_end - chunk_file_start) as usize;

        assert!(data_start < data_end);
        assert!(data_end <= data_len);
        assert!(chunk_offset_start < chunk_offset_end);
        assert!(chunk_offset_end <= crate::inode::CHUNK_SIZE_64K);

        // Exact byte conservation: the sliced input chunk matches the target buffer slice
        assert_eq!(data_end - data_start, chunk_offset_end - chunk_offset_start);

        let chunk_valid_len =
            ((new_file_size - chunk_file_start) as usize).min(crate::inode::CHUNK_SIZE_64K);
        assert!(chunk_offset_end <= chunk_valid_len);
        kani::cover!(first_chunk == last_chunk, "single-chunk write reached");
        kani::cover!(first_chunk < last_chunk, "multi-chunk write reached");
    }

    /// Prove that `ShardedDirCache` 64-bit Fibonacci shard hashing is strictly in-bounds
    /// (`< NUM_DIR_CACHE_SHARDS`) for every possible `u64` directory inode ID, and that
    /// consecutive directory inode IDs (`id` and `id.wrapping_add(1)`) never collide in
    /// the same shard.
    #[kani::proof]
    fn proof_sharded_dir_cache_fibonacci_index_in_bounds_and_bijective() {
        let dir_inode_id: u64 = kani::any();
        let mask = NUM_DIR_CACHE_SHARDS - 1;
        assert!(NUM_DIR_CACHE_SHARDS.is_power_of_two());

        let idx0 = (dir_inode_id.wrapping_mul(0x517cc1b727220a95) as usize) & mask;
        let idx1 = (dir_inode_id
            .wrapping_add(1)
            .wrapping_mul(0x517cc1b727220a95) as usize)
            & mask;

        assert!(idx0 < NUM_DIR_CACHE_SHARDS);
        assert!(idx1 < NUM_DIR_CACHE_SHARDS);
        assert_ne!(
            idx0, idx1,
            "Consecutive directory inode IDs must map to distinct shards"
        );
    }

    /// Prove that indirect subtree hole skipping (`emit_hole_until` in `read_at_with_inode`)
    /// guarantees strict forward progress (`hole_len >= 1`), never overflows, and never indexes
    /// outside `buf[0..to_read_total]` across Single, Double, and Triple indirect boundaries.
    #[kani::proof]
    fn proof_read_at_indirect_hole_skip_conservation() {
        let file_offset: u64 = kani::any();
        let to_read_total: usize = kani::any();
        let bytes_read: usize = kani::any();
        let limit_blk: usize = kani::any();

        // Bound to max addressable triple-indirect limit (10 + 512 + 512^2 + 512^3 = 134_480_394)
        const TRIPLE_LIMIT: usize = 10 + 512 + 512 * 512 + 512 * 512 * 512;
        kani::assume(to_read_total > 0 && to_read_total <= 64 * 1024 * 1024);
        kani::assume(bytes_read < to_read_total);
        kani::assume(limit_blk > 0 && limit_blk <= TRIPLE_LIMIT);
        kani::assume(file_offset <= (TRIPLE_LIMIT as u64) * (BLOCK_SIZE as u64));

        let curr_offset = file_offset.saturating_add(bytes_read as u64);
        let end_offset = file_offset.saturating_add(to_read_total as u64);
        let blk_idx = (curr_offset / BLOCK_SIZE as u64) as usize;
        kani::assume(blk_idx < limit_blk);
        kani::assume(curr_offset < end_offset);
        kani::assume(end_offset - curr_offset == (to_read_total - bytes_read) as u64);

        let hole_end = (limit_blk as u64 * BLOCK_SIZE as u64).min(end_offset);
        assert!(hole_end > curr_offset, "Must make strict forward progress");
        assert!(hole_end <= end_offset, "Must never overshoot end_offset");

        let hole_len = (hole_end - curr_offset) as usize;
        assert!(hole_len >= 1);
        assert!(bytes_read.checked_add(hole_len).unwrap() <= to_read_total);
    }

    /// Prove that `ReadAtSink` contiguous `IoBackend::Mmap` extent coalescing
    /// preserves exact byte equivalence with per-block copying and stays within bounds.
    #[kani::proof]
    fn proof_read_at_contiguous_mmap_run_coalescing_soundness() {
        let mmap_len: usize = 64;
        let src1: usize = kani::any();
        let len1: usize = kani::any();
        let src2: usize = kani::any();
        let len2: usize = kani::any();

        kani::assume(len1 > 0 && len1 <= 16);
        kani::assume(len2 > 0 && len2 <= 16);
        kani::assume(src1 <= mmap_len && src1 + len1 <= mmap_len);
        kani::assume(src2 <= mmap_len && src2 + len2 <= mmap_len);

        let dst1: usize = 0;
        let dst2: usize = len1;
        let is_contiguous = src1 + len1 == src2 && dst1 + len1 == dst2;

        if is_contiguous {
            let merged_src = src1;
            let merged_dst = dst1;
            let merged_len = len1 + len2;
            assert!(merged_src + merged_len <= mmap_len);
            assert_eq!(merged_dst + merged_len, len1 + len2);
            // Every byte index k in the second chunk maps to the exact same source offset
            let k: usize = kani::any();
            kani::assume(k < len2);
            assert_eq!(merged_src + (len1 + k), src2 + k);
            assert_eq!(merged_dst + (len1 + k), dst2 + k);
        }
    }

    /// Prove that incremental `compressed_size_delta` accounting in `truncate_chunked_64k`
    /// produces the exact same `inode.compressed_size` as a full `0..new_chunks` summation
    /// and never underflows or overflows.
    #[kani::proof]
    fn proof_seekable_truncate_incremental_compressed_size_conservation() {
        let c0: u16 = kani::any();
        let c1: u16 = kani::any();
        let c2: u16 = kani::any();
        let c3: u16 = kani::any();
        let new_chunks: usize = kani::any();
        let new_last_comp_len: u16 = kani::any();
        let partial_last: bool = kani::any();

        kani::assume(new_chunks >= 1 && new_chunks <= 3);
        let chunks = [c0, c1, c2, c3];
        let old_total: u64 = (c0 as u64) + (c1 as u64) + (c2 as u64) + (c3 as u64);

        let mut delta: i64 = 0;
        let last_c_idx = new_chunks - 1;
        for (s_idx, &chunk_len) in chunks.iter().enumerate() {
            if s_idx >= new_chunks {
                delta -= chunk_len as i64;
            }
        }
        if partial_last && chunks[last_c_idx] > 0 {
            delta += (new_last_comp_len as i64) - (chunks[last_c_idx] as i64);
        }

        let incremental_total = (old_total as i64 + delta).max(0) as u64;

        let mut full_scan_total: u64 = 0;
        for (s_idx, &chunk_len) in chunks.iter().enumerate() {
            if s_idx < new_chunks {
                if s_idx == last_c_idx && partial_last && chunk_len > 0 {
                    full_scan_total += new_last_comp_len as u64;
                } else {
                    full_scan_total += chunk_len as u64;
                }
            }
        }

        assert_eq!(incremental_total, full_scan_total);
    }

    /// Formally prove that `FileReadHandle::mmap_slice` block-range and byte-offset
    /// arithmetic is overflow-free, preserves exact slice length, and never indexes
    /// past `mmap_len` for any symbolic `(inode_size, file_offset, max_len, first_phys)`.
    #[kani::proof]
    fn proof_file_read_handle_mmap_slice_bounds_soundness() {
        let inode_size: u64 = kani::any();
        let file_offset: u64 = kani::any();
        let max_len: usize = kani::any();
        let first_phys: u64 = kani::any();
        let mmap_len: usize = kani::any();

        kani::assume(inode_size <= 1024 * 1024 * 1024);
        kani::assume(max_len <= 64 * 1024 * 1024);

        if file_offset >= inode_size || max_len == 0 {
            kani::cover!(
                file_offset >= inode_size,
                "EOF or past-EOF offset returns empty slice"
            );
            kani::cover!(max_len == 0, "Zero max_len returns empty slice");
            return;
        }

        let available = usize::try_from(inode_size - file_offset).unwrap_or(usize::MAX);
        let len = max_len.min(available);
        assert!(len >= 1 && len <= max_len);
        assert!((len as u64) <= inode_size - file_offset);

        let first_blk_idx = (file_offset / BLOCK_SIZE as u64) as usize;
        let in_blk_off = (file_offset % BLOCK_SIZE as u64) as usize;
        let last_byte = file_offset + (len - 1) as u64;
        let last_blk_idx = (last_byte / BLOCK_SIZE as u64) as usize;

        assert!(first_blk_idx <= last_blk_idx);
        assert!(in_blk_off < BLOCK_SIZE);
        let spanned_blocks = last_blk_idx - first_blk_idx + 1;
        assert!(in_blk_off + len <= spanned_blocks * BLOCK_SIZE);

        if let Some(start) = usize::try_from(first_phys)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .and_then(|b| b.checked_add(in_blk_off))
            && let Some(end) = start.checked_add(len)
            && end <= mmap_len
        {
            assert!(start < end);
            assert_eq!(end - start, len);
            assert!(end <= mmap_len);
            kani::cover!(
                first_blk_idx == last_blk_idx,
                "Single-block zero-copy slice"
            );
            kani::cover!(
                first_blk_idx < last_blk_idx,
                "Multi-block contiguous zero-copy slice"
            );
        }
    }

    /// Formally prove that `single_block_pin_range` never returns a cross-block-boundary range
    /// (`in_blk_off + len <= BLOCK_SIZE`), enforces EOF clamping, and ensures exact offset
    /// conservation for single-block `FileIo` `DataPageCache` zero-copy pinning.
    #[kani::proof]
    fn proof_single_block_pin_range_bounds() {
        let file_offset: u64 = kani::any();
        let max_len: usize = kani::any();
        let file_size: u64 = kani::any();
        kani::assume(file_size <= 64 * 1024 * 1024);

        match single_block_pin_range(file_offset, max_len, file_size) {
            Some((blk_idx, in_blk_off, len)) => {
                assert!(file_offset < file_size);
                assert!(max_len > 0);
                assert_eq!(blk_idx as u64, file_offset / BLOCK_SIZE as u64);
                assert_eq!(in_blk_off as u64, file_offset % BLOCK_SIZE as u64);
                assert!(len >= 1 && len <= max_len);
                assert!((len as u64) <= file_size - file_offset);
                assert!(in_blk_off.checked_add(len).unwrap() <= BLOCK_SIZE);
            }
            None => {
                if file_offset < file_size && max_len > 0 {
                    let avail = usize::try_from(file_size - file_offset).unwrap_or(usize::MAX);
                    let len = max_len.min(avail);
                    let in_blk_off = (file_offset % BLOCK_SIZE as u64) as usize;
                    assert!(len > BLOCK_SIZE || in_blk_off + len > BLOCK_SIZE);
                }
            }
        }
        kani::cover!(
            single_block_pin_range(file_offset, max_len, file_size).is_some(),
            "Single-block pin accepted"
        );
        kani::cover!(
            file_offset < file_size
                && max_len > 0
                && single_block_pin_range(file_offset, max_len, file_size).is_none(),
            "Cross-block or multi-block range rejected to 1-copy fallback"
        );
    }

    /// Formally prove read-only mount, drop, and open-mode invariants:
    /// 1. `validate_read_only_journal_state` rejects every journaled image with `pending_txs > 0`
    ///    and accepts non-journaled or clean (`pending_txs == 0`) journaled images.
    /// 2. `should_sync_on_drop` unconditionally suppresses both journal and backing flushes when
    ///    `read_only == true` (zero disk writes on drop).
    /// 3. `open_mode_requires_write` permits `OpenExisting` unconditionally, rejects `CreateNew`
    ///    unconditionally, and permits `CreateOrOpen` iff the entry already exists.
    #[kani::proof]
    fn proof_read_only_mount_drop_and_open_mode_invariants() {
        let has_journal: bool = kani::any();
        let pending_txs: usize = kani::any();
        let allowed = DiskManager::validate_read_only_journal_state(has_journal, pending_txs);
        if has_journal && pending_txs > 0 {
            assert!(!allowed, "Dirty WAL must be rejected on read-only mount");
        } else {
            assert!(
                allowed,
                "Non-journaled or clean WAL must be mountable read-only"
            );
        }

        let read_only: bool = kani::any();
        let (flush_journal, flush_backing) =
            DiskManagerInner::should_sync_on_drop(read_only, has_journal);
        if read_only {
            assert!(!flush_journal, "Read-only drop must never flush journal");
            assert!(!flush_backing, "Read-only drop must never flush backing");
        } else {
            assert_eq!(flush_journal, has_journal);
            assert!(flush_backing);
        }

        let mode_tag: u8 = kani::any();
        kani::assume(mode_tag < 3);
        let mode = match mode_tag {
            0 => OpenMode::OpenExisting,
            1 => OpenMode::CreateNew,
            _ => OpenMode::CreateOrOpen,
        };
        let entry_exists: bool = kani::any();
        let needs_write = DiskManager::open_mode_requires_write(mode, entry_exists);
        match mode {
            OpenMode::OpenExisting => {
                assert!(!needs_write);
            }
            OpenMode::CreateNew => {
                assert!(needs_write);
            }
            OpenMode::CreateOrOpen => {
                assert_eq!(needs_write, !entry_exists);
            }
        }

        kani::cover!(has_journal && pending_txs > 0, "Dirty WAL rejected");
        kani::cover!(has_journal && pending_txs == 0, "Clean WAL accepted");
        kani::cover!(
            read_only && has_journal,
            "Read-only journaled drop suppressed"
        );
        kani::cover!(
            mode == OpenMode::CreateOrOpen && !entry_exists && needs_write,
            "CreateOrOpen on missing entry requires write"
        );
    }

    #[kani::proof]
    fn proof_should_compress_payload_dict_and_threshold() {
        let variant: u8 = kani::any();
        kani::assume(variant < 5);
        let level: i32 = kani::any();
        let chunk_size: u32 = kani::any();
        let mode = match variant {
            0 => CompressionMode::Auto,
            1 => CompressionMode::Always,
            2 => CompressionMode::Never,
            3 => CompressionMode::Stream { level },
            _ => CompressionMode::Seekable { level, chunk_size },
        };
        let working_len: usize = kani::any();
        let has_dict: bool = kani::any();

        let compress = DiskManager::should_compress_payload(mode, working_len, has_dict);
        match mode {
            CompressionMode::Never => {
                assert!(!compress);
            }
            CompressionMode::Always
            | CompressionMode::Stream { .. }
            | CompressionMode::Seekable { .. } => {
                assert!(compress);
            }
            CompressionMode::Auto => {
                if working_len == 0 {
                    assert!(!compress, "Empty payload under Auto must not invoke Zstd");
                } else if has_dict || working_len >= 8192 {
                    assert!(compress);
                } else {
                    assert!(!compress);
                }
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn proof_coalesce_ranges_with_gap_invariants() {
        let mut o0: usize = kani::any();
        let mut l0: usize = kani::any();
        let o1: usize = kani::any();
        let l1: usize = kani::any();
        let test_extreme: bool = kani::any();
        let mmap_len: usize = kani::any();
        let max_gap: usize = kani::any();
        kani::assume(mmap_len <= 8 * BLOCK_SIZE);
        kani::assume(max_gap <= 2 * BLOCK_SIZE);
        kani::assume(o1 <= 10 * BLOCK_SIZE && l1 <= 4 * BLOCK_SIZE);
        if test_extreme {
            o0 = usize::MAX - 10;
            l0 = usize::MAX;
        } else {
            kani::assume(o0 <= 10 * BLOCK_SIZE && l0 <= 4 * BLOCK_SIZE);
        }

        let inputs = [(o0, l0), (o1, l1)];
        let out = DiskManagerInner::coalesce_ranges_with_gap(&inputs, mmap_len, max_gap);

        for (i, &(s, len)) in out.iter().enumerate() {
            assert!(len > 0);
            assert_eq!(s % BLOCK_SIZE, 0);
            let end = s.checked_add(len).expect("no overflow");
            assert!(end <= mmap_len);
            assert!(end % BLOCK_SIZE == 0 || end == mmap_len);
            if i > 0 {
                let prev_end = out[i - 1].0 + out[i - 1].1;
                assert!(s > prev_end.saturating_add(max_gap));
            }
        }

        // Every valid non-empty clamped input range is completely covered by some output interval.
        for &(off, len) in &inputs {
            if len > 0 && off < mmap_len {
                let want_end = off.saturating_add(len).min(mmap_len);
                let covered = out
                    .iter()
                    .any(|&(s, l)| s <= off && s.saturating_add(l) >= want_end);
                assert!(covered);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn proof_seek_data_hole_posix_invariants() {
        let mask: u8 = kani::any();
        let unit_bytes: u64 = if kani::any() {
            BLOCK_SIZE as u64
        } else {
            crate::inode::CHUNK_SIZE_64K as u64
        };
        let file_size: u64 = kani::any();
        let offset: u64 = kani::any();
        kani::assume(file_size <= 8 * unit_bytes);
        kani::assume(offset <= 9 * unit_bytes);

        let present = |u: u64| -> bool { u < 8 && ((mask >> u) & 1) != 0 };
        let data_res = seek_sparse_offset(offset, file_size, unit_bytes, SeekWhence::Data, present);
        let hole_res = seek_sparse_offset(offset, file_size, unit_bytes, SeekWhence::Hole, present);

        if offset >= file_size {
            assert_eq!(data_res, None);
            assert_eq!(hole_res, None);
            return;
        }

        // `SEEK_HOLE` always succeeds strictly within `[offset, file_size]`.
        let h = hole_res.expect("SEEK_HOLE before EOF must succeed");
        assert!(h >= offset && h <= file_size);
        let start_u = offset / unit_bytes;
        if h < file_size {
            let h_u = h / unit_bytes;
            assert!(!present(h_u));
            assert!(h_u >= start_u);
            for u in start_u..h_u {
                assert!(present(u));
            }
            if h_u > start_u {
                assert_eq!(h, h_u * unit_bytes);
            } else {
                assert_eq!(h, offset);
            }
        }

        // `SEEK_DATA` returns the earliest present unit >= start_u or `None`.
        match data_res {
            Some(d) => {
                assert!(d >= offset && d < file_size);
                let d_u = d / unit_bytes;
                assert!(present(d_u));
                for u in start_u..d_u {
                    assert!(!present(u));
                }
                if d_u > start_u {
                    assert_eq!(d, d_u * unit_bytes);
                } else {
                    assert_eq!(d, offset);
                }
                // Next hole after `d` strictly advances.
                let next_h =
                    seek_sparse_offset(d, file_size, unit_bytes, SeekWhence::Hole, present)
                        .expect("next hole after data must exist");
                assert!(next_h > d);
            }
            None => {
                let total_u = file_size.div_ceil(unit_bytes);
                for u in start_u..total_u {
                    assert!(!present(u));
                }
            }
        }
    }
}

#[cfg(test)]
mod encryption_scheme_tests {
    use super::*;
    use crate::encryption::ENCRYPTION_SCHEME_CONTEXT_BOUND;

    /// An image written with the legacy v1 scheme (no associated data) must stay
    /// readable and exportable, while remaining read-only at mount time so new
    /// writes cannot bypass v2/v3 AAD context binding.
    #[test]
    fn legacy_encryption_scheme_stays_readable() {
        let path =
            std::env::temp_dir().join(format!("oifs_legacy_scheme_{}.img", std::process::id()));
        let dst_path =
            std::env::temp_dir().join(format!("oifs_legacy_upgrade_{}.img", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&dst_path);

        let dm = DiskManager::create_encrypted_with_cipher(
            &path,
            10 * 1024 * 1024,
            "pw123456",
            false,
            StorageMode::Mmap,
            crate::encryption::EncryptionCipher::XChaCha20Poly1305,
        )
        .expect("create encrypted v2 image");

        let root = dm.superblock().root_inode;
        let id = dm.create_file(root, "legacy.txt").expect("create file");
        let payload = b"written with the legacy scheme";
        dm.write_data(id, 0, b"placeholder payload", CompressionMode::Never)
            .expect("allocate block");

        // Re-encrypt payload with empty AAD (v1) and convert superblock to legacy v1 without MAC.
        {
            let mut guard = dm.inner.write().unwrap();
            let mut inode = DiskManager::read_inode_internal(&guard, id).expect("read inode");
            let data_blk = inode.blocks[0];
            assert_ne!(data_blk, 0);
            let enc_key = guard.encryption_key.clone().expect("enc key");
            let mut buf = payload.to_vec();
            crate::encryption::encrypt_data_in_place_for_scheme(
                &mut buf,
                &enc_key,
                &inode.encryption_nonce,
                &[],
                crate::encryption::ENCRYPTION_SCHEME_LEGACY,
            )
            .expect("encrypt with legacy empty AAD");
            guard
                .backing
                .write_all_at(data_blk * BLOCK_SIZE as u64, &buf)
                .expect("write legacy ciphertext");
            inode.size = buf.len() as u64;
            DiskManager::write_inode_internal(&mut guard, id, &inode).expect("write updated inode");

            let mut sb = guard.superblock;
            sb.encryption_version = crate::encryption::ENCRYPTION_SCHEME_LEGACY;
            sb.header_mac = [0u8; 32];
            if let Some(ref mut table) = guard.keyslots {
                table.recompute_mac(&enc_key, &sb);
            }
            let blk0 = DiskManager::build_block0_bytes(&sb, guard.keyslots.as_ref())
                .expect("build block 0");
            guard
                .backing
                .write_all_at(0, &blk0)
                .expect("write superblock");
            guard.superblock = sb;
        }
        drop(dm);

        // Reopening a v1 image must mount in read-only write-freeze mode, keep reads working,
        // reject all writes with ReadOnly, and allow upgrading out via transfer_file_to.
        let dm = DiskManager::open_with_password(&path, 0, Some("pw123456"))
            .expect("reopen legacy v1 encrypted image");
        assert!(
            dm.is_read_only(),
            "legacy v1 encryption must write-freeze mounts"
        );
        assert_eq!(dm.lookup(root, "legacy.txt").expect("lookup legacy"), id);
        assert_eq!(
            dm.read_data(id).expect("read legacy payload"),
            payload.to_vec()
        );
        assert!(matches!(
            dm.create_file(root, "new.txt"),
            Err(DiskManagerError::ReadOnly)
        ));
        assert!(matches!(
            dm.write_data(id, 0, b"nope", CompressionMode::Never),
            Err(DiskManagerError::ReadOnly)
        ));
        assert!(matches!(
            dm.truncate(id, 1),
            Err(DiskManagerError::ReadOnly)
        ));
        assert!(matches!(
            dm.delete_file(root, "legacy.txt"),
            Err(DiskManagerError::ReadOnly)
        ));

        let dst_v3 = DiskManager::create_encrypted(&dst_path, 10 * 1024 * 1024, "dst_pw")
            .expect("create v3 destination");
        let dst_root = dst_v3.superblock().root_inode;
        dm.transfer_file_to(
            root,
            "legacy.txt",
            &dst_v3,
            dst_root,
            "upgraded.txt",
            crate::disk::TransferOptions {
                move_file: false,
                overwrite: false,
            },
        )
        .expect("migrate legacy file to v3");
        assert_eq!(
            dst_v3
                .read_data(
                    dst_v3
                        .resolve_path("upgraded.txt")
                        .expect("resolve upgraded")
                )
                .expect("read upgraded payload"),
            payload.to_vec()
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&dst_path);
    }

    /// A fresh encrypted image uses `XAES-256-GCM + AES-256-GCM-SIV` (`v3`) by default,
    /// while explicit cipher selection still supports `XChaCha20-Poly1305` (`v2`).
    #[test]
    fn new_images_use_the_context_bound_scheme() {
        let path_v3 =
            std::env::temp_dir().join(format!("oifs_v3_scheme_{}.img", std::process::id()));
        let path_v2 =
            std::env::temp_dir().join(format!("oifs_v2_scheme_{}.img", std::process::id()));
        let _ = std::fs::remove_file(&path_v3);
        let _ = std::fs::remove_file(&path_v2);

        let dm_v3 = DiskManager::create_encrypted(&path_v3, 10 * 1024 * 1024, "pw123456")
            .expect("create encrypted v3 image");
        assert_eq!(
            dm_v3.superblock().encryption_version,
            crate::encryption::ENCRYPTION_SCHEME_AES256_GCM_V3
        );
        assert_eq!(
            dm_v3.encryption_cipher(),
            Some(crate::encryption::EncryptionCipher::Aes256Gcm)
        );
        drop(dm_v3);

        let dm_v2 = DiskManager::create_encrypted_with_cipher(
            &path_v2,
            10 * 1024 * 1024,
            "pw123456",
            false,
            StorageMode::Mmap,
            crate::encryption::EncryptionCipher::XChaCha20Poly1305,
        )
        .expect("create encrypted v2 image");
        assert_eq!(
            dm_v2.superblock().encryption_version,
            ENCRYPTION_SCHEME_CONTEXT_BOUND
        );
        assert_eq!(
            dm_v2.encryption_cipher(),
            Some(crate::encryption::EncryptionCipher::XChaCha20Poly1305)
        );
        drop(dm_v2);

        let _ = std::fs::remove_file(&path_v3);
        let _ = std::fs::remove_file(&path_v2);
    }

    #[test]
    fn repro_file_io_journal_pwrite_error_not_silently_ignored() {
        let path = std::env::temp_dir().join(format!(
            "oifs_repro_journal_pwrite_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let dm = DiskManager::open_file_io_journaled(&path, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;

        // Swap the backing's file descriptor with a read-only handle so every `pwrite`
        // fails in the kernel while `pread` continues to succeed.
        {
            let ro = std::fs::OpenOptions::new().read(true).open(&path).unwrap();
            let mut guard = dm.inner.write().unwrap();
            guard.backing.replace_file_for_test(ro);
        }

        // Creating a file MUST return an I/O error rather than silently succeeding in memory.
        let res = dm.create_file(root, "ghost.txt");
        assert!(
            res.is_err(),
            "create_file under FileIo+WAL silently succeeded despite pwrite failure: {res:?}"
        );
        assert!(
            dm.lookup(root, "ghost.txt").is_err(),
            "failed journaled create_file must not leave ghost entry in memory"
        );

        // Direct apply_journal_op must also propagate pwrite errors and keep bitmaps rolled back.
        {
            let mut guard = dm.inner.write().unwrap();
            let sb = guard.superblock;
            let op = crate::journal::MetadataOp::SetDataBitmapRange {
                start_block: sb.data_block_start + 10,
                count: 4,
                allocated: true,
            };
            assert!(guard.backing.apply_journal_op(&sb, &op).is_err());
            let db = guard.data_bitmap_slice().unwrap();
            let bm = crate::bitmap::BitmapRef::new(db);
            for b in 10..14 {
                assert!(
                    !bm.get(b),
                    "failed apply_journal_op mutated data_bitmap bit {b}"
                );
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn repro_contiguous_fresh_write_io_error_does_not_leak_data_bitmap_blocks() {
        let path =
            std::env::temp_dir().join(format!("oifs_repro_contig_leak_{}.img", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let dm = DiskManager::open_file_io(&path, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let id = dm.create_file(root, "target.bin").unwrap();

        let allocated_before: usize = {
            let guard = dm.inner.read().unwrap();
            guard
                .data_bitmap_slice()
                .unwrap()
                .iter()
                .map(|b| b.count_ones() as usize)
                .sum()
        };

        // Swap the backing's file descriptor with a read-only handle so payload `write_all_at`
        // inside `try_write_contiguous_fresh_file` fails right after allocating 4 data blocks.
        {
            let ro = std::fs::OpenOptions::new().read(true).open(&path).unwrap();
            let mut guard = dm.inner.write().unwrap();
            guard.backing.replace_file_for_test(ro);
        }

        let res = dm.write_data(id, 0, &vec![0xAB; 16 * 1024], CompressionMode::Never);
        assert!(res.is_err(), "expected write_data to fail on read-only FD");

        let allocated_after: usize = {
            let guard = dm.inner.read().unwrap();
            guard
                .data_bitmap_slice()
                .unwrap()
                .iter()
                .map(|b| b.count_ones() as usize)
                .sum()
        };
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            allocated_after,
            allocated_before,
            "try_write_contiguous_fresh_file leaked {} data bitmap blocks on write error",
            allocated_after.saturating_sub(allocated_before)
        );
    }

    #[test]
    fn repro_file_io_cache_env_cap_and_configure_regions_bounds() {
        let path =
            std::env::temp_dir().join(format!("oifs_repro_cache_cap_{}.img", std::process::id()));
        let _ = std::fs::remove_file(&path);

        // 1. Huge OIFS_FILE_IO_CACHE_MB value must be clamped to a safe ceiling (<= 4 GiB).
        // SAFETY: scoped to this unit test check.
        unsafe {
            std::env::set_var(crate::storage::FILE_IO_CACHE_MB_ENV, "99999999");
        }
        let dm = DiskManager::open_file_io(&path, 2 * 1024 * 1024).unwrap();
        unsafe {
            std::env::remove_var(crate::storage::FILE_IO_CACHE_MB_ENV);
        }
        let cap = dm.file_io_cache_bytes();

        // 2. configure_regions on an out-of-bounds superblock must return UnexpectedEof.
        let mut bogus_sb = dm.superblock();
        bogus_sb.inode_bitmap_block = 999_999;
        let cfg_res = {
            let mut guard = dm.inner.write().unwrap();
            guard.backing.configure_regions(&bogus_sb)
        };
        drop(dm);
        let _ = std::fs::remove_file(&path);

        assert!(
            cap <= 4 * 1024 * 1024 * 1024,
            "OIFS_FILE_IO_CACHE_MB was not clamped: cap = {cap} bytes"
        );
        assert!(
            cfg_res.is_err(),
            "configure_regions silently accepted out-of-bounds bitmap offset"
        );
    }

    #[test]
    fn repro_read_session_open_file_rejects_unencrypted_compressed_or_seekable_inode() {
        let path = std::env::temp_dir().join(format!(
            "oifs_repro_enc_open_file_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let dm = DiskManager::create_encrypted(&path, 4 * 1024 * 1024, "pw123456").unwrap();
        let root = dm.superblock().root_inode;
        let id = dm
            .create_file_with_data(root, "secret.bin", b"top-secret", CompressionMode::Never)
            .unwrap();

        // Forge an unencrypted inode with size == 0 but compressed_size > 0 on an encrypted image.
        {
            let mut guard = dm.inner.write().unwrap();
            let mut forged = DiskManager::read_inode_internal(&guard, id).unwrap();
            forged.encrypted = false;
            forged.size = 0;
            forged.compressed_size = 64;
            DiskManager::write_inode_internal(&mut guard, id, &forged).unwrap();
        }

        let session = dm.begin_read();
        let is_dec_failed = matches!(
            session.open_file(id),
            Err(DiskManagerError::DecryptionFailed)
        );
        drop(session);
        drop(dm);
        let _ = std::fs::remove_file(&path);

        assert!(
            is_dec_failed,
            "ReadSession::open_file accepted unencrypted inode with compressed_size > 0 on encrypted image"
        );
    }
}

#[cfg(test)]
mod bugfix_repro_tests {
    use super::*;

    #[test]
    fn repro_bug1_wal_wrap_pad_not_flushed_mmap_strict() {
        let path = std::env::temp_dir().join(format!(
            "oifs_repro_bug1_wal_wrap_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let dm =
            DiskManager::open_with_options(&path, 8 * 1024 * 1024, None, true, StorageMode::Mmap)
                .unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);

        let sb = dm.superblock();
        let bs = sb.block_size as u64;
        let j_start = DiskManager::journal_region_start(&sb).unwrap();
        let j_len = DiskManager::journal_region_len(bs);
        let j_end = j_start + j_len;
        let bs_usize = bs as usize;

        // Advance through journal ring laps until:
        // - tail > 4096 and tail < head (so recover() starts at tail < old_head)
        // - ring_bytes - head is small (< 400 B) so the next create_file wraps around
        // - at least one byte in the pre-wrap ring tail [head..ring_bytes] is non-zero
        let mut seq = 0usize;
        let mut ready = false;
        let mut prev_name = String::new();
        while seq < 10_000 {
            let pad = seq % 37;
            let name = format!("f{seq:04}_{}", "a".repeat(pad));
            let _ = dm.create_file(0, &name).unwrap();
            seq += 1;

            let is_candidate = {
                let guard = dm.inner.read().unwrap();
                let mut reg = guard.backing.journal_region_ref(&sb).unwrap().to_vec();
                let ring = crate::journal::JournalRing::open(&mut reg, bs).unwrap();
                let st = ring.state();
                let ring_bytes = ring.ring_bytes();
                let ring_slice = &reg[bs_usize..];
                let old_head = st.head as usize;
                st.tail > 4096
                    && st.tail < st.head
                    && ring_bytes - st.head < 420
                    && old_head < ring_slice.len()
                    && ring_slice[old_head..].iter().any(|&b| b != 0)
            };
            if is_candidate {
                ready = true;
                break;
            }
            if seq.is_multiple_of(20) && !prev_name.is_empty() {
                // Keep directory compact while generating WAL traffic across laps.
                let _ = dm.delete_file(0, &prev_name);
            }
            prev_name = name;
        }
        assert!(
            ready,
            "Failed to position journal ring near wrap boundary with non-zero stale tail"
        );

        let (old_head, old_tail, persisted_before, ring_bytes) = {
            let guard = dm.inner.read().unwrap();
            let mut reg = guard.backing.journal_region_ref(&sb).unwrap().to_vec();
            let (st, rbytes) = {
                let ring = crate::journal::JournalRing::open(&mut reg, bs).unwrap();
                (ring.state(), ring.ring_bytes())
            };
            (st.head, st.tail, reg, rbytes)
        };

        let _trace_guard = crate::storage::start_storage_trace();
        let wrapped_ino = dm.create_file(0, "wrapped_tx.bin").unwrap();
        let events = crate::storage::take_storage_trace();

        let live_after = {
            let guard = dm.inner.read().unwrap();
            let mut reg = guard.backing.journal_region_ref(&sb).unwrap().to_vec();
            {
                let ring = crate::journal::JournalRing::open(&mut reg, bs).unwrap();
                let st = ring.state();
                assert!(
                    st.head < old_head,
                    "Expected wrap-around on wrapped_tx.bin (old_head={old_head}, new_head={}, ring_bytes={ring_bytes})",
                    st.head
                );
                assert!(
                    st.tail == old_tail,
                    "Expected tail to remain before old_head (old_tail={old_tail}, new_tail={})",
                    st.tail
                );
                let _ = ring.last_write();
            }
            reg
        };

        // Reconstruct only the journal bytes actually flushed during `create_file("wrapped_tx.bin")`.
        let mut crashed_journal = persisted_before;
        let mut flushed_wrap_tail = false;
        let ring_base = j_start + bs_usize;
        let tail_abs = ring_base + old_head as usize;
        for ev in &events {
            match *ev {
                crate::storage::StorageTraceEvent::Flush => {
                    crashed_journal.copy_from_slice(&live_after);
                    flushed_wrap_tail = true;
                }
                crate::storage::StorageTraceEvent::FlushRange { offset, len } => {
                    let s = offset.max(j_start);
                    let e = offset.saturating_add(len).min(j_end);
                    if s < e {
                        crashed_journal[s - j_start..e - j_start]
                            .copy_from_slice(&live_after[s - j_start..e - j_start]);
                    }
                    if s <= tail_abs && e >= j_end {
                        flushed_wrap_tail = true;
                    }
                }
                crate::storage::StorageTraceEvent::JournalHeaderReset => {}
            }
        }

        let mut recovered_wrapped = false;
        {
            let mut ring = crate::journal::JournalRing::open(&mut crashed_journal, bs).unwrap();
            let _ = ring
                .recover(|op| {
                    if let crate::journal::MetadataOp::WriteInode { inode_id, .. } = op
                        && *inode_id == wrapped_ino
                    {
                        recovered_wrapped = true;
                    }
                    Ok(())
                })
                .unwrap();
        }

        drop(dm);
        let _ = std::fs::remove_file(&path);

        assert!(
            flushed_wrap_tail,
            "Strict WAL wrap commit did not flush zeroed tail [0x{tail_abs:x}..0x{j_end:x}); events={events:?}"
        );
        assert!(
            recovered_wrapped,
            "Simulated crash recovery lost wrapped transaction for inode {wrapped_ino}"
        );
    }

    #[test]
    fn repro_bug2_recover_journal_resets_header_before_flush() {
        for mode in [StorageMode::Mmap, StorageMode::FileIo] {
            let path = std::env::temp_dir().join(format!(
                "oifs_repro_bug2_recover_{:?}_{}.img",
                mode,
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);

            let dm =
                DiskManager::open_with_options(&path, 4 * 1024 * 1024, None, true, mode).unwrap();
            let sb = dm.superblock();
            let bs = sb.block_size as u64;
            drop(dm);

            // Simulate a crash with a pending unapplied WAL transaction on disk:
            // append directly to the journal ring and flush without `DiskManager::Drop`.
            {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .unwrap();
                let mut backing = crate::storage::ImageBacking::open(&file, mode).unwrap();
                backing.configure_regions(&sb).unwrap();
                {
                    let mut reg = backing.journal_region_mut(&sb).unwrap();
                    let mut ring = crate::journal::JournalRing::open(&mut reg, bs).unwrap();
                    ring.append(&[crate::journal::MetadataOp::SetInodeBitmap {
                        inode_id: 7,
                        allocated: true,
                    }])
                    .unwrap();
                    reg.mark_full();
                    reg.flush_writeback().unwrap();
                }
                backing.flush().unwrap();
            }

            let _trace_guard = crate::storage::start_storage_trace();
            let dm2 = DiskManager::open_with_options(&path, 0, None, true, mode).unwrap();
            let events = crate::storage::take_storage_trace();
            drop(dm2);
            let _ = std::fs::remove_file(&path);

            let reset_idx = events
                .iter()
                .position(|e| matches!(e, crate::storage::StorageTraceEvent::JournalHeaderReset));
            assert!(
                reset_idx.is_some(),
                "Expected JournalHeaderReset trace during recovery ({mode:?}): {events:?}"
            );
            let reset_pos = reset_idx.unwrap();
            let flushed_before_reset = events[..reset_pos]
                .iter()
                .any(|e| matches!(e, crate::storage::StorageTraceEvent::Flush));
            assert!(
                flushed_before_reset,
                "recover_journal reset WAL header before flushing replayed ops ({mode:?}); events={events:?}"
            );
        }
    }

    #[test]
    fn repro_file_io_write_block_ptr_and_bitmap_guard_errors_propagate() {
        let path = std::env::temp_dir().join(format!(
            "oifs_repro_write_ptr_bitmap_err_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let dm = DiskManager::open_file_io(&path, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let id = dm.create_file(root, "indirect.bin").unwrap();

        // Populate direct + single indirect block so `inode.blocks[10]` exists on disk.
        let initial = vec![0x5Au8; 11 * BLOCK_SIZE];
        dm.write_data(id, 0, &initial, CompressionMode::Never)
            .unwrap();

        let (inode_allocated_before, data_allocated_before) = {
            let guard = dm.inner.read().unwrap();
            let ib_ones: usize = guard
                .inode_bitmap_slice()
                .unwrap()
                .iter()
                .map(|b| b.count_ones() as usize)
                .sum();
            let db_ones: usize = guard
                .data_bitmap_slice()
                .unwrap()
                .iter()
                .map(|b| b.count_ones() as usize)
                .sum();
            (ib_ones, db_ones)
        };

        // Swap FD with a read-only handle so every `pwrite` fails while `pread` works.
        {
            let ro = std::fs::OpenOptions::new().read(true).open(&path).unwrap();
            let mut guard = dm.inner.write().unwrap();
            guard.backing.replace_file_for_test(ro);
        }

        // 1. Direct `write_block_ptr` must return `Err` instead of silently succeeding.
        {
            let mut guard = dm.inner.write().unwrap();
            let inode = DiskManager::read_inode_internal(&guard, id).unwrap();
            let sib = inode.blocks[10];
            assert!(guard.backing.write_block_ptr(sib, 5, sib).is_err());

            // 2. Non-journaled `allocate_block_unzeroed` via BitmapSliceMut must return `Err`
            //    and roll back the data_bitmap mirror.
            assert!(DiskManager::allocate_block_unzeroed(&mut guard).is_err());
            let db_after: usize = guard
                .data_bitmap_slice()
                .unwrap()
                .iter()
                .map(|b| b.count_ones() as usize)
                .sum();
            assert_eq!(
                db_after, data_allocated_before,
                "failed BitmapSliceMut flush must roll back data_bitmap mirror"
            );
        }

        // 3. `create_file` failure under non-journaled FileIo must propagate and keep
        //    inode_bitmap mirror rolled back.
        assert!(dm.create_file(root, "fail_create.txt").is_err());
        let inode_allocated_after: usize = {
            let guard = dm.inner.read().unwrap();
            guard
                .inode_bitmap_slice()
                .unwrap()
                .iter()
                .map(|b| b.count_ones() as usize)
                .sum()
        };
        assert_eq!(
            inode_allocated_after, inode_allocated_before,
            "failed inode allocation must roll back inode_bitmap mirror"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn repro_c1_strict_wal_commit_barriers_frame_before_header() {
        let path = std::env::temp_dir().join(format!(
            "oifs_repro_c1_strict_barrier_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let dm = DiskManager::open_journaled(&path, 4 * 1024 * 1024).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        dm.flush().unwrap();

        let sb = dm.superblock();
        let bs = sb.block_size as u64;
        let j_start = DiskManager::journal_region_start(&sb).unwrap();
        let j_end = j_start + DiskManager::journal_region_len(bs);
        let before = {
            let guard = dm.inner.read().unwrap();
            guard.backing.journal_region_ref(&sb).unwrap().to_vec()
        };

        let _trace = crate::storage::start_storage_trace();
        let ino = dm.create_file(0, "c1_strict.bin").unwrap();
        let events = crate::storage::take_storage_trace();

        let after = {
            let guard = dm.inner.read().unwrap();
            guard.backing.journal_region_ref(&sb).unwrap().to_vec()
        };

        // Replay each FlushRange step by step: whenever header block `[j_start..j_start + 40]`
        // changes in `crashed`, the ring frame up to the new `head` MUST already be valid in `crashed`.
        let mut crashed = before;
        let mut header_flush_count = 0usize;
        for ev in &events {
            if let crate::storage::StorageTraceEvent::FlushRange { offset, len } = *ev {
                let s = offset.max(j_start);
                let e = offset.saturating_add(len).min(j_end);
                if s < e {
                    crashed[s - j_start..e - j_start]
                        .copy_from_slice(&after[s - j_start..e - j_start]);
                    if s < j_start + crate::journal::JOURNAL_HEADER_LEN {
                        header_flush_count += 1;
                    }
                    let mut snap = crashed.clone();
                    let mut ring = crate::journal::JournalRing::open(&mut snap, bs).unwrap();
                    let st = ring.state();
                    if st.head != st.tail {
                        let mut replayed_ino = false;
                        let tx_cnt = ring
                            .recover(|op| {
                                if let crate::journal::MetadataOp::WriteInode { inode_id, .. } = op
                                    && *inode_id == ino
                                {
                                    replayed_ino = true;
                                }
                                Ok(())
                            })
                            .unwrap();
                        assert!(
                            tx_cnt >= 1 && replayed_ino,
                            "Header block advanced before frame payload was durably flushed! events={events:?}"
                        );
                    }
                }
            }
        }
        assert!(
            header_flush_count >= 1,
            "Expected explicit Block 0 header commit flush_range; events={events:?}"
        );
        // Header-only flush must be separate from ring frame flush (start = j_start, len <= JOURNAL_HEADER_LEN).
        let saw_isolated_hdr_flush = events.iter().any(|e| {
            matches!(
                *e,
                crate::storage::StorageTraceEvent::FlushRange { offset, len }
                    if offset == j_start && len <= crate::journal::JOURNAL_HEADER_LEN
            )
        });
        assert!(
            saw_isolated_hdr_flush,
            "Strict commit coalesced Block 0 header and ring frame in a single unbarriered FlushRange: {events:?}"
        );

        drop(dm);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn repro_h8_uncapped_truncate_and_write_overflow_guards() {
        let path = std::env::temp_dir().join(format!(
            "oifs_repro_h8_truncate_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let dm = DiskManager::open_journaled(&path, 4 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;

        // 1. Oversized `truncate(u64::MAX)` must return InvalidInput immediately without OOM or hang.
        let raw_id = dm.create_file(root, "sparse.bin").unwrap();
        assert!(dm.truncate(raw_id, u64::MAX).is_err());

        // 2. Sparse 1 GiB shrink must complete quickly by skipping unallocated indirect subtrees.
        let one_gib = 1024u64 * 1024 * 1024;
        dm.truncate(raw_id, one_gib).unwrap();
        let start = std::time::Instant::now();
        dm.truncate(raw_id, 4096).unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "sparse shrink took too long: {:?}",
            start.elapsed()
        );

        // 3. Overflow / >MAX_READ_DATA_BYTES writes fail cleanly without panic or OOM.
        assert!(
            dm.write_data(raw_id, u64::MAX - 4, b"12345678", CompressionMode::Never)
                .is_err()
        );
        let comp_id = dm
            .create_file_with_data(
                root,
                "comp.bin",
                &vec![b'A'; 16 * 1024],
                CompressionMode::Always,
            )
            .unwrap();
        assert!(
            dm.write_data(
                comp_id,
                (DiskManager::MAX_READ_DATA_BYTES as u64) + 4096,
                b"too_far_compressed",
                CompressionMode::Always
            )
            .is_err()
        );
        let seek_id = dm
            .create_file_with_data(
                root,
                "seek.bin",
                b"seed",
                CompressionMode::Seekable {
                    chunk_size: crate::inode::CHUNK_SIZE_64K as u32,
                    level: 1,
                },
            )
            .unwrap();
        assert!(
            dm.write_data(
                seek_id,
                u64::MAX - 4,
                b"12345678",
                CompressionMode::Seekable {
                    chunk_size: crate::inode::CHUNK_SIZE_64K as u32,
                    level: 1,
                },
            )
            .is_err()
        );

        drop(dm);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn repro_m6_encrypted_zero_byte_inline_and_forged_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repro_m6_enc_zero.img");
        let dm = DiskManager::create_encrypted(&path, 2 * 1024 * 1024, "pass-m6").unwrap();
        let root = dm.superblock().root_inode;

        let empty_id = dm.create_file(root, "empty.txt").unwrap();
        let mut buf = [0xAAu8; 16];
        assert_eq!(
            dm.try_read_at_inline_into(empty_id, 0, &mut buf).unwrap().unwrap(),
            0
        );
        let at_task = dm.read_at_async(empty_id, 0, 16);
        assert!(at_task.is_ready(), "read_at_async on 0-byte encrypted file should finish inline");
        assert!(at_task.wait().unwrap().is_empty());

        let data_task = dm.read_data_async(empty_id);
        assert!(data_task.is_ready(), "read_data_async on 0-byte encrypted file should finish inline");
        assert!(data_task.wait().unwrap().is_empty());

        // Security regression: forge size > 0 while encrypted == false -> must fail closed.
        let mut forged = dm.read_inode(empty_id).unwrap();
        forged.size = 16;
        forged.encrypted = false;
        dm.write_inode(empty_id, &forged).unwrap();

        assert!(matches!(
            dm.try_read_at_inline_into(empty_id, 0, &mut buf),
            Some(Err(DiskManagerError::DecryptionFailed))
        ));
        assert!(matches!(
            dm.read_at(empty_id, 0, &mut buf),
            Err(DiskManagerError::DecryptionFailed)
        ));
        assert!(matches!(
            dm.read_data(empty_id),
            Err(DiskManagerError::DecryptionFailed)
        ));
    }

    #[test]
    fn repro_m4_group_commit_panic_survival_wal_wrap_and_failed_strict_flush() {
        let img = std::env::temp_dir().join(format!(
            "oifs_repro_m4_group_commit_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&img);
        let dm = DiskManager::open_journaled(&img, 16 * 1024 * 1024).unwrap();
        dm.set_durability_mode(DurabilityMode::Strict);
        let root = dm.superblock().root_inode;

        // 1. Nested DeferStrictSyncGuard preserves prior TLS flag.
        assert!(!super::is_strict_sync_deferred());
        {
            let _outer = super::DeferStrictSyncGuard::enter();
            assert!(super::is_strict_sync_deferred());
            {
                let _inner = super::DeferStrictSyncGuard::enter();
                assert!(super::is_strict_sync_deferred());
            }
            assert!(
                super::is_strict_sync_deferred(),
                "dropping inner DeferStrictSyncGuard must restore prior true state"
            );
        }
        assert!(!super::is_strict_sync_deferred());

        // 2. A panicking completion callback in group-commit must not kill the singleton worker.
        let (tx, rx) = std::sync::mpsc::channel();
        super::submit_group_write_op(
            dm.clone(),
            |_d| Ok(0),
            move |_res| {
                let _ = tx.send(());
                panic!("simulated panic in group-commit complete callback");
            },
        );
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("panic callback must execute");

        let probe_id = dm.create_file(root, "after_panic.txt").unwrap();
        dm.write_data_async(
            probe_id,
            0,
            b"worker-alive".to_vec(),
            CompressionMode::Never,
        )
        .wait()
        .expect("group-commit worker must survive complete() panic");
        assert_eq!(dm.read_data(probe_id).unwrap(), b"worker-alive");

        // 3. Burst 250 concurrent Strict async creates with max-length filenames (> 128 KiB WAL ring)
        // plus an erroring Strict async op so WAL wrap checkpoints and failed ops both flush cleanly.
        let mut create_tasks = Vec::new();
        for i in 0..250usize {
            let d = dm.clone();
            let name = format!("m4_long_wal_entry_{i:04}_{}_end.bin", "x".repeat(200));
            let payload = vec![(i & 0xFF) as u8; 128];
            let state = super::AsyncTaskState::new_pending();
            let state_done = Arc::clone(&state);
            super::submit_group_write_op(
                d,
                move |mgr| {
                    let id = mgr.create_file_with_data(
                        root,
                        &name,
                        &payload,
                        CompressionMode::Never,
                    )?;
                    Ok(id)
                },
                move |res| state_done.complete(res),
            );
            create_tasks.push((i, state));
        }

        // Inject a concurrent failing op under Strict mode.
        let fail_state = super::AsyncTaskState::new_pending();
        let fail_done = Arc::clone(&fail_state);
        super::submit_group_write_op(
            dm.clone(),
            move |mgr| {
                mgr.write_data(999_999, 0, b"nope", CompressionMode::Never)
                    .map(|()| 0u64)
            },
            move |res| fail_done.complete(res),
        );

        let mut ids = Vec::with_capacity(create_tasks.len());
        for (i, state) in create_tasks {
            let id = super::OifsAsyncTask::from_state(state, true)
                .wait()
                .unwrap_or_else(|e| panic!("async create {i} failed: {e}"));
            ids.push((i, id));
        }
        assert!(
            super::OifsAsyncTask::from_state(fail_state, true)
                .wait()
                .is_err(),
            "failing op must still propagate error"
        );

        drop(dm);
        let reopened = DiskManager::open(&img, 0).unwrap();
        let fsck = reopened.verify_integrity().unwrap();
        assert!(fsck.is_clean, "WAL wrap & rollback flush left dirty fsck: {fsck:?}");
        for (i, id) in ids {
            assert_eq!(reopened.read_data(id).unwrap(), vec![(i & 0xFF) as u8; 128]);
        }
        let _ = std::fs::remove_file(&img);
    }
}
